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
    pub empty_root: Option<PathBuf>,
    pub readers: crate::DocumentReaders,
    pub _lease: std::fs::File,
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

// A folder switch takes the write lock before changing the generation. Hold the
// read lock through the SQLite read so an old catalog cannot appear under a new root.
fn current_catalog(state: &AppState) -> Result<(
    std::sync::RwLockReadGuard<'_, PathBuf>,
    std::sync::MutexGuard<'_, Connection>,
), StatusCode> {
    let root = state.root.read().unwrap();
    let conn = state.db.lock().unwrap();
    let progress = state.progress.read().unwrap();
    if progress.started_generation != Some(state.generation.load(Ordering::SeqCst))
        || matches!(progress.phase.as_str(), "scanning" | "error") {
        return Err(StatusCode::CONFLICT);
    }
    Ok((root, conn))
}

use crate::model::SearchQuery;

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
        .route("/vendor/three.module.min.js", get(async || (
            [(header::CONTENT_TYPE, "application/javascript")], include_str!("../web/vendor/three.module.min.js")
        )))
        .route("/vendor/OrbitControls.js", get(async || (
            [(header::CONTENT_TYPE, "application/javascript")], include_str!("../web/vendor/OrbitControls.js")
        )))
        .route("/vendor/LICENSE.three", get(async || include_str!("../../licenses/Three-LICENSE.txt")))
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
        .route("/api/file/{id}/project-data", get(api_file_project_data))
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
    if state.empty_root.as_ref() == Some(&*root) { progress.root.clear(); }
    Json(progress)
}

async fn api_forest(State(state): State<Arc<AppState>>) -> Result<Json<ForestPayload>, StatusCode> {
    let (root, conn) = current_catalog(&state)?;
    let root_str = root.to_string_lossy().to_string();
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
    tokio::task::spawn_blocking(move || {
        let (_root, conn) = current_catalog(&state)?;
        let vectors = state.vectors.read().unwrap();
        let neural = state.neural.read().unwrap();
        db::search_files(&conn, &vectors, &neural, &state.embedder, &params)
            .map(Json)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
}

async fn api_file_detail(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<i64>,
) -> Result<Json<crate::model::FileDetail>, StatusCode> {
    let (_root, conn) = current_catalog(&state)?;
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

fn catalog_file(state: &AppState, id: i64, match_revision: bool) -> Result<(PathBuf, String, (u64, i64, u32)), StatusCode> {
    let (root, conn) = current_catalog(state)?;
    let (path, ext, indexed_stamp) = db::load_file_path(&conn, id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let path = verify_inside_root(&root, Path::new(&path)).ok_or(StatusCode::FORBIDDEN)?;
    if match_revision && source_stamp(&path).ok() != Some(indexed_stamp) {
        return Err(StatusCode::CONFLICT);
    }
    Ok((path, ext, indexed_stamp))
}

fn source_stamp(path: &Path) -> std::io::Result<(u64, i64, u32)> {
    let meta = std::fs::metadata(path)?;
    let modified = meta.modified()?.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    Ok((meta.len(), modified.as_secs() as i64, modified.subsec_nanos()))
}

async fn api_file_project_data(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<i64>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let reader = state.readers.project_data.ok_or_else(|| {
        (StatusCode::NOT_IMPLEMENTED, "Читалка проектных данных недоступна.".to_string())
    })?;
    let (path, _, expected) = catalog_file(&state, id, true).map_err(|status| {
        (status, "Оригинал недоступен или изменился. Обновите каталог и выберите файл снова.".to_string())
    })?;
    let data = tokio::task::spawn_blocking(move || {
        if source_stamp(&path).ok() != Some(expected) {
            return Err(conflict("Оригинал изменился. Обновите каталог и выберите файл снова."));
        }
        let value = reader(&path).map_err(|code| {
            let (status, detail) = match code.as_str() {
                "DOCUMENT_CONVERT_UNSUPPORTED" => (StatusCode::UNPROCESSABLE_ENTITY, "Формат не поддерживает чтение проектных данных."),
                "NO_SEARCHABLE_TEXT" => (StatusCode::UNPROCESSABLE_ENTITY, "В прочитанной части файла нет текста."),
                "SOURCE_CHANGED_DURING_INDEXING" => (StatusCode::CONFLICT, "Оригинал изменился во время чтения."),
                "WORKER_TIMEOUT" => (StatusCode::SERVICE_UNAVAILABLE, "Чтение заняло слишком много времени."),
                _ => (StatusCode::SERVICE_UNAVAILABLE, "Не удалось прочитать проектные данные из оригинала."),
            };
            (status, detail.to_string())
        })?;
        if source_stamp(&path).ok() != Some(expected) {
            return Err(conflict("Оригинал изменился во время чтения. Повторите запрос."));
        }
        Ok(Json(value))
    }).await.map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, "Чтение прервано.".to_string()))??;
    Ok(data)
}

#[derive(serde::Serialize, Deserialize)]
pub struct SelectedOriginal {
    root: PathBuf,
    path: PathBuf,
    ext: String,
    pub name: String,
    pub sha256: String,
}

pub fn select_original(state: &AppState, id: i64) -> Result<SelectedOriginal, StatusCode> {
    let (root, path, file) = {
        let (root, conn) = current_catalog(state)?;
        let file = db::load_file_detail(&conn, id)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .ok_or(StatusCode::NOT_FOUND)?.file;
        if !matches!(file.ext.as_str(), "dwg" | "rvt" | "ifc") || state.readers.engineering(&file.ext).is_none() {
            return Err(StatusCode::UNPROCESSABLE_ENTITY);
        }
        let path = verify_inside_root(&root, Path::new(&file.path)).ok_or(StatusCode::FORBIDDEN)?;
        (root.clone(), path, file)
    };
    let expected = (file.size, file.mtime, file.mtime_ns);
    if source_stamp(&path).ok() != Some(expected) {
        return Err(StatusCode::CONFLICT);
    }
    let sha256 = indexer::sha256_file(&path).ok_or(StatusCode::NOT_FOUND)?;
    if source_stamp(&path).ok() != Some(expected) || file.hash.as_ref().is_some_and(|hash| hash != &sha256) {
        return Err(StatusCode::CONFLICT);
    }
    Ok(SelectedOriginal { root, path, ext: file.ext, name: file.name, sha256 })
}

impl SelectedOriginal {
    pub fn read(&self, reader: crate::FormatReader, question: &str) -> Result<serde_json::Value, &'static str> {
        let path = verify_inside_root(&self.root, &self.path).filter(|path| path == &self.path)
            .ok_or("ATTACHMENT_NOT_FOUND")?;
        if indexer::sha256_file(&path).as_ref() != Some(&self.sha256) {
            return Err("FOLDER_SOURCE_CHANGED");
        }
        let mut readers = crate::DocumentReaders::default();
        match self.ext.as_str() {
            "dwg" => readers.dwg = Some(reader),
            "rvt" => readers.rvt = Some(reader),
            "ifc" => readers.ifc = Some(reader),
            _ => return Err("ATTACHMENT_FORMAT_UNSUPPORTED"),
        }
        let extracted = indexer::extract_original_text(0, &path, &self.ext, readers, question);
        if indexer::sha256_file(&path).as_ref() != Some(&self.sha256) {
            return Err("FOLDER_SOURCE_CHANGED");
        }
        if extracted.content.trim().is_empty() {
            return Err("ATTACHMENT_READ_FAILED");
        }
        let citations = build_ask_passages(&extracted.content, question, true);
        let mut text = format!("Оригинал: {}. Ниже выдержки из прочитанной части; охват модели может быть неполным.", self.name);
        if let Some(excerpt) = extracted.engineering_excerpt {
            text.push_str("\nСохранённая запись: ");
            text.push_str(&serde_json::to_string(&excerpt).map_err(|_| "ATTACHMENT_READ_FAILED")?);
        }
        for citation in citations {
            text.push_str(&format!("\n{} извлечённого текста:\n{}", citation.locator, citation.text));
        }
        if !text.contains('\n') {
            text.push_str("\nПо вопросу в прочитанной части совпадений нет.");
        }
        Ok(serde_json::json!({"text":text,"name":self.name,"source_sha256":self.sha256,"truncated":true,"media_type":"document"}))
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

#[derive(Deserialize)]
struct RawQuery { attachment: Option<bool> }

async fn api_file_raw(
    Query(options): Query<RawQuery>,
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    let (safe_path, ext, _) = match catalog_file(&state, id, false) {
        Ok(file) => file,
        Err(status) => return status.into_response(),
    };
    match tokio::fs::File::open(&safe_path).await {
        Ok(file) => {
            use tokio::io::AsyncReadExt;
            let body = if options.attachment == Some(true) {
                const MAX: u64 = 50 * 1024 * 1024;
                if !file.metadata().await.is_ok_and(|meta| meta.len() <= MAX) {
                    return StatusCode::PAYLOAD_TOO_LARGE.into_response();
                }
                axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(file.take(MAX + 1)))
            } else {
                axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(file))
            };
            let mime = mime_for_ext(&ext);
            ([(header::CONTENT_TYPE, mime), (header::CONTENT_SECURITY_POLICY, "sandbox; default-src 'none'"), (header::X_CONTENT_TYPE_OPTIONS, "nosniff")], body).into_response()
        }
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn api_file_reveal(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<i64>,
) -> StatusCode {
    let (safe_path, _, _) = match catalog_file(&state, id, false) {
        Ok(file) => file,
        Err(status) => return status,
    };
    open_in_desktop(&safe_path, true)
}

fn open_in_desktop(path: &Path, reveal: bool) -> StatusCode {
    #[cfg(target_os = "macos")]
    let mut command = Command::new("/usr/bin/open");
    #[cfg(target_os = "macos")]
    if reveal { command.arg("-R"); }
    #[cfg(target_os = "windows")]
    let mut command = Command::new("explorer.exe");
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let mut command = Command::new("xdg-open");
    #[cfg(target_os = "windows")]
    if reveal { command.arg(format!("/select,{}", path.display())); } else { command.arg(path); }
    #[cfg(target_os = "macos")]
    command.arg(path);
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    command.arg(if reveal { path.parent().unwrap_or(path) } else { path });
    match command.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || { let _ = child.wait(); });
            StatusCode::OK
        }
        Err(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

async fn api_file_open(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<i64>,
) -> StatusCode {
    let (safe_path, _, _) = match catalog_file(&state, id, true) {
        Ok(file) => file,
        Err(status) => return status,
    };
    let extension = safe_path.extension().and_then(|value| value.to_str()).unwrap_or_default().to_ascii_lowercase();
    let document = matches!(extension.as_str(),
        "txt" | "csv" | "md" | "pdf" | "rtf" | "doc" | "docx" | "xls" | "xlsx" |
        "ppt" | "pptx" | "odt" | "ods" | "odp" | "png" | "jpg" | "jpeg" | "webp" |
        "bmp" | "gif" | "tif" | "tiff" | "dwg" | "dxf" | "ifc" | "rvt" | "rfa");
    open_in_desktop(&safe_path, !document)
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
        let (_root, conn) = current_catalog(&state).map_err(|code| (code, "Папка обновляется".to_string()))?;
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

fn build_ask_passages(content: &str, question: &str, require_match: bool) -> Vec<AskPassage> {
    let mut blocks = Vec::new();
    let mut text = String::new();
    let mut length = 0;
    let mut first = 1;
    let mut last = 1;
    for (i, line) in content.lines().enumerate() {
        let line_no = i + 1;
        if !text.is_empty() {
            text.push('\n');
            length += 1;
        }
        for ch in line.chars() {
            if length >= 750 {
                blocks.push((first, last, std::mem::take(&mut text)));
                length = 0;
            }
            if length == 0 { first = line_no; }
            last = line_no;
            text.push(ch);
            length += 1;
        }
    }
    if !text.trim().is_empty() { blocks.push((first, last, text)); }

    let q_terms: Vec<String> = question
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 2 || (!w.is_empty() && w.bytes().all(|c| c.is_ascii_digit())))
        .map(str::to_owned)
        .collect();
    let exact_phrase = (q_terms.len() > 1)
        .then(|| question.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase());

    let mut scored: Vec<_> = blocks
        .into_iter()
        .enumerate()
        .map(|(ord, (s, e, text))| {
            let low = text.to_lowercase();
            let hits = q_terms.iter().filter(|term| {
                if term.bytes().all(|c| c.is_ascii_digit()) {
                    low.split(|c: char| !c.is_alphanumeric()).any(|word| word == term.as_str())
                } else { low.contains(term.as_str()) }
            }).count();
            let exact = exact_phrase.as_ref().is_some_and(|phrase| {
                hits == q_terms.len() && low.split_whitespace().collect::<Vec<_>>().join(" ").contains(phrase)
            });
            (exact, hits, ord, s, e, text)
        })
        .collect();
    if require_match {
        let has_exact = scored.iter().any(|row| row.0);
        scored.retain(|row| if has_exact { row.0 } else { row.1 > 0 });
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)).then_with(|| a.2.cmp(&b.2)));
    scored.truncate(4);
    scored.sort_by_key(|row| row.2);

    scored
        .into_iter()
        .enumerate()
        .map(|(i, (_, _, _, first, last, text))| AskPassage {
            index: i + 1,
            locator: format!("Строки {first}–{last}"),
            text,
        })
        .collect()
}

#[cfg(test)]
#[test]
fn exact_quote_keeps_the_phrase_and_excludes_loose_matches() {
    let filler = "Control annotation ".repeat(90);
    let text = format!("{filler}\nControl marker 47129");
    let passages = build_ask_passages(&text, "Control marker 47129", true);
    assert_eq!(passages.len(), 1);
    assert!(passages[0].text.contains("Control marker 47129"));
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
    let (file, safe_path) = {
        let (root, conn) = current_catalog(&state)
            .map_err(|status| (status, "Папка обновляется. Повторите поиск.".to_string()))?;
        let file = db::load_file_detail(&conn, id)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .ok_or_else(|| (StatusCode::NOT_FOUND, "Файл не найден. Повторите поиск.".to_string()))?.file;
        let path = verify_inside_root(&root, Path::new(&file.path))
            .ok_or_else(|| (StatusCode::FORBIDDEN, "Оригинал недоступен в выбранной папке.".to_string()))?;
        (file, path)
    };
    let readers = state.readers;
    let (extracted, source_size, source_changed) = tokio::task::spawn_blocking({
        let question = question.clone();
        let ext = file.ext.clone();
        let stamp = (file.size, file.mtime, file.mtime_ns);
        move || {
            let before = source_stamp(&safe_path)
                .map_err(|_| (StatusCode::NOT_FOUND, "Оригинал недоступен".to_string()))?;
            let extracted = indexer::extract_original_text(id, &safe_path, &ext, readers, &question);
            if source_stamp(&safe_path).ok() != Some(before) {
                return Err(conflict("Оригинал изменился во время чтения. Повторите запрос."));
            }
            Ok((extracted, before.0, before != stamp))
        }
    })
        .await.map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Не удалось прочитать файл".to_string()))??;
    let full_text = extracted.content;
    let text_truncated = extracted.engineering_coverage.is_some_and(|coverage| coverage.text_truncated);
    let citations = build_ask_passages(&full_text, &question, !state.llm.is_available());
    let partial = source_size > 256 * 1024 || full_text.chars().count() >= 80_000
        || !matches!(file.ext.as_str(), "txt" | "md" | "log" | "csv" | "json")
        || citations.iter().map(|p| p.text.chars().filter(|c| !c.is_whitespace()).count()).sum::<usize>()
           < full_text.chars().filter(|c| !c.is_whitespace()).count();
    let coverage_note = if full_text.trim().is_empty() {
        "Из оригинала не удалось извлечь текст.".to_string()
    } else if citations.is_empty() && extracted.engineering_excerpt.is_some() {
        "Найдена сохранённая запись в оригинале.".to_string()
    } else if citations.is_empty() && text_truncated {
        "В прочитанной части совпадений нет. Достигнут предел текста.".to_string()
    } else if citations.is_empty() {
        "В прочитанном тексте совпадений по запросу нет.".to_string()
    } else if text_truncated {
        "Достигнут предел текста. Номера строк относятся к прочитанной части.".to_string()
    } else if partial {
        format!("Отобрано фрагментов: {}. Номера строк относятся к извлечённому тексту.", citations.len())
    } else {
        "Прочитан весь текст оригинала.".to_string()
    };

    let answer = if citations.is_empty() {
        None
    } else if state.llm.is_available() {
        let llm = state.llm.clone();
        let name = file.name.clone();
        let rel = file.rel_path.clone();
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
        "id": file.id,
        "name": file.name,
        "rel_path": file.rel_path,
        "source_changed": source_changed,

        "read_mode": "direct_original",
        "partial": partial,
        "coverage_note": coverage_note,
        "engineering_excerpt": extracted.engineering_excerpt,
        "citations": citations,
        "answer": answer
    })))
}

async fn api_semantic_enable(State(state): State<Arc<AppState>>) -> StatusCode {
    if !state.embedder.is_available() { return StatusCode::SERVICE_UNAVAILABLE; }
    let root = state.root.read().unwrap();
    if state.db.lock().unwrap().execute("INSERT OR IGNORE INTO semantic_roots(path) VALUES (?1)", [root.to_string_lossy().as_ref()]).is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR;
    }
    state.semantic_enabled.store(true, Ordering::SeqCst);
    spawn_reindex(&state, root.clone());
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
    let readers = state.readers;
    std::thread::spawn(move || {
        let _only_writer = worker.lock().unwrap();
        if generation.load(Ordering::SeqCst) != next_gen { return; }
        indexer::run_full_index(
            root, db_conn, vectors, neural, embedder, llm, semantic_enabled, progress, generation, next_gen, readers,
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
    let enabled = state.db.lock().unwrap().query_row("SELECT EXISTS(SELECT 1 FROM semantic_roots WHERE path=?1)", [new_root.to_string_lossy().as_ref()], |row| row.get::<_, bool>(0));
    let Ok(enabled) = enabled else { return StatusCode::INTERNAL_SERVER_ERROR; };
    if state.empty_root.is_some() && state.db.lock().unwrap().execute("INSERT OR REPLACE INTO workspace_folder(singleton,path) VALUES (1,?1)", [new_root.to_string_lossy().as_ref()]).is_err() { return StatusCode::INTERNAL_SERVER_ERROR; }
    state.semantic_enabled.store(enabled, Ordering::SeqCst);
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
