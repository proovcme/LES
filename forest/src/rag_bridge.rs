use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct RagDatasetInfo {
    pub id: String,
    pub name: String,
    pub status: String,
    pub document_count: usize,
    pub indexed_count: usize,
    pub chunk_count: usize,
    pub root_path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RagContextPayload {
    pub les_url: String,
    pub connected: bool,
    pub db_path: Option<String>,
    pub datasets: Vec<RagDatasetInfo>,
}

pub struct RagBridge {
    les_url: String,
    les_db: Option<PathBuf>,
}

fn discover_les_db() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("LES_RAG_DB") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    candidates.push(PathBuf::from("data/les.db"));
    candidates.push(PathBuf::from("../data/les.db"));
    if let Some(home) = std::env::home_dir() {
        candidates.push(home.join("Library/Application Support/LES/data/les.db"));
        candidates.push(home.join("Library/Application Support/les/data/les.db"));
        candidates.push(home.join(".local/share/les/data/les.db"));
        candidates.push(home.join(".les/data/les.db"));
    }
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        let base = PathBuf::from(local_app);
        candidates.push(base.join("LES/data/les.db"));
        candidates.push(base.join("LES Light/data/les.db"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn common_existing_parent(paths: &[String]) -> Option<String> {
    let existing: Vec<PathBuf> = paths
        .iter()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter_map(|p| {
            if p.is_dir() {
                Some(p)
            } else {
                p.parent().filter(|par| par.is_dir()).map(Path::to_path_buf)
            }
        })
        .collect();
    if existing.is_empty() {
        return None;
    }
    let mut prefix: Vec<_> = existing[0].components().collect();
    for p in &existing[1..] {
        let comps: Vec<_> = p.components().collect();
        let mut shared = 0usize;
        while shared < prefix.len() && shared < comps.len() && prefix[shared] == comps[shared] {
            shared += 1;
        }
        prefix.truncate(shared);
    }
    if prefix.len() <= 1 {
        return None;
    }
    let dir: PathBuf = prefix.into_iter().collect();
    if dir.is_dir() {
        Some(dir.to_string_lossy().to_string())
    } else {
        None
    }
}

impl RagBridge {
    pub fn new(les_url: Option<String>, les_db: Option<PathBuf>) -> Self {
        let url = les_url
            .or_else(|| std::env::var("LES_RAG_URL").ok())
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "http://127.0.0.1:8765".to_string());
        let db = les_db.filter(|p| p.is_file()).or_else(discover_les_db);
        Self {
            les_url: url,
            les_db: db,
        }
    }

    pub fn load_context(&self) -> RagContextPayload {
        let Some(ref db_path) = self.les_db else {
            return RagContextPayload {
                les_url: self.les_url.clone(),
                connected: false,
                db_path: None,
                datasets: Vec::new(),
            };
        };

        let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
            return RagContextPayload {
                les_url: self.les_url.clone(),
                connected: false,
                db_path: Some(db_path.to_string_lossy().to_string()),
                datasets: Vec::new(),
            };
        };

        let mut datasets = Vec::new();
        let sql = "SELECT d.id,
                          COALESCE(d.name, d.id) AS name,
                          COALESCE(d.status, '') AS status,
                          COUNT(doc.id) AS doc_count,
                          SUM(CASE WHEN upper(COALESCE(doc.status, '')) = 'INDEXED'
                                    AND COALESCE(doc.chunk_count, 0) > 0 THEN 1 ELSE 0 END) AS indexed_count,
                          COALESCE(SUM(CASE WHEN upper(COALESCE(doc.status, '')) = 'INDEXED'
                                    AND COALESCE(doc.chunk_count, 0) > 0 THEN doc.chunk_count ELSE 0 END), 0) AS chunk_count
                   FROM datasets d
                   LEFT JOIN documents doc ON doc.dataset_id = d.id
                   WHERE COALESCE(d.dataset_scope, 'user') <> 'system'
                   GROUP BY d.id
                   ORDER BY lower(COALESCE(d.name, d.id)), d.id";

        if let Ok(mut stmt) = conn.prepare(sql) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3).unwrap_or(0).max(0) as usize,
                    r.get::<_, i64>(4).unwrap_or(0).max(0) as usize,
                    r.get::<_, i64>(5).unwrap_or(0).max(0) as usize,
                ))
            }) {
                for row in rows.flatten() {
                    let (id, name, status, document_count, indexed_count, chunk_count) = row;
                    let root_path = Self::find_dataset_root(&conn, &id);
                    datasets.push(RagDatasetInfo {
                        id,
                        name,
                        status,
                        document_count,
                        indexed_count,
                        chunk_count,
                        root_path,
                    });
                }
            }
        }

        RagContextPayload {
            les_url: self.les_url.clone(),
            connected: true,
            db_path: Some(db_path.to_string_lossy().to_string()),
            datasets,
        }
    }

    fn find_dataset_root(conn: &Connection, dataset_id: &str) -> Option<String> {
        // First check explicit folder intake root if table exists
        if let Ok(mut stmt) = conn.prepare(
            "SELECT root FROM intake_jobs WHERE dataset_id = ?1 AND root IS NOT NULL AND root <> '' ORDER BY rowid DESC LIMIT 1",
        ) {
            if let Ok(root) = stmt.query_row([dataset_id], |r| r.get::<_, String>(0)) {
                let p = Path::new(&root);
                if p.is_dir() {
                    return Some(root);
                }
            }
        }
        // Fallback: common parent directory of registered source_path values
        if let Ok(mut stmt) = conn.prepare(
            "SELECT source_path FROM documents WHERE dataset_id = ?1 AND source_path IS NOT NULL AND source_path <> '' LIMIT 64",
        ) {
            if let Ok(rows) = stmt.query_map([dataset_id], |r| r.get::<_, String>(0)) {
                let paths: Vec<String> = rows.flatten().collect();
                if let Some(dir) = common_existing_parent(&paths) {
                    return Some(dir);
                }
            }
        }
        None
    }
}
