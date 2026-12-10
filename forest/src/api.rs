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
pub(crate) fn current_catalog(state: &AppState) -> Result<(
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

pub(crate) struct RegistryInput {
    pub id: i64,
    pub name: String,
    pub ext: String,
    pub data: String,
    pub partial: bool,
    pub annotations: crate::model::FileAnnotations,
}

pub(crate) struct RegistryTotals {
    pub files: usize,
    pub unread: usize,
    pub examples: Vec<String>,
}

pub(crate) fn registry_batch(
    state: &AppState, revision: u64, after_id: i64,
) -> Result<(Option<RegistryTotals>, Vec<RegistryInput>), &'static str> {
    let (_root, conn) = current_catalog(state).map_err(|_| "FOLDER_SOURCE_CHANGED")?;
    if state.generation.load(Ordering::SeqCst) != revision
        || state.progress.read().unwrap().phase != "ready"
    {
        return Err("FOLDER_SOURCE_CHANGED");
    }
    let totals = if after_id == 0 {
        let (files, unread) = conn.query_row(
            "SELECT count(*), coalesce(sum(project_data IS NULL AND text_status NOT IN ('indexed','ocr')),0)
             FROM files", [], |row| Ok((row.get::<_, i64>(0)? as usize, row.get::<_, i64>(1)? as usize)),
        ).map_err(|_| "FOLDER_UNAVAILABLE")?;
        let examples = if unread == 0 { Vec::new() } else {
            conn.prepare(
                "SELECT rel_path FROM files WHERE project_data IS NULL
                 AND text_status NOT IN ('indexed','ocr') ORDER BY id LIMIT 5",
            ).map_err(|_| "FOLDER_UNAVAILABLE")?
                .query_map([], |row| row.get::<_, String>(0)).map_err(|_| "FOLDER_UNAVAILABLE")?
                .collect::<rusqlite::Result<Vec<_>>>().map_err(|_| "FOLDER_UNAVAILABLE")?
        };
        Some(RegistryTotals { files, unread, examples })
    } else { None };
    let mut statement = conn.prepare(
        "SELECT id,rel_path,ext,project_data,
          (coalesce(json_extract(engineering_coverage,'$.reader_reported_gaps')=1,0)
           OR coalesce(json_extract(engineering_coverage,'$.text_truncated')=1,0)
           OR coalesce(json_extract(pdf_read,'$.failed_pages')>0,0)
           OR coalesce(json_extract(pdf_read,'$.deferred_pages')>0,0)
           OR coalesce(json_extract(pdf_read,'$.text_truncated')=1,0))
         FROM files WHERE id>?1 AND project_data IS NOT NULL ORDER BY id LIMIT 32",
    ).map_err(|_| "FOLDER_UNAVAILABLE")?;
    let rows = statement.query_map([after_id], |r| {
        let id = r.get(0)?;
        Ok(RegistryInput { id, name:r.get(1)?, ext:r.get(2)?, data:r.get(3)?, partial:r.get(4)?,
            annotations: db::file_annotations(&conn, id)? })
    }).map_err(|_| "FOLDER_UNAVAILABLE")?.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| "FOLDER_UNAVAILABLE")?;
    Ok((totals, rows))
}

pub(crate) fn registry_file_previews(state: &AppState, revision: u64) -> Result<Vec<serde_json::Value>, &'static str> {
    let (_root, conn) = current_catalog(state).map_err(|_| "FOLDER_SOURCE_CHANGED")?;
    if state.generation.load(Ordering::SeqCst) != revision { return Err("FOLDER_SOURCE_CHANGED"); }
    let mut statement = conn.prepare(
        "SELECT id,rel_path FROM files f
         WHERE snippet_preview<>'' OR EXISTS(SELECT 1 FROM folder_file_topics t WHERE t.path=f.path)
         ORDER BY EXISTS(SELECT 1 FROM folder_file_topics t WHERE t.path=f.path) DESC, id LIMIT 8",
    ).map_err(|_| "FOLDER_UNAVAILABLE")?;
    let previews = statement.query_map([], |row| {
        let id = row.get::<_, i64>(0)?;
        let name = row.get::<_, String>(1)?;
        let annotations = db::file_annotations(&conn,id)?;
        Ok(serde_json::json!({"id":id,"name":name,"annotations":annotations}))
    }).map_err(|_| "FOLDER_UNAVAILABLE")?.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| "FOLDER_UNAVAILABLE")?;
    Ok(previews)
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
        .route("/api/connected-roots", get(api_connected_roots))
        .route("/api/topics/rename", post(api_rename_topic))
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
        .route("/api/file/{id}/topics", post(api_file_topics))
        .route("/api/semantic/enable", post(api_semantic_enable))
        .route("/api/switch-root", post(api_switch_root))
        .route("/api/add-root", post(api_add_root))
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

async fn api_roots(State(state): State<Arc<AppState>>) -> Json<Vec<PathBuf>> {
    let mut roots = db::workspace_roots(&state.db.lock().unwrap()).unwrap_or_default();
    let suggestions = std::env::home_dir().into_iter()
        .flat_map(|home| ["Downloads","Desktop","Documents"].map(|name| home.join(name)))
        .filter(|path| path.is_dir());
    for path in suggestions {
        if !roots.contains(&path) { roots.push(path); }
    }
    Json(roots)
}

async fn api_connected_roots(State(state): State<Arc<AppState>>) -> Result<Json<Vec<PathBuf>>, StatusCode> {
    db::workspace_roots(&state.db.lock().unwrap()).map(Json).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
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

async fn api_status(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let root = state.root.read().unwrap();
    let mut progress = state.progress.read().unwrap().clone();
    progress.semantic_enabled = state.semantic_enabled.load(Ordering::SeqCst);
    progress.db_bytes = measure_db_bytes(&state.db_path);
    let revision = state.generation.load(Ordering::SeqCst);
    if progress.started_generation != Some(revision) {
        progress.root = root.to_string_lossy().into_owned();
        progress.phase = "scanning".into();
        progress.total_files = 0;
    }
    if state.empty_root.as_ref() == Some(&*root) { progress.root.clear(); }
    let mut result = serde_json::json!(progress);
    result["index_revision"] = serde_json::json!(revision.to_string());
    Json(result)
}

async fn api_forest(State(state): State<Arc<AppState>>) -> Result<Json<ForestPayload>, StatusCode> {
    let (root, conn) = current_catalog(&state)?;
    let root_str = root.to_string_lossy().to_string();
    let groves = db::load_groves(&conn).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let semantic_groves =
        db::load_semantic_groves(&conn).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let manual_topics = db::manual_topics(&conn).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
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
        manual_topics,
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
        db::search_files(&conn, &vectors, &neural, &state.embedder, &params, state.readers.search_stem)
            .map(Json)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
}

pub(crate) fn semantic_candidates(
    state: &AppState, mut query: SearchQuery, discover: bool,
) -> Result<crate::SemanticCandidates, StatusCode> {
    query.all = None;
    query.limit = Some(48);
    let (_root, conn) = current_catalog(state)?;
    let generation = state.generation.load(Ordering::SeqCst);
    let results = db::search_files(&conn, &state.vectors.read().unwrap(), &state.neural.read().unwrap(),
        &state.embedder, &query, state.readers.search_stem).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut sample = conn.prepare("SELECT substr(content, 1, 12000) FROM files_fts WHERE rowid=?1")
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut sections = |id| {
        let text: String = sample.query_row([id], |row| row.get(0))
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let chars: Vec<char> = text.chars().collect();
        let mut sections = Vec::new();
        for start in [0, 3200, 6400, 9600] {
            if start >= chars.len() { break; }
            let body: String = chars[start..chars.len().min(start + 3500)].iter().collect();
            if !body.trim().is_empty() { sections.push(body); }
        }
        Ok::<_, StatusCode>(sections)
    };
    let mut passages = Vec::new();
    for hit in &results.hits {
        passages.extend(sections(hit.id)?.into_iter().map(|body| (hit.id, format!("{}\n{body}", hit.name))));
    }
    let mut discovery = Vec::new();
    if discover && state.progress.read().unwrap().completed_generation == Some(generation) {
        query.q.clear();
        query.limit = Some(256);
        let eligible = db::search_files(&conn, &state.vectors.read().unwrap(), &state.neural.read().unwrap(),
            &state.embedder, &query, state.readers.search_stem).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        for hit in eligible.hits {
            if results.hits.iter().any(|local| local.id == hit.id) { continue; }
            let bodies = sections(hit.id)?;
            if !bodies.is_empty() {
                let passages = bodies.into_iter().map(|body| format!("{}\n{body}", hit.name)).collect();
                discovery.push((hit, passages));
            }
        }
    }
    if state.generation.load(Ordering::SeqCst) != generation { return Err(StatusCode::CONFLICT); }
    Ok(crate::SemanticCandidates { generation, results, passages, discovery })
}

async fn api_file_detail(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<i64>,
) -> Result<Json<crate::model::FileDetail>, StatusCode> {
    let (_root, conn) = current_catalog(&state)?;
    match db::load_file_detail(&conn, id).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)? {
        Some(mut detail) => {
            if let Some(pdf) = detail.pdf_read.as_mut() {
                pdf.page_starts.clear();
                pdf.source_sha256 = None;
            }
            if let Some(archive) = detail.archive_read.as_mut() {
                archive.members.clear();
                archive.source_sha256 = None;
            }
            Ok(Json(detail))
        }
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

pub(crate) fn verify_catalog_path(conn: &Connection, root: &Path, candidate: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut roots = db::workspace_roots(conn).ok()?;
    if roots.is_empty() { roots.push(root.to_path_buf()); }
    for prefix in roots {
        if candidate.starts_with(&prefix) && prefix.canonicalize().ok().as_ref() == Some(&prefix) {
            if let Some(path) = verify_inside_root(&prefix, candidate) { return Some((prefix, path)); }
        }
    }
    None
}

pub(crate) fn catalog_file(state: &AppState, id: i64, match_revision: bool) -> Result<(PathBuf, String, (u64, i64, u32)), StatusCode> {
    let (root, conn) = current_catalog(state)?;
    let (path, ext, indexed_stamp) = db::load_file_path(&conn, id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let (_, path) = verify_catalog_path(&conn, &root, Path::new(&path)).ok_or(StatusCode::FORBIDDEN)?;
    if match_revision && source_stamp(&path).ok() != Some(indexed_stamp) {
        return Err(StatusCode::CONFLICT);
    }
    Ok((path, ext, indexed_stamp))
}

pub(crate) fn source_stamp(path: &Path) -> std::io::Result<(u64, i64, u32)> {
    let meta = std::fs::metadata(path)?;
    let modified = meta.modified()?.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    Ok((meta.len(), modified.as_secs() as i64, modified.subsec_nanos()))
}

async fn api_file_project_data(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<i64>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Json(detail) = api_file_detail(State(state), AxumPath(id))
        .await
        .map_err(|status| (status, "Карточка недоступна.".to_string()))?;
    detail.project_data.map(Json).ok_or_else(|| {
        (StatusCode::NOT_FOUND, "В индексе нет проектных данных для файла.".to_string())
    })
}

#[derive(Deserialize)]
struct FileTopics { topics: Vec<String> }

fn clean_topic(name: &str) -> (String,String) {
    let label = name.split_whitespace().collect::<Vec<_>>().join(" ");
    (label.to_lowercase().replace('ё', "е"), label)
}

fn valid_topic(name: &str) -> bool {
    name.trim().chars().count() <= 80 && !name.chars().any(|ch| ch.is_control() || ch == ',')
}

async fn api_file_topics(
    State(state): State<Arc<AppState>>, AxumPath(id): AxumPath<i64>, Json(input): Json<FileTopics>,
) -> Result<Json<crate::model::FileAnnotations>, ApiError> {
    if input.topics.len() > 12 || input.topics.iter().any(|label| !valid_topic(label))
    {
        return Err((StatusCode::BAD_REQUEST, "Можно указать до 12 тем, до 80 символов каждая.".into()));
    }
    let mut seen = std::collections::BTreeSet::new();
    let topics: Vec<_> = input.topics.iter().map(|name| clean_topic(name))
        .filter(|(key,_)| !key.is_empty() && seen.insert(key.clone())).collect();
    let (_root, conn) = current_catalog(&state).map_err(|code| (code, "Папка обновляется.".into()))?;
    if db::load_file_path(&conn, id).map_err(registry_storage_error)?.is_none() {
        return Err((StatusCode::NOT_FOUND, "Файл не найден.".into()));
    }
    db::set_topics(&conn, id, &topics).map_err(registry_storage_error)?;
    db::file_annotations(&conn, id).map(Json).map_err(registry_storage_error)
}

#[derive(Deserialize)]
struct RenameTopic { key: String, label: String }

async fn api_rename_topic(
    State(state): State<Arc<AppState>>, Json(input): Json<RenameTopic>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !valid_topic(&input.label) || input.label.trim().is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Введите новое имя темы, до 80 символов.".into()));
    }
    let (key,label) = clean_topic(&input.label);
    let (_root, conn) = current_catalog(&state).map_err(|code| (code, "Папка обновляется.".into()))?;
    let tx = conn.unchecked_transaction().map_err(registry_storage_error)?;
    if key != input.key && tx.query_row("SELECT EXISTS(SELECT 1 FROM folder_file_topics WHERE topic_key=?1)",
        [&key], |row| row.get::<_, bool>(0)).map_err(registry_storage_error)?
    {
        return Err((StatusCode::CONFLICT, "Тема с таким именем уже есть.".into()));
    }
    let changed = tx.execute("UPDATE folder_file_topics SET topic_key=?2,label=?3 WHERE topic_key=?1",
        rusqlite::params![input.key,key,label]).map_err(registry_storage_error)?;
    if changed == 0 { return Err((StatusCode::NOT_FOUND, "Тема не найдена.".into())); }
    tx.commit().map_err(registry_storage_error)?;
    Ok(Json(serde_json::json!({"key":key,"label":label,"count":changed})))
}

fn registry_storage_error(_: rusqlite::Error) -> ApiError {
    (StatusCode::INTERNAL_SERVER_ERROR, "Данные карточки недоступны.".into())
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
        let (root, path) = verify_catalog_path(&conn, &root, Path::new(&file.path)).ok_or(StatusCode::FORBIDDEN)?;
        (root, path, file)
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
struct RawQuery { attachment: Option<bool>, sha256: Option<String>, member: Option<u32> }

async fn api_file_raw(
    Query(options): Query<RawQuery>,
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    let (safe_path, ext, _) = match catalog_file(&state, id, false) {
        Ok(file) => file,
        Err(status) => return status.into_response(),
    };
    if let Some(member) = options.member {
        let Some(expected) = options.sha256.filter(|sha| sha.len() == 64 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .filter(|_| crate::archive::supports_path(&safe_path)) else { return StatusCode::BAD_REQUEST.into_response(); };
        return match tokio::task::spawn_blocking(move || crate::archive::download(&safe_path, member, &expected)).await {
            Ok(Ok((name, contents))) => {
                let filename = name.rsplit('/').next().unwrap_or(&name);
                let encoded = percent_encoding::utf8_percent_encode(filename, percent_encoding::NON_ALPHANUMERIC);
                let disposition = format!("attachment; filename*=UTF-8''{encoded}");
                ([
                    (header::CONTENT_TYPE, "application/octet-stream".to_string()),
                    (header::CONTENT_DISPOSITION, disposition),
                    (header::CACHE_CONTROL, "no-store".to_string()),
                    (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
                ], contents).into_response()
            }
            Ok(Err(crate::archive::ReadError::Changed)) => StatusCode::CONFLICT.into_response(),
            Ok(Err(crate::archive::ReadError::Limit)) => StatusCode::PAYLOAD_TOO_LARGE.into_response(),
            Ok(Err(crate::archive::ReadError::Missing)) => StatusCode::NOT_FOUND.into_response(),
            Ok(Err(crate::archive::ReadError::Invalid)) => StatusCode::UNPROCESSABLE_ENTITY.into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };
    }
    let verified_download = options.sha256.is_some() && options.attachment == Some(true);
    let file_name = verified_download.then(|| safe_path.file_name().unwrap_or_default().to_string_lossy().into_owned());
    let file = if let Some(expected) = options.sha256 {
        if !(ext == "pdf" || verified_download) || expected.len() != 64
            || !expected.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return StatusCode::BAD_REQUEST.into_response();
        }
        match tokio::task::spawn_blocking(move || {
            use std::io::{Seek, SeekFrom};
            let mut options = std::fs::OpenOptions::new();
            options.read(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                options.share_mode(1);
            }
            let mut file = options.open(safe_path).map_err(|_| StatusCode::NOT_FOUND)?;
            let metadata = file.metadata().map_err(|_| StatusCode::NOT_FOUND)?;
            let max_verified = if verified_download { 64 } else { 512 } * 1024 * 1024;
            if metadata.len() > max_verified {
                return Err(StatusCode::PAYLOAD_TOO_LARGE);
            }
            if indexer::sha256_open_file(&mut file).as_deref() != Some(&expected)
                || file.metadata().and_then(|current| current.modified()).ok() != metadata.modified().ok()
            {
                return Err(StatusCode::CONFLICT);
            }
            file.seek(SeekFrom::Start(0)).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            Ok(tokio::fs::File::from_std(file))
        }).await {
            Ok(Ok(file)) => Ok(file),
            Ok(Err(status)) => return status.into_response(),
            Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    } else {
        tokio::fs::File::open(&safe_path).await
    };
    match file {
        Ok(file) => {
            use tokio::io::AsyncReadExt;
            let body = if options.attachment == Some(true) && !verified_download {
                const MAX: u64 = 50 * 1024 * 1024;
                if !file.metadata().await.is_ok_and(|meta| meta.len() <= MAX) {
                    return StatusCode::PAYLOAD_TOO_LARGE.into_response();
                }
                axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(file.take(MAX + 1)))
            } else {
                axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(file))
            };
            let mime = if verified_download { "application/octet-stream" } else { mime_for_ext(&ext) };
            let mut response = ([(header::CONTENT_TYPE, mime), (header::CACHE_CONTROL, "no-store"), (header::CONTENT_SECURITY_POLICY, "sandbox; default-src 'none'"), (header::X_CONTENT_TYPE_OPTIONS, "nosniff")], body).into_response();
            if let Some(name) = file_name {
                let encoded = percent_encoding::utf8_percent_encode(&name, percent_encoding::NON_ALPHANUMERIC);
                if let Ok(value) = header::HeaderValue::from_str(&format!("attachment; filename*=UTF-8''{encoded}")) {
                    response.headers_mut().insert(header::CONTENT_DISPOSITION, value);
                }
            }
            response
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
    excerpt_anchor: Option<String>,
}

fn build_ask_passages(content: &str, question: &str, require_match: bool) -> Vec<AskPassage> {
    build_addressed_passages(content, question, require_match, &[], None)
}

fn build_addressed_passages(
    content: &str, question: &str, require_match: bool, page_starts: &[(u32, usize)],
    search_stem: Option<fn(&str) -> Option<String>>,
) -> Vec<AskPassage> {
    let mut blocks = Vec::new();
    let mut collect = |page, content: &str| {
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
                    blocks.push((page, first, last, std::mem::take(&mut text)));
                    length = 0;
                }
                if length == 0 { first = line_no; }
                last = line_no;
                text.push(ch);
                length += 1;
            }
        }
        if !text.trim().is_empty() { blocks.push((page, first, last, text)); }
    };
    if page_starts.is_empty() {
        collect(None, content);
    } else {
        for (index, &(page, start)) in page_starts.iter().enumerate() {
            let end = page_starts.get(index + 1).map_or(content.len(), |&(_, end)| end);
            if let Some(text) = content.get(start..end) { collect(Some(page), text); }
        }
    }

    let q_terms: Vec<String> = question
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 2 || (!w.is_empty() && w.bytes().all(|c| c.is_ascii_digit())))
        .map(str::to_owned)
        .collect();
    let exact_phrase = (q_terms.len() > 1)
        .then(|| question.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase());
    let search_stem = search_stem.filter(|_| !q_terms.iter().any(|term| term.chars().any(|c| c.is_numeric())));
    let stems: Vec<_> = q_terms.iter().map(|term| {
        search_stem.and_then(|stem| stem(term)).filter(|stem| {
            stem != term && stem.chars().count() >= 4 && stem.chars().all(char::is_alphabetic)
        })
    }).collect();

    let mut scored: Vec<_> = blocks
        .into_iter()
        .enumerate()
        .map(|(ord, (page, s, e, text))| {
            let low = text.to_lowercase();
            let exact_hits = q_terms.iter().filter(|term| {
                if term.chars().any(|c| c.is_numeric()) {
                    low.split(|c: char| !c.is_alphanumeric()).any(|word| word == term.as_str())
                } else {
                    low.contains(term.as_str())
                }
            }).count();
            let stem_hits = q_terms.iter().zip(&stems).filter(|(term, stem)| {
                stem.as_ref().is_some_and(|stem| !low.contains(term.as_str())
                    && low.split(|c: char| !c.is_alphanumeric()).any(|word| word.starts_with(stem)))
            }).count();
            let exact = exact_phrase.as_ref().is_some_and(|phrase| {
                exact_hits == q_terms.len() && low.split_whitespace().collect::<Vec<_>>().join(" ").contains(phrase)
            });
            (exact, exact_hits, stem_hits, ord, page, s, e, text)
        })
        .collect();
    if require_match {
        let has_exact = scored.iter().any(|row| row.0);
        scored.retain(|row| if has_exact { row.0 } else { row.1 + row.2 > 0 });
    }
    scored.sort_by(|a, b| (b.0, b.1, b.2).cmp(&(a.0, a.1, a.2)).then_with(|| a.3.cmp(&b.3)));
    scored.truncate(4);
    scored.sort_by_key(|row| row.3);

    scored
        .into_iter()
        .enumerate()
        .map(|(i, (_, _, _, _, page, first, last, text))| AskPassage {
            index: i + 1,
            locator: page.map_or_else(|| format!("Строки {first}–{last}"), |page| format!("Страница PDF {page}")),
            text,
            page,
            archive_member: None,
            section_address: None,
        })
        .collect()
}

fn archive_passages(
    content: &str, question: &str, archive: &crate::ArchiveRead, search_stem: Option<fn(&str) -> Option<String>>,
) -> Vec<AskPassage> {
    let starts: Vec<_> = archive.members.iter().map(|member| (member.number, member.start)).collect();
    build_addressed_passages(content, question, true, &starts, search_stem).into_iter()
        .filter_map(|mut passage| {
            let number = passage.page.take()?;
            let member = archive.members.iter().find(|member| member.number == number)?;
            passage.locator = format!("В архиве · {}", member.name);
            passage.archive_member = Some(number);
            Some(passage)
        }).collect()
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
    let anchor = body.excerpt_anchor.filter(|text| !text.trim().is_empty() && text.chars().count() <= 80);
    let (file, safe_path, pdf_index, archive_index, indexed_text, project_data) = {
        let (root, conn) = current_catalog(&state)
            .map_err(|status| (status, "Папка обновляется. Повторите поиск.".to_string()))?;
        let detail = db::load_file_detail(&conn, id)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .ok_or_else(|| (StatusCode::NOT_FOUND, "Файл не найден. Повторите поиск.".to_string()))?;
        let file = detail.file;
        let (_, path) = verify_catalog_path(&conn, &root, Path::new(&file.path))
            .ok_or_else(|| (StatusCode::FORBIDDEN, "Оригинал недоступен в выбранной папке.".to_string()))?;
        let indexed_text = (detail.pdf_read.as_ref().is_some_and(|pdf| !pdf.page_starts.is_empty())
            || detail.archive_read.as_ref().is_some_and(|archive| !archive.members.is_empty()))
            .then(|| db::load_indexed_text(&conn, id).ok()).flatten();
        (file, path, detail.pdf_read, detail.archive_read, indexed_text, detail.project_data)
    };
    let readers = state.readers;
    let mut registry_rows = project_data.as_ref()
        .map_or_else(Vec::new, |data| crate::registry::matching_rows(data, &question, readers.search_stem));
    let registry_match = !registry_rows.is_empty();
    let archive_scratch = state.db_path.with_extension("archive-tmp");
    let indexed_sha = pdf_index.as_ref().and_then(|pdf| pdf.source_sha256.clone())
        .or_else(|| archive_index.as_ref().and_then(|archive| archive.source_sha256.clone()));
    let (extracted, citations, targeted, source_size, source_changed, source_sha256) = tokio::task::spawn_blocking({
        let question = anchor.clone().unwrap_or_else(|| question.clone());
        let ext = file.ext.clone();
        let stamp = (file.size, file.mtime, file.mtime_ns);
        let require_match = !state.llm.is_available();
        move || {
            let before = source_stamp(&safe_path)
                .map_err(|_| (StatusCode::NOT_FOUND, "Оригинал недоступен".to_string()))?;
            let targeted = indexed_text.as_ref().zip(pdf_index).zip(indexed_sha.as_deref())
                .filter(|_| ext == "pdf" && before == stamp)
                .and_then(|((text, pdf), hash)| {
                    let mut pages: Vec<_> = build_addressed_passages(&text, &question, true, &pdf.page_starts, readers.search_stem)
                        .iter().filter_map(|passage| passage.page).collect();
                    pages.dedup();
                    if pages.is_empty() { return None; }
                    let source = indexer::extract_original_pdf_pages(id, &safe_path, readers, &pages, hash);
                    let citations = build_addressed_passages(&source.content, &question, true,
                        source.pdf.as_ref().map_or(&[], |coverage| coverage.page_starts.as_slice()), readers.search_stem);
                    (!citations.is_empty()).then_some((source, citations, true))
                });
            let targeted = targeted.or_else(|| {
                if !crate::archive::supports_path(&safe_path) || before != stamp { return None; }
                let archive = archive_index.as_ref()?;
                let text = indexed_text.as_deref()?;
                let hash = indexed_sha.as_deref()?;
                let mut members: Vec<_> = archive_passages(text, &question, archive, readers.search_stem)
                    .iter().filter_map(|passage| passage.archive_member).collect();
                members.dedup();
                if members.is_empty() { return None; }
                let source = indexer::extract_archive(id, &safe_path, readers, &archive_scratch, Some((&members, hash)));
                let quotes = archive_passages(&source.content, &question, source.archive.as_ref()?, readers.search_stem);
                (!quotes.is_empty()).then_some((source, quotes, true))
            });
            let (extracted, mut citations, targeted) = targeted.unwrap_or_else(|| {
                if crate::archive::supports_path(&safe_path) {
                    let source = indexer::extract_archive(id, &safe_path, readers, &archive_scratch, None);
                    let quotes = source.archive.as_ref().map(|archive| archive_passages(&source.content, &question, archive, readers.search_stem)).unwrap_or_default();
                    return (source, quotes, false);
                }
                let source = indexer::extract_original_text(id, &safe_path, &ext, readers, &question);
                if let Some(publication) = &source.publication {
                    let starts: Vec<_> = publication.sections.iter().enumerate()
                        .map(|(index, section)| (index as u32, section.start)).collect();
                    let mut quotes = build_addressed_passages(&source.content, &question, require_match, &starts, readers.search_stem);
                    for quote in &mut quotes {
                        if let Some(section) = quote.page.take().and_then(|index| publication.sections.get(index as usize)) {
                            quote.locator = section.label.clone();
                            quote.section_address = Some(section.address.clone());
                        }
                    }
                    return (source, quotes, false);
                }
                let citations = build_addressed_passages(&source.content, &question, require_match,
                    source.pdf.as_ref().map_or(&[], |coverage| coverage.page_starts.as_slice()), readers.search_stem);
                (source, citations, false)
            });
            if let Some(anchor) = anchor {
                citations.retain(|citation| citation.text.contains(&anchor));
            }
            let current_sha = extracted.pdf.as_ref().and_then(|pdf| pdf.source_sha256.clone())
                .or_else(|| extracted.archive.as_ref().and_then(|archive| archive.source_sha256.clone()))
                .or_else(|| extracted.publication.as_ref().and_then(|publication| publication.source_sha256.clone()))
                .or_else(|| (before.0 <= 64 * 1024 * 1024 && (!citations.is_empty() || registry_match))
                    .then(|| indexer::sha256_file(&safe_path)).flatten());
            if source_stamp(&safe_path).ok() != Some(before) {
                return Err(conflict("Оригинал изменился во время чтения. Повторите запрос."));
            }
            let different_hash = indexed_sha.as_ref().zip(current_sha.as_ref())
                .is_some_and(|(indexed, current)| indexed != current);
            Ok((extracted, citations, targeted, before.0, before != stamp || different_hash, current_sha))
        }
    })
        .await.map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Не удалось прочитать файл".to_string()))??;
    let registry_sha = project_data.as_ref().and_then(|data| data["source_sha256"].as_str());
    if source_changed || registry_sha.is_none() || registry_sha != source_sha256.as_deref() {
        registry_rows.clear();
    }
    let full_text = extracted.content;
    let text_truncated = extracted.engineering_coverage.is_some_and(|coverage| coverage.text_truncated);
    let pdf = extracted.pdf.as_ref();
    let archive = extracted.archive.as_ref();
    let publication = extracted.publication.as_ref();
    let partial = source_size > 256 * 1024 || full_text.chars().count() >= 80_000
        || !matches!(file.ext.as_str(), "txt" | "md" | "log" | "csv" | "json")
        || citations.iter().map(|p| p.text.chars().filter(|c| !c.is_whitespace()).count()).sum::<usize>()
           < full_text.chars().filter(|c| !c.is_whitespace()).count();
    let coverage_note = if let Some(archive) = archive {
        if targeted {
            "Перечитаны файлы внутри архива, найденные в индексе.".to_owned()
        } else {
            format!("Прочитано файлов внутри архива: {}. Без текста или пропущено: {}.", archive.indexed_texts, archive.skipped)
        }
    } else if let Some(publication) = publication {
        let mut note = format!("Разделов прочитано: {}. Фрагментов найдено: {}.", publication.sections.len(), citations.len());
        if publication.skipped > 0 { note.push_str(&format!(" Разделов пропущено: {}.", publication.skipped)); }
        if publication.text_truncated { note.push_str(" Достигнут предел текста."); }
        note
    } else if let Some(coverage) = pdf {
        let mut note = if citations.is_empty() {
            "В прочитанных страницах совпадений по запросу нет.".to_string()
        } else {
            format!("Отобрано фрагментов: {}. Указаны страницы оригинала.", citations.len())
        };
        if targeted { note.push_str(" Перечитаны страницы, найденные в индексе."); }
        if coverage.deferred_pages > 0 {
            note.push_str(&format!(" Без распознавания осталось страниц: {}.", coverage.deferred_pages));
        }
        if coverage.failed_pages > 0 {
            note.push_str(&format!(" Не удалось извлечь текст со страниц: {}.", coverage.failed_pages));
        }
        if coverage.text_truncated { note.push_str(" Достигнут предел текста."); }
        note
    } else if full_text.trim().is_empty() {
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
                page: c.page,
                archive_member: c.archive_member,
                section_address: c.section_address.clone(),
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
        "source_sha256": source_sha256,
        "partial": partial,
        "coverage_note": coverage_note,
        "engineering_excerpt": extracted.engineering_excerpt,
        "registry_citations": registry_rows,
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
    let archive_scratch = state.db_path.with_extension("archive-tmp");
    std::thread::spawn(move || {
        let _only_writer = worker.lock().unwrap();
        if generation.load(Ordering::SeqCst) != next_gen { return; }
        let roots = db::workspace_roots(&db_conn.lock().unwrap()).unwrap_or_default();
        let roots = if roots.is_empty() { vec![root.clone()] } else { roots };
        indexer::run_full_index(
            root, roots, archive_scratch, db_conn, vectors, neural, embedder, llm, semantic_enabled, progress, generation, next_gen, readers,
        );
    });
}

async fn api_switch_root(
    State(state): State<Arc<AppState>>,
    Json(body): Json<SwitchRootBody>,
) -> StatusCode {
    change_root(state, body, false)
}

async fn api_add_root(
    State(state): State<Arc<AppState>>,
    Json(body): Json<SwitchRootBody>,
) -> StatusCode {
    change_root(state, body, true)
}

fn change_root(state: Arc<AppState>, body: SwitchRootBody, append: bool) -> StatusCode {
    let Ok(new_root) = Path::new(body.path.trim()).canonicalize() else { return StatusCode::BAD_REQUEST; };
    if !new_root.is_dir() {
        return StatusCode::BAD_REQUEST;
    }
    let mut r = state.root.write().unwrap();
    let update = || -> rusqlite::Result<bool> {
        let mut conn = state.db.lock().unwrap();
        let tx = conn.transaction()?;
        let path = new_root.to_string_lossy();
        let enabled = tx.query_row("SELECT EXISTS(SELECT 1 FROM semantic_roots WHERE path=?1)", [path.as_ref()], |row| row.get(0))?;
        if !append { tx.execute("DELETE FROM workspace_roots", [])?; }
        tx.execute("INSERT OR IGNORE INTO workspace_roots(path) VALUES(?1)", [path.as_ref()])?;
        if state.empty_root.is_some() {
            tx.execute("INSERT OR REPLACE INTO workspace_folder(singleton,path) VALUES(1,?1)", [path.as_ref()])?;
        }
        tx.commit()?;
        Ok(enabled)
    };
    let Ok(enabled) = update() else { return StatusCode::INTERNAL_SERVER_ERROR; };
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
