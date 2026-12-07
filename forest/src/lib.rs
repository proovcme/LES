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

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex, RwLock};

use crate::api::AppState;
use crate::llm::LocalLlm;
use crate::model::IndexProgress;
use crate::neural::NeuralEmbedder;
use crate::rag_bridge::RagBridge;
use crate::semantic::{NeuralIndex, VectorIndex};

pub type FormatReader = fn(&Path, FormatReadPurpose<'_>) -> Result<FormatText, ()>;
pub use model::{EngineeringCoverage, EngineeringStop};
pub use api::SelectedOriginal;

#[derive(Clone, Copy)]
pub enum FormatReadPurpose<'a> {
    Index,
    Original(&'a str),
}

#[derive(serde::Deserialize)]
pub struct FormatText {
    pub text: String,
    #[serde(default)]
    pub ocr: bool,
    pub engineering_coverage: Option<EngineeringCoverage>,
    pub engineering_excerpt: Option<model::EngineeringExcerpt>,
    pub project_data: Option<serde_json::Value>,
}

#[derive(Clone, Copy, Default)]
pub struct DocumentReaders {
    pub pdf: Option<FormatReader>,
    pub dwg: Option<FormatReader>,
    pub rvt: Option<FormatReader>,
    pub ifc: Option<FormatReader>,
    pub legacy_word: Option<FormatReader>,
    pub office: Option<FormatReader>,
    pub text_project_data: Option<fn(&str) -> Option<serde_json::Value>>,
}

impl DocumentReaders {
    fn engineering(self, ext: &str) -> Option<FormatReader> {
        match ext {
            "dwg" => self.dwg,
            "rvt" => self.rvt,
            "ifc" => self.ifc,
            _ => None,
        }
    }

    fn format_worker(self, ext: &str) -> Option<FormatReader> {
        if ext == "doc" { self.legacy_word } else { self.engineering(ext) }
    }

    fn office_reader(self, ext: &str) -> Option<FormatReader> {
        matches!(ext, "docx" | "xls" | "xlsx" | "xlsm" | "csv").then_some(self.office).flatten()
    }
}

pub fn router(
    root: PathBuf,
    db_path: PathBuf,
    les_url: Option<String>,
    les_db: Option<PathBuf>,
    semantic_auto: bool,
    native: bool,
) -> Result<axum::Router, Box<dyn std::error::Error + Send + Sync>> {
    router_with_readers(
        root, db_path, les_url, les_db, semantic_auto, native, DocumentReaders::default(),
    )
}

pub fn router_with_readers(
    root: PathBuf,
    db_path: PathBuf,
    les_url: Option<String>,
    les_db: Option<PathBuf>,
    semantic_auto: bool,
    native: bool,
    readers: DocumentReaders,
) -> Result<axum::Router, Box<dyn std::error::Error + Send + Sync>> {
    workspace_with_readers(root, db_path, les_url, les_db, semantic_auto, native, readers)
        .map(|workspace| workspace.router())
}

pub struct Workspace(Arc<AppState>);

impl Workspace {
    pub fn router(&self) -> axum::Router {
        api::build_router(self.0.clone())
    }

    pub async fn select_original(&self, id: i64) -> Result<SelectedOriginal, axum::http::StatusCode> {
        let state = self.0.clone();
        tokio::task::spawn_blocking(move || api::select_original(&state, id))
            .await
            .map_err(|_| axum::http::StatusCode::INTERNAL_SERVER_ERROR)?
    }
}

pub fn workspace_with_readers(
    root: PathBuf,
    db_path: PathBuf,
    les_url: Option<String>,
    les_db: Option<PathBuf>,
    semantic_auto: bool,
    native: bool,
    readers: DocumentReaders,
) -> Result<Workspace, Box<dyn std::error::Error + Send + Sync>> {
    let root = root.canonicalize()?;
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // All Forest writers share this lease; use a sidecar to keep SQLite's own locks independent.
    let mut lease_path = db_path.as_os_str().to_owned();
    lease_path.push(".lock");
    let lease = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true)
        .open(lease_path)?;
    lease.try_lock()?;
    let conn = db::init_db(&db_path)?;
    let empty_root = native.then(|| root.clone());
    let root = if native {
        use rusqlite::OptionalExtension;
        let saved: Option<String> = conn
            .query_row("SELECT path FROM workspace_folder WHERE singleton=1", [], |row| row.get(0))
            .optional()?;
        saved.map(PathBuf::from).filter(|path| path.is_absolute() && path.is_dir()).unwrap_or(root)
    } else { root };
    let seed: i64 = conn.query_row("SELECT abs(random() >> 1)", [], |r| r.get(0))?;
    if semantic_auto {
        conn.execute("INSERT OR IGNORE INTO semantic_roots(path) VALUES (?1)", [root.to_string_lossy().as_ref()])?;
    }
    let semantic_auto: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM semantic_roots WHERE path=?1)", [root.to_string_lossy().as_ref()], |r| r.get(0))?;
    let db_arc = Arc::new(Mutex::new(conn));
    let vectors = Arc::new(RwLock::new(VectorIndex::new()));
    let neural = Arc::new(RwLock::new(NeuralIndex::new()));
    let embedder = Arc::new(NeuralEmbedder::new(!native));
    let llm = Arc::new(LocalLlm::new(!native));
    let rag = Arc::new(RagBridge::new(les_url, les_db));
    let semantic_enabled = Arc::new(AtomicBool::new(semantic_auto));
    let generation = Arc::new(AtomicU64::new(seed as u64));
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
        empty_root,
        readers,
        _lease: lease,
        index_worker: Arc::new(Mutex::new(())),
    });

    api::spawn_reindex(&state, root.clone());
    Ok(Workspace(state))
}
