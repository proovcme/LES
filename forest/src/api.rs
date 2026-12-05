use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::Connection;
use serde::Deserialize;

use crate::db;
use crate::indexer;
use crate::journal;
use crate::llm::{AskPassage, LocalLlm};
use crate::model::{ForestPayload, IndexProgress};
use crate::neural::NeuralEmbedder;
use crate::organizer::{self, ApplyRequest, ApplyResult, OrganizePlan};
use crate::rag_bridge::{RagBridge, RagContextPayload};
use crate::semantic::{NeuralIndex, VectorIndex};

pub struct AppState {
    pub index_worker: Arc<Mutex<()>>,
    pub root: Arc<RwLock<PathBuf>>,
    pub db_path: PathBuf,
    pub db: Arc<Mutex<Connection>>,
    pub vectors: Arc<RwLock<VectorIndex>>,
    pub neural: Arc<RwLock<NeuralIndex>>,
    pub embedder: Arc<NeuralEmbedder>,
    pub llm: Arc<LocalLlm>,
    pub rag: Arc<RagBridge>,
    pub semantic_enabled: Arc<AtomicBool>,
    pub progress: Arc<RwLock<IndexProgress>>,
    pub generation: Arc<AtomicU64>,
}

#[derive(Deserialize)]
pub struct SearchQuery {
    #[serde(default)]
    pub q: String,
    pub species: Option<String>,
    pub grove: Option<String>,
    #[serde(default)]
    pub dups: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Deserialize)]
pub struct SwitchRootBody {
    pub path: String,
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(serve_index))
        .route("/style.css", get(serve_css))
        .route("/app.js", get(serve_app_js))
        .route("/thicket.js", get(serve_thicket_js))
        .route("/forest3d.js", get(serve_forest3d_js))
        .route("/api/roots", get(api_roots))
        .route("/api/rag/context", get(api_rag_context))
        .route("/api/status", get(api_status))
        .route("/api/forest", get(api_forest))
        .route("/api/search", get(api_search))
        .route("/api/file/{id}", get(api_file_detail))
        .route("/api/file/{id}/raw", get(api_file_raw))
        .route("/api/file/{id}/reveal", post(api_file_reveal))
        .route("/api/file/{id}/open", post(api_file_open))
        .route("/api/file/{id}/summarize", post(api_file_summarize))
        .route("/api/file/{id}/ask", post(api_file_ask))
        .route("/api/semantic/enable", post(api_semantic_enable))
        .route("/api/switch-root", post(api_switch_root))
        .route("/api/reindex", post(api_reindex))
        .route("/api/organize/plan", get(api_organize_plan))
        .route("/api/organize/apply", post(api_organize_apply))
        .route("/api/organize/undo", post(api_organize_undo))
        .with_state(state)
}

async fn serve_index() -> Html<&'static str> {
    Html(include_str!("../web/index.html"))
}

async fn serve_css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("../web/style.css"),
    )
}

async fn serve_app_js() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../web/app.js"),
    )
}

async fn serve_thicket_js() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../web/thicket.js"),
    )
}

async fn serve_forest3d_js() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../web/forest3d.js"),
    )
}

async fn api_roots() -> Json<Vec<PathBuf>> {
    let roots = std::env::home_dir().into_iter()
        .flat_map(|home| ["Downloads","Desktop","Documents"].map(|name| home.join(name)))
        .filter(|path| path.is_dir()).collect();
    Json(roots)
}

async fn api_rag_context(State(state): State<Arc<AppState>>) -> Json<RagContextPayload> {
    Json(state.rag.load_context())
}

fn measure_db_bytes(db_path: &Path) -> u64 {
    let mut total = std::fs::metadata(db_path).map(|m| m.len()).unwrap_or(0);
    for suffix in ["-wal", "-shm"] {
        let mut p = db_path.as_os_str().to_owned();
        p.push(suffix);
        total += std::fs::metadata(Path::new(&p)).map(|m| m.len()).unwrap_or(0);
    }
    total
}

async fn api_status(State(state): State<Arc<AppState>>) -> Json<IndexProgress> {
    let root = state.root.read().unwrap();
    let mut progress = state.progress.read().unwrap().clone();
    progress.semantic_enabled = state.semantic_enabled.load(Ordering::SeqCst);
    progress.db_bytes = measure_db_bytes(&state.db_path);
    if progress.started_generation != Some(state.generation.load(Ordering::SeqCst)) {
        progress.root = root.to_string_lossy().into_owned();
        progress.phase = "scanning".into();
        progress.total_files = 0;
    }
    Json(progress)
}

async fn api_forest(State(state): State<Arc<AppState>>) -> Result<Json<ForestPayload>, StatusCode> {
    let root_str = state.root.read().unwrap().to_string_lossy().to_string();
    let conn = state.db.lock().unwrap();
    let groves = db::load_groves(&conn).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let semantic_groves =
        db::load_semantic_groves(&conn).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let trees = db::load_forest_trees(&conn).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let mut max_coord = 80.0f64;
    for g in &groves {
        let e = g.x.abs().max(g.z.abs()) + g.radius + 16.0;
        if e > max_coord {
            max_coord = e;
        }
    }
    let mut sem_max = 80.0f64;
    for g in &semantic_groves {
        let e = g.x.abs().max(g.z.abs()) + g.radius + 16.0;
        if e > sem_max {
            sem_max = e;
        }
    }

    Ok(Json(ForestPayload {
        root: root_str,
        groves,
        semantic_groves,
        trees,
        extent: max_coord,
        semantic_extent: sem_max,
    }))
}

async fn api_search(
    State(state): State<Arc<AppState>>,
    Query(params): Query<SearchQuery>,
) -> Result<Json<crate::model::SearchResponse>, StatusCode> {
    let only_dups = matches!(params.dups.as_deref(), Some("1") | Some("true"));
    let limit = params.limit.unwrap_or(250);
    let conn = state.db.lock().unwrap();
    let vectors = state.vectors.read().unwrap();
    let neural = state.neural.read().unwrap();
    let resp = db::search_files(
        &conn,
        &vectors,
        &neural,
        &state.embedder,
        &params.q,
        params.species.as_deref(),
        params.grove.as_deref(),
        only_dups,
        limit,
    )
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(resp))
}

async fn api_file_detail(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<i64>,
) -> Result<Json<crate::model::FileDetail>, StatusCode> {
    let conn = state.db.lock().unwrap();
    match db::load_file_detail(&conn, id).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)? {
        Some(detail) => Ok(Json(detail)),
        None => Err(StatusCode::NOT_FOUND),
    }
}

fn verify_inside_root(root: &Path, candidate: &Path) -> Option<PathBuf> {
    let canon_root = root.canonicalize().ok()?;
    let canon_file = candidate.canonicalize().ok()?;
    if canon_file.starts_with(&canon_root) {
        Some(canon_file)
    } else {
        None
    }
}

fn mime_for_ext(ext: &str) -> &'static str {
    match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "txt" | "md" | "log" | "rs" | "py" | "js" | "ts" | "json" | "csv" | "xml" | "html" => {
            "text/plain; charset=utf-8"
        }
        _ => "application/octet-stream",
    }
}

async fn api_file_raw(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    let pair = {
        let conn = state.db.lock().unwrap();
        db::load_file_path(&conn, id).ok().flatten()
    };
    let Some((path_str, ext)) = pair else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let cur_root = state.root.read().unwrap().clone();
    let Some(safe_path) = verify_inside_root(&cur_root, Path::new(&path_str)) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    match tokio::fs::read(&safe_path).await {
        Ok(bytes) => {
            let mime = mime_for_ext(&ext);
            ([(header::CONTENT_TYPE, mime)], bytes).into_response()
        }
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn api_file_reveal(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<i64>,
) -> StatusCode {
    let pair = {
        let conn = state.db.lock().unwrap();
        db::load_file_path(&conn, id).ok().flatten()
    };
    let Some((path_str, _)) = pair else {
        return StatusCode::NOT_FOUND;
    };
    let cur_root = state.root.read().unwrap().clone();
    let Some(safe_path) = verify_inside_root(&cur_root, Path::new(&path_str)) else {
        return StatusCode::FORBIDDEN;
    };
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg("-R").arg(&safe_path).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = Command::new("explorer")
            .arg(format!("/select,{}", safe_path.display()))
            .spawn();
    }
    StatusCode::OK
}

async fn api_file_open(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<i64>,
) -> StatusCode {
    let pair = {
        let conn = state.db.lock().unwrap();
        db::load_file_path(&conn, id).ok().flatten()
    };
    let Some((path_str, _)) = pair else {
        return StatusCode::NOT_FOUND;
    };
    let cur_root = state.root.read().unwrap().clone();
    let Some(safe_path) = verify_inside_root(&cur_root, Path::new(&path_str)) else {
        return StatusCode::FORBIDDEN;
    };
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg(&safe_path).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = Command::new("cmd")
            .args(["/C", "start", ""])
            .arg(&safe_path)
            .spawn();
    }
    StatusCode::OK
}

async fn api_file_summarize(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<i64>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !state.llm.is_available() {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "Локальная LLM недоступна".to_string(),
        ));
    }
    let meta = {
        let conn = state.db.lock().unwrap();
        db::load_file_for_summary(&conn, id)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };
    let Some((name, rel_path, ext, text)) = meta else {
        return Err((StatusCode::NOT_FOUND, "Файл не найден".to_string()));
    };
    let llm = state.llm.clone();
    let generated = tokio::task::spawn_blocking(move || llm.summarize(&name, &rel_path, &ext, &text))
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let Some(summary) = generated else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "Не удалось сгенерировать саммари локальной моделью".to_string(),
        ));
    };
    {
        let conn = state.db.lock().unwrap();
        let _ = db::update_file_summary(&conn, id, &summary);
    }
    Ok(Json(serde_json::json!({
        "id": id,
        "summary": summary,
        "source": "llm"
    })))
}

#[derive(Deserialize)]
struct AskFileBody {
    question: String,
}

fn build_ask_passages(content: &str, question: &str) -> Vec<AskPassage> {
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return Vec::new();
    }
    let mut blocks: Vec<(usize, usize, String)> = Vec::new();
    let mut cur = String::new();
    let mut start_line = 1usize;
    for (idx, line) in lines.iter().enumerate() {
        let ln = idx + 1;
        if !cur.is_empty() && cur.chars().count() + line.chars().count() > 750 {
            blocks.push((start_line, ln.saturating_sub(1), cur.trim().to_string()));
            cur.clear();
            start_line = ln;
        }
        if !cur.is_empty() {
            cur.push('\n');
        }
        cur.push_str(line);
    }
    if !cur.trim().is_empty() {
        blocks.push((start_line, lines.len(), cur.trim().to_string()));
    }

    let q_terms: Vec<String> = question
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 3)
        .map(str::to_owned)
        .collect();

    let mut scored: Vec<(usize, usize, usize, String)> = blocks
        .into_iter()
        .enumerate()
        .map(|(ord, (s, e, text))| {
            let low = text.to_lowercase();
            let hits = q_terms.iter().filter(|t| low.contains(t.as_str())).count();
            (hits, ord, s, format!("Строки {s}–{e}\0{text}"))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.truncate(4);
    scored.sort_by_key(|x| x.1);

    scored
        .into_iter()
        .enumerate()
        .map(|(i, (_, _, _, packed))| {
            let (locator, text) = packed.split_once('\0').unwrap_or(("Фрагмент", ""));
            AskPassage {
                index: i + 1,
                locator: locator.to_string(),
                text: text.chars().take(1000).collect(),
            }
        })
        .collect()
}

async fn api_file_ask(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<i64>,
    Json(body): Json<AskFileBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let question = body.question.trim().to_string();
    if question.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Введите вопрос по файлу".to_string()));
    }
    let detail = {
        let conn = state.db.lock().unwrap();
        db::load_file_detail(&conn, id)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };
    let Some(detail) = detail else {
        return Err((StatusCode::NOT_FOUND, "Файл не найден".to_string()));
    };
    let cur_root = state.root.read().unwrap().clone();
    let Some(safe_path) = verify_inside_root(&cur_root, Path::new(&detail.file.path)) else {
        return Err((StatusCode::FORBIDDEN, "Доступ за пределы папки запрещён".to_string()));
    };

    // Read directly from the original file if it has not been indexed yet (no Qdrant import required).
    let (full_text, read_mode) = if !detail.text_preview.trim().is_empty() {
        (detail.text_preview.clone(), "indexed")
    } else {
        let ext = detail.file.ext.clone();
        let path_clone = safe_path.clone();
        let extracted = tokio::task::spawn_blocking(move || indexer::extract_file_text(id, &path_clone, &ext))
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        (extracted.content, "direct_original")
    };

    let partial = matches!(detail.file.ext.as_str(), "pdf" | "dwg" | "dxf" | "ifc" | "rvt")
        || detail.file.text_len > 6000;
    let coverage_note = if full_text.trim().is_empty() {
        "Текст из этого формата не извлечён (бинарный файл или скан без OCR).".to_string()
    } else if detail.file.ext == "dwg" {
        "Частичное чтение: извлечены текстовые надписи и слои чертежа DWG.".to_string()
    } else if partial {
        "Частичное чтение: проверены отобранные фрагменты оригинала (до 6 000 символов).".to_string()
    } else {
        "Прочитан весь текст оригинала.".to_string()
    };

    let citations = build_ask_passages(&full_text, &question);
    let answer = if citations.is_empty() {
        None
    } else if state.llm.is_available() {
        let llm = state.llm.clone();
        let name = detail.file.name.clone();
        let rel = detail.file.rel_path.clone();
        let q = question.clone();
        let pass_clone: Vec<AskPassage> = citations
            .iter()
            .map(|c| AskPassage {
                index: c.index,
                locator: c.locator.clone(),
                text: c.text.clone(),
            })
            .collect();
        tokio::task::spawn_blocking(move || llm.ask_file(&name, &rel, &q, &pass_clone))
            .await
            .ok()
            .flatten()
    } else {
        None
    };

    Ok(Json(serde_json::json!({
        "id": detail.file.id,
        "name": detail.file.name,
        "rel_path": detail.file.rel_path,
        "hash": detail.file.hash,
        "read_mode": read_mode,
        "partial": partial,
        "coverage_note": coverage_note,
        "citations": citations,
        "answer": answer
    })))
}

async fn api_semantic_enable(State(state): State<Arc<AppState>>) -> StatusCode {
    state.semantic_enabled.store(true, Ordering::SeqCst);
    let cur_root = state.root.read().unwrap().clone();
    spawn_reindex(&state, cur_root);
    StatusCode::ACCEPTED
}

pub fn spawn_reindex(state: &Arc<AppState>, root: PathBuf) {
    let next_gen = state.generation.fetch_add(1, Ordering::SeqCst) + 1;
    let db_conn = state.db.clone();
    let vectors = state.vectors.clone();
    let neural = state.neural.clone();
    let embedder = state.embedder.clone();
    let llm = state.llm.clone();
    let semantic_enabled = state.semantic_enabled.clone();
    let progress = state.progress.clone();
    let generation = state.generation.clone();
    let worker = state.index_worker.clone();
    std::thread::spawn(move || {
        let _only_writer = worker.lock().unwrap();
        if generation.load(Ordering::SeqCst) != next_gen { return; }
        indexer::run_full_index(
            root, db_conn, vectors, neural, embedder, llm, semantic_enabled, progress, generation, next_gen,
        );
    });
}

async fn api_switch_root(
    State(state): State<Arc<AppState>>,
    Json(body): Json<SwitchRootBody>,
) -> StatusCode {
    let Ok(new_root) = Path::new(body.path.trim()).canonicalize() else { return StatusCode::BAD_REQUEST; };
    if !new_root.is_dir() {
        return StatusCode::BAD_REQUEST;
    }
    let mut r = state.root.write().unwrap();
    *r = new_root.clone();
    spawn_reindex(&state, new_root);
    StatusCode::ACCEPTED
}

async fn api_reindex(State(state): State<Arc<AppState>>) -> StatusCode {
    let cur_root = state.root.write().unwrap();
    spawn_reindex(&state, cur_root.clone());
    StatusCode::ACCEPTED
}

type ApiError = (StatusCode, String);

fn conflict(message: impl ToString) -> ApiError { (StatusCode::CONFLICT, message.to_string()) }

fn revision(state: &AppState, conn: &Connection) -> Result<String, ApiError> {
    let generation = state.generation.load(Ordering::SeqCst);
    if state.progress.read().unwrap().completed_generation != Some(generation) {
        return Err(conflict("Идёт обновление индекса. Откройте план после его завершения."));
    }
    let epoch = journal::epoch(conn).map_err(conflict)?;
    Ok(format!("{generation}-{epoch}"))
}

fn check_revision(state: &AppState, conn: &Connection, expected: &str) -> Result<(), ApiError> {
    if revision(state, conn)? != expected {
        return Err(conflict("План устарел. Откройте раскладку заново."));
    }
    Ok(())
}

async fn api_organize_plan(State(state): State<Arc<AppState>>) -> Result<Json<OrganizePlan>, ApiError> {
    let root = state.root.read().unwrap();
    let conn = state.db.lock().unwrap();
    let token = revision(&state, &conn)?;
    organizer::build_plan(&conn, &root, token).map(Json).map_err(conflict)
}

async fn api_organize_apply(State(state): State<Arc<AppState>>, Json(req): Json<ApplyRequest>)
    -> Result<Json<ApplyResult>, ApiError> {
    let root = state.root.read().unwrap();
    let conn = state.db.lock().unwrap();
    check_revision(&state, &conn, &req.revision)?;
    organizer::apply_plan(&conn, &root, &req).map(Json).map_err(conflict)
}

#[derive(Deserialize)]
struct UndoRequest { revision: String }

async fn api_organize_undo(State(state): State<Arc<AppState>>, Json(req): Json<UndoRequest>)
    -> Result<Json<serde_json::Value>, ApiError> {
    let root = state.root.read().unwrap();
    let conn = state.db.lock().unwrap();
    check_revision(&state, &conn, &req.revision)?;
    journal::advance(&conn).map_err(conflict)?;
    let (restored, conflicts) = journal::undo(&conn, &root).map_err(conflict)?;
    Ok(Json(serde_json::json!({"restored":restored, "errors":conflicts.len(), "conflicts":conflicts,
        "can_undo":journal::latest(&conn, &root).map_err(conflict)?.is_some()})))
}
