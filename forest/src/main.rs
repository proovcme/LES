mod api;
mod db;
mod engineering;
mod indexer;
mod journal;
mod llm;
mod model;
mod neural;
mod organizer;
mod rag_bridge;
mod semantic;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex, RwLock};

use crate::api::AppState;
use crate::llm::LocalLlm;
use crate::model::IndexProgress;
use crate::neural::NeuralEmbedder;
use crate::rag_bridge::RagBridge;
use crate::semantic::{NeuralIndex, VectorIndex};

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

    let root = root.canonicalize().expect("Не удалось открыть выбранную папку");
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent).expect("Не удалось создать каталог индекса");
    }
    // All Forest writers share this lease; use a sidecar to keep SQLite's own locks independent.
    let mut lease_path = db_path.as_os_str().to_owned();
    lease_path.push(".lock");
    let lease = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true)
        .open(lease_path).expect("Не удалось открыть блокировку индекса");
    lease.try_lock().expect("Этот индекс уже открыт другим экземпляром Леса");
    let conn = db::init_db(&db_path).expect("Не удалось открыть SQLite индекс");
    let seed: u64 = conn.query_row("SELECT abs(random() >> 1)", [], |r| r.get(0)).expect("Версия индекса");
    let db_arc = Arc::new(Mutex::new(conn));
    let vectors = Arc::new(RwLock::new(VectorIndex::new()));
    let neural = Arc::new(RwLock::new(NeuralIndex::new()));
    let embedder = Arc::new(NeuralEmbedder::new());
    let llm = Arc::new(LocalLlm::new());
    let rag = Arc::new(RagBridge::new(les_url, les_db));
    let semantic_enabled = Arc::new(AtomicBool::new(semantic_auto));
    let generation = Arc::new(AtomicU64::new(seed));
    let progress = Arc::new(RwLock::new(IndexProgress {
        started_generation: None,
        completed_generation: None,
        phase: "scanning".to_string(),
        root: root.to_string_lossy().to_string(),
        total_files: 0,
        total_size: 0,
        text_extracted: 0,
        text_total: 0,
        ocr_done: 0,
        ocr_total: 0,
        neural_done: 0,
        neural_total: 0,
        vec_bytes: 0,
        semantic_enabled: semantic_auto,
        db_bytes: 0,
        dup_files: 0,
        dup_groups: 0,
        dup_wasted_bytes: 0,
        scan_ms: 0,
        extract_ms: 0,
        ocr_ms: 0,
        neural_ms: 0,
        species: vec![],
        groves: vec![],
    }));

    let state = Arc::new(AppState {
        root: Arc::new(RwLock::new(root.clone())),
        db_path: db_path.clone(),
        db: db_arc,
        vectors,
        neural,
        embedder,
        llm,
        rag,
        semantic_enabled,
        progress,
        generation,
        index_worker: Arc::new(Mutex::new(())),
    });

    api::spawn_reindex(&state, root.clone());
    let app = api::build_router(state);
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
