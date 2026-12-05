use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;

fn parse_args() -> (PathBuf, Vec<IpAddr>, u16, PathBuf, Option<String>, Option<PathBuf>, bool) {
    let mut args = std::env::args().skip(1);
    let mut root = std::env::home_dir().expect("Домашняя папка недоступна").join("Downloads");
    let mut hosts: Vec<IpAddr> = Vec::new();
    let mut port: u16 = 7890;
    let mut les_url: Option<String> = None;
    let mut les_db: Option<PathBuf> = None;
    let mut semantic_auto = std::env::var("LES_SEMANTIC_AUTO").ok().as_deref() == Some("1");
    let local_db = PathBuf::from(".les-forest/index.db");
    let previous_db = PathBuf::from("../.les-forest/index.db");
    let mut db_path = if !local_db.exists() && PathBuf::from("src/indexer.rs").is_file() && previous_db.is_file() {
        previous_db
    } else { local_db };

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => {
                if let Some(v) = args.next() {
                    root = PathBuf::from(v);
                }
            }
            "--host" => {
                if let Some(v) = args.next() {
                    for part in v.split(',') {
                        if let Ok(ip) = part.trim().parse::<IpAddr>() {
                            if !hosts.contains(&ip) {
                                hosts.push(ip);
                            }
                        }
                    }
                }
            }
            "--port" => {
                if let Some(v) = args.next() {
                    if let Ok(p) = v.parse() {
                        port = p;
                    }
                }
            }
            "--db" => {
                if let Some(v) = args.next() {
                    db_path = PathBuf::from(v);
                }
            }
            "--les-url" => {
                if let Some(v) = args.next() {
                    les_url = Some(v);
                }
            }
            "--les-db" => {
                if let Some(v) = args.next() {
                    les_db = Some(PathBuf::from(v));
                }
            }
            "--semantic" => {
                semantic_auto = true;
            }
            _ => {}
        }
    }
    if hosts.is_empty() {
        hosts.push(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    (root, hosts, port, db_path, les_url, les_db, semantic_auto)
}

#[tokio::main]
async fn main() {
    let (root, hosts, port, db_path, les_url, les_db, semantic_auto) = parse_args();
    if !root.exists() {
        eprintln!("Ошибка: папка не найдена: {}", root.display());
        std::process::exit(1);
    }

    let app = les_forest::router(root.clone(), db_path, les_url, les_db, semantic_auto, false).expect("Не удалось открыть локальный лес");
    println!("====================================================");
    println!("  ЛЕС 0.2.1 · Нейро-векторы int8 + OCR + Автосортировка");
    println!("  Полигон (read-only): {}", root.display());
    let mut set = tokio::task::JoinSet::new();
    for ip in hosts {
        let addr = SocketAddr::from((ip, port));
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .unwrap_or_else(|e| panic!("Не удалось занять {addr}: {e}"));
        println!("  Интерфейс:           http://{}", addr);
        let router = app.clone();
        set.spawn(async move {
            axum::serve(listener, router).await.expect("Ошибка сервера");
        });
    }
    println!("====================================================");
    while set.join_next().await.is_some() {}
}
