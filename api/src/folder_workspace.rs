//! On-demand local folder workspace. Shares the native origin and access policy.
pub(crate) mod mcp;

use crate::{auth, error, json_response, Context};
use axum::{
    body::{to_bytes, Body},
    extract::{Query, Request},
    http::{header, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    Router,
};
use futures_util::{stream, StreamExt};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

pub(crate) const MAX_EVIDENCE_FILES: u64 = 12;

fn project_data_from_index_text(text: &str) -> Option<serde_json::Value> {
    let data = les_core::project_data::from_text(text);
    (!les_core::project_data::is_empty(&data)).then_some(data)
}

pub(crate) fn read_document_text(
    path: &Path,
    purpose: les_forest::FormatReadPurpose<'_>,
) -> Result<les_forest::FormatText, ()> {
    let program = std::env::current_exe().map_err(|_| ())?;
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let dwg = extension == "dwg";
    let rvt = extension == "rvt";
    let mut input = json!({"schema":"les.document-convert.v1","path":path,"folder_text_only":true});
    match purpose {
        les_forest::FormatReadPurpose::Index | les_forest::FormatReadPurpose::ArchiveMember => {
            if matches!(purpose, les_forest::FormatReadPurpose::Index) {
                input["folder_project_data"] = json!(true);
            }
            if dwg {
                input["folder_dwg_search"] = json!(true);
            }
            if rvt {
                input["folder_rvt_search"] = json!(true);
            }
            if matches!(extension.as_str(), "xlsx" | "xlsm" | "xls" | "csv") {
                input["view"] = json!("folder");
            }
        }
        les_forest::FormatReadPurpose::Original(question) if dwg || rvt => {
            input["folder_question"] = json!(question);
        }
        _ => {}
    }
    let request = json!({
        "schema": "les.worker-host.v1",
        "program": program,
        "directory": program.parent(),
        "args": ["--serve-document-formats"],
        "context": "les.format-dispatch.v1",
        // The RVT reader stops collecting before the worker frames its partial result.
        // Leave time for revision checks and the bounded search projection.
        "timeout_ms": if matches!(purpose, les_forest::FormatReadPurpose::ArchiveMember) { 12_000 }
            else if rvt { 165_000 } else { 120_000 },
        "input": input
    });
    let large_rvt = cfg!(windows)
        && rvt
        && path
            .metadata()
            .is_ok_and(|metadata| metadata.len() >= 256 * 1024 * 1024);
    let reply = if large_rvt {
        les_core::run_native_large_rvt_document(&request).or_else(|code| {
            if code == "MEMORY_ADMISSION_BLOCKED" {
                les_core::run_native_documents(&request)
            } else {
                Err(code)
            }
        })
    } else {
        les_core::run_native_documents(&request)
    };
    let code = match &reply {
        Ok(reply) => reply["result"]["code"]
            .as_str()
            .or_else(|| reply["code"].as_str()),
        Err(code) => Some(*code),
    }
    .map(str::to_owned);
    let reply = if dwg
        && matches!(
            code.as_deref(),
            Some("WORKER_TIMEOUT" | "WORKER_EXITED" | "ENGINEERING_READER_FAILED")
        ) {
        eprintln!("{}", json!({"event":"folder_dwg_reader_retry","code":code}));
        let retry = les_core::run_native_documents_fresh(&request);
        eprintln!(
            "{}",
            json!({"event":"folder_dwg_reader_retry_result",
            "reused":retry.as_ref().ok().and_then(|value| value["reused"].as_bool()),
            "completed":retry.as_ref().is_ok_and(|value| value["result"]["status"] == "completed")})
        );
        retry
    } else {
        reply
    };
    let mut reply = reply.map_err(|_| ())?;
    if extension == "rvt" && reply["result"]["status"] != "completed" {
        eprintln!("{}", json!({"event":"folder_rvt_read_failed","code":code}));
        return Err(());
    }
    serde_json::from_value(reply["result"]["value"].take()).map_err(|_| ())
}

pub(crate) fn readers() -> les_forest::DocumentReaders {
    let kit = std::env::var_os("LES_ENGINEERING_READERS")
        .map(PathBuf::from)
        .filter(|root| root.join("reader-receipt.json").is_file());
    let engineering = |entry| {
        kit.as_ref()
            .filter(|root| root.join(entry).is_file())
            .map(|_| read_document_text as les_forest::FormatReader)
    };
    les_forest::DocumentReaders {
        pdf: std::env::var_os("LES_NATIVE_PDFIUM")
            .filter(|path| Path::new(path).is_file())
            .map(|_| crate::pdf_text::read_folder_text as les_forest::FormatReader),
        dwg: engineering("read-data.mjs"),
        rvt: engineering(crate::engineering_readers::rvt_name()),
        ifc: engineering("node_modules/web-ifc/web-ifc-node.wasm"),
        legacy_word: cfg!(windows).then_some(read_document_text as les_forest::FormatReader),
        office: Some(read_document_text),
        text_project_data: Some(project_data_from_index_text),
        search_stem: Some(les_core::lexical::folder_search_stem),
    }
}

fn catalog_path(context: &Context) -> PathBuf {
    context
        .state_root
        .join("storage/folder-workspace/index.sqlite")
}

pub(crate) async fn workspace(
    context: &Context,
) -> std::io::Result<&(les_forest::Workspace, Router)> {
    context
        .folder_workspace
        .get_or_try_init(|| async {
            let storage = context.state_root.join("storage/folder-workspace");
            let empty = storage.join("empty");
            std::fs::create_dir_all(&empty)?;
            let workspace = les_forest::workspace_with_readers(
                empty,
                catalog_path(context),
                Some(format!("http://127.0.0.1:{}", context.listen_port)),
                Some(context.database.clone()),
                false,
                true,
                readers(),
            )
            .map_err(std::io::Error::other)?;
            let router = workspace.router();
            Ok((workspace, router))
        })
        .await
}

pub(crate) async fn resume(context: Arc<Context>) {
    if catalog_path(&context).is_file() {
        let _ = workspace(&context).await;
    }
}

pub(crate) async fn source_evidence(
    context: Arc<Context>,
    question: &str,
    limit: u64,
    roots: Option<&Value>,
) -> Result<Value, &'static str> {
    let (workspace, router) = workspace(&context)
        .await
        .map_err(|_| "FOLDER_UNAVAILABLE")?;
    let revision = workspace.generation();
    let limit = limit.clamp(1, MAX_EVIDENCE_FILES);
    let query = utf8_percent_encode(question, NON_ALPHANUMERIC);
    let roots = roots.map(Value::to_string);
    let mut path = format!("/api/search?q={query}&limit={limit}");
    if let Some(roots) = &roots {
        path.push_str(&format!(
            "&roots={}",
            utf8_percent_encode(roots, NON_ALPHANUMERIC)
        ));
    }
    let request = Request::builder()
        .uri(path)
        .body(Body::empty())
        .map_err(|_| "FOLDER_QUERY_INVALID")?;
    let mut search = decode(router.clone(), request).await?;
    let mut anchors = Default::default();
    let hits = search["hits"].as_array().ok_or("FOLDER_RESPONSE_INVALID")?;
    let exact = hits
        .iter()
        .take(3)
        .any(|hit| matches!(hit["match_kind"].as_str(), Some("exact" | "hybrid")));
    if !exact
        && (hits.is_empty() || hits.iter().any(|hit| hit["match_kind"] == "partial"))
        && question.split_whitespace().count() > 1
    {
        let query = les_forest::SearchQuery {
            q: question.to_owned(),
            limit: Some(limit as usize),
            roots,
            ..Default::default()
        };
        if let Ok(Ok((result, excerpts))) = tokio::time::timeout(
            Duration::from_secs(8),
            crate::folder_semantic::search(context.clone(), workspace, query, true),
        )
        .await
        {
            search = result;
            anchors = excerpts;
        }
    }
    let hits = search["hits"].as_array().ok_or("FOLDER_RESPONSE_INVALID")?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let port = context.listen_port;
    let candidates: Vec<_> = hits
        .iter()
        .filter_map(|hit| {
            let id = hit["id"].as_i64()?;
            Some((hit["rel_path"].clone(), id, anchors.get(&id).cloned()))
        })
        .collect();
    let router = router.clone();
    let question: Arc<str> = question.into();
    let mut readouts = stream::iter(candidates.into_iter().enumerate())
        .map(move |(rank, (name, id, anchor))| {
            let router = router.clone();
            let question = question.clone();
            async move {
                let result = read_folder_citations(
                    router, name, id, question, anchor, port, revision, deadline,
                )
                .await;
                (rank, id, result)
            }
        })
        .buffer_unordered(3)
        .collect::<Vec<_>>()
        .await;
    readouts.sort_unstable_by_key(|(rank, _, _)| *rank);
    let mut primary = Vec::new();
    let mut additional = Vec::new();
    let mut failures = Vec::new();
    for (_, doc, result) in readouts {
        match result {
            Ok(passages) => {
                let mut passages = passages.into_iter();
                primary.extend(passages.next());
                additional.extend(passages);
            }
            Err(code) => failures.push(json!({"doc_id":format!("folder:{doc}"),"code":code})),
        }
    }
    if !workspace.is_current_generation(revision) {
        return Err("FOLDER_SEARCH_SCOPE_CHANGED");
    }
    let read_coverage = json!({"window":limit,"candidates":hits.len(),
        "verified_documents":primary.len(),"unverified_documents":failures.len()});
    primary.extend(additional);
    let sources: Vec<_> = primary.iter().map(|passage| &passage["source"]).collect();
    Ok(
        json!({"schema":"les_tool_result_v1","tool":"search_sources","status":"ok","sources":sources,
        "result":{"documents":hits,"total":search["total"],"passages":primary,"read_coverage":read_coverage,
            "read_failures":failures,"index_revision":revision.to_string(),"coverage":"bounded","semantic":search["semantic"]}}),
    )
}

async fn read_folder_citations(
    router: Router,
    name: Value,
    id: i64,
    question: Arc<str>,
    anchor: Option<String>,
    port: u16,
    revision: u64,
    deadline: tokio::time::Instant,
) -> Result<Vec<Value>, &'static str> {
    if tokio::time::Instant::now() >= deadline {
        return Err("FOLDER_READ_BUDGET_EXHAUSTED");
    }
    let request = Request::builder()
        .method("POST")
        .uri(format!("/api/file/{id}/ask"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"question":&*question,"excerpt_anchor":anchor}).to_string(),
        ))
        .map_err(|_| "FOLDER_QUERY_INVALID")?;
    let reply = tokio::time::timeout_at(deadline, decode(router, request))
        .await
        .map_err(|_| "FOLDER_READ_BUDGET_EXHAUSTED")??;
    if reply["source_changed"] == true {
        return Err("FOLDER_SOURCE_CHANGED");
    }
    let Some(sha) = reply["source_sha256"].as_str() else {
        return Err("FOLDER_QUOTE_UNAVAILABLE");
    };
    let mut passages = Vec::new();
    for (excerpt, is_row) in reply["registry_citations"]
        .as_array()
        .into_iter()
        .flatten()
        .take(2)
        .map(|value| (value, true))
        .chain(
            reply["citations"]
                .as_array()
                .into_iter()
                .flatten()
                .take(2)
                .map(|value| (value, false)),
        )
    {
        let Some(text) = excerpt["text"].as_str() else {
            continue;
        };
        let mut url = format!("http://127.0.0.1:{port}/folders/api/file/{id}/raw?sha256={sha}");
        if let Some(page) = excerpt["page"].as_u64() {
            url.push_str(&format!("#page={page}"));
        } else if let Some(member) = excerpt["archive_member"].as_u64() {
            url.push_str(&format!("&member={member}"));
        } else {
            url.push_str("&attachment=true");
        }
        let source = json!({"doc_id":format!("folder:{id}"),"dataset_id":"folder-workspace",
            "doc_name":name,"source_sha256":sha,"index_revision":revision.to_string(),
            "url":url,"page":excerpt["page"],"label":excerpt["locator"],
            "section_address":excerpt["section_address"],"section_heading":excerpt["locator"],
            "registry_row":is_row,"row":excerpt["row"],"sheet_name":excerpt["sheet"],
            "archive_member":excerpt["archive_member"],"ordinal":excerpt["index"],
            "evidence_kind":"folder_original","evidence_admissible":true,"coverage":"bounded"});
        passages.push(json!({"text":text,"source":source}));
    }
    if passages.is_empty() {
        return Err("FOLDER_QUOTE_UNAVAILABLE");
    }
    Ok(passages)
}

async fn decode(router: Router, request: Request) -> Result<serde_json::Value, &'static str> {
    let response = router
        .oneshot(request)
        .await
        .map_err(|_| "FOLDER_UNAVAILABLE")?;
    if !response.status().is_success() {
        return Err(if response.status() == StatusCode::CONFLICT {
            "FOLDER_SEARCH_SCOPE_CHANGED"
        } else {
            "FOLDER_READ_FAILED"
        });
    }
    let body = to_bytes(response.into_body(), 2 * 1024 * 1024)
        .await
        .map_err(|_| "FOLDER_RESPONSE_INVALID")?;
    serde_json::from_slice(&body).map_err(|_| "FOLDER_RESPONSE_INVALID")
}

pub fn routes(context: Arc<Context>) -> Router {
    Router::new().fallback(move |request: Request| {
        let context = context.clone();
        async move {
            let (cors, caller) =
                match auth::authorize_caller(&context, request.headers(), true).await {
                    Ok(authorized) => authorized,
                    Err(response) => return response,
                };
            if request.method() != Method::GET && !auth::origin_allowed(request.headers(), &cors) {
                return error(StatusCode::FORBIDDEN, "Недоступно с этого адреса.");
            }
            let app = workspace(&context).await;
            let Ok((workspace, app)) = app else {
                return error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Не удалось открыть каталог папок.",
                );
            };
            let selected_id = request
                .uri()
                .path()
                .strip_prefix("/api/chat-source/")
                .and_then(|id| id.parse().ok())
                .filter(|id| *id > 0);
            let mut response: Response = if request.uri().path() == "/api/search/semantic" {
                semantic_search(
                    context.clone(),
                    workspace,
                    request.method().clone(),
                    request.uri().clone(),
                )
                .await
            } else if request.uri().path() == "/api/project-registry"
                && request.method() == Method::GET
            {
                registry_overview(workspace.clone(), context.listen_port).await
            } else if request.uri().path() == "/api/project-registry.csv"
                && request.method() == Method::GET
            {
                download_registry(workspace.clone(), context.listen_port, request.uri()).await
            } else if let (&Method::POST, Some(id)) = (request.method(), selected_id) {
                match workspace.select_original(id).await {
                    Ok(source) => {
                        match crate::attachments::save_folder_source(&context, source, &caller)
                            .await
                        {
                            Ok(value) => json_response(StatusCode::OK, value, "rust.folder-source"),
                            Err(code) => crate::attachments::failure(&code),
                        }
                    }
                    Err(StatusCode::CONFLICT) => error(
                        StatusCode::CONFLICT,
                        "Оригинал или папка изменились. Обновите поиск и выберите файл снова.",
                    ),
                    Err(StatusCode::UNPROCESSABLE_ENTITY) => error(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "Читалка для выбранного файла недоступна.",
                    ),
                    Err(status) => error(status, "Выбранный оригинал недоступен. Повторите поиск."),
                }
            } else {
                app.clone().oneshot(request).await.unwrap()
            };
            response.headers_mut().extend(cors);
            response
        }
    })
}

async fn registry_overview(workspace: les_forest::Workspace, port: u16) -> Response {
    use les_forest::registry::{kind_title, RegistryRow};
    let result = tokio::task::spawn_blocking(move || {
        let registry = workspace.indexed_project_registry()?;
        let files = workspace.registry_file_previews(registry.revision)?;
        let mut sections = std::collections::BTreeMap::<&str, (usize, Vec<&RegistryRow>)>::new();
        for row in &registry.rows {
            let (count, sample) = sections.entry(&row.kind).or_default();
            *count += 1;
            if sample.len() < 3 {
                sample.push(row);
            }
        }
        let groups: Vec<_> = sections
            .into_iter()
            .map(|(kind, (count, preview))| {
                let rows: Vec<_> = preview
                    .into_iter()
                    .map(|row| {
                        let sources: Vec<_> = row.origins.iter().take(2).map(|origin| json!({
                    "name":origin.file.name,"label":origin.label,"href":origin.path(),
                    "annotations":origin.file.annotations
                })).collect();
                        json!({"values":row.values,"sources":sources})
                    })
                    .collect();
                json!({"title":kind_title(kind),"count":count,"preview":rows})
            })
            .collect();
        let csv =
            (!registry.rows.is_empty()).then(|| registry.download_url("all", &registry.csv(port)));
        Ok::<_, &'static str>(json!({"index_revision":registry.revision.to_string(),
            "row_count":registry.rows.len(),"groups":groups,"files":files,"download":csv,
            "total_files":registry.total_files,"contributing_files":registry.contributing_files,
            "partial_files":registry.partial_files,"invalid_files":registry.invalid_files,
            "invalid_examples":registry.samples,"limited":registry.limited}))
    })
    .await;
    match result {
        Ok(Ok(value)) => {
            let mut response = json_response(StatusCode::OK, value, "rust.folder-registry");
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
            response
        }
        Ok(Err("FOLDER_SOURCE_CHANGED")) => error(
            StatusCode::CONFLICT,
            "Сводный реестр обновится после обхода папок.",
        ),
        _ => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Не удалось открыть реестр.",
        ),
    }
}

async fn download_registry(workspace: les_forest::Workspace, port: u16, uri: &Uri) -> Response {
    use les_forest::registry::{known_kind, Registry};
    let Ok(Query(query)) = Query::<std::collections::HashMap<String, String>>::try_from_uri(uri)
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(kind) = query.get("kind").filter(|kind| known_kind(kind)).cloned() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(revision) = query
        .get("revision")
        .and_then(|value| value.parse::<u64>().ok())
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(sha256) = query
        .get("sha256")
        .filter(|value| value.len() == 64 && value.bytes().all(|v| v.is_ascii_hexdigit()))
        .cloned()
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let result = tokio::task::spawn_blocking(move || {
        let changed = || {
            error(
                StatusCode::CONFLICT,
                "Папка или оригиналы изменились. Соберите реестр снова.",
            )
        };
        if !workspace.is_current_generation(revision) {
            return changed();
        }
        let Ok(registry) = workspace.project_registry(&kind) else {
            return changed();
        };
        let csv = registry.csv(port);
        if registry.revision != revision || Registry::receipt(&csv) != sha256 {
            return changed();
        }
        (
            [
                (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
                (
                    header::CONTENT_DISPOSITION,
                    "attachment; filename=forest-registry.csv",
                ),
                (header::CACHE_CONTROL, "no-store"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            csv,
        )
            .into_response()
    })
    .await;
    result.unwrap_or_else(|_| StatusCode::SERVICE_UNAVAILABLE.into_response())
}

async fn semantic_search(
    context: Arc<Context>,
    workspace: &les_forest::Workspace,
    method: Method,
    uri: Uri,
) -> Response {
    if method != Method::POST {
        return error(StatusCode::METHOD_NOT_ALLOWED, "Используйте POST.");
    }
    let Ok(Query(query)) = Query::<les_forest::SearchQuery>::try_from_uri(&uri) else {
        return error(StatusCode::BAD_REQUEST, "Проверьте параметры поиска.");
    };
    let search = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        crate::folder_semantic::search(context, workspace, query, false),
    )
    .await;
    match search {
        Ok(Ok((value, _))) => json_response(StatusCode::OK, value, "rust.folder-semantic-search"),
        Err(_) => error(
            StatusCode::GATEWAY_TIMEOUT,
            "Смысловое уточнение заняло слишком много времени.",
        ),
        Ok(Err(code)) => match code.as_str() {
            "FOLDER_SEMANTIC_QUERY_INVALID" => error(
                StatusCode::BAD_REQUEST,
                "Введите запрос длиной до 500 символов.",
            ),
            "EMBEDDING_MODEL_NOT_ASSIGNED" => error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Назначьте локальную модель в настройках поиска.",
            ),
            "FOLDER_LOCAL_EMBEDDING_REQUIRED" => error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Для смыслового уточнения папки нужна локальная модель поиска.",
            ),
            "FOLDER_SEMANTIC_NO_TEXT" => error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "В найденных файлах пока нет текста для смыслового уточнения.",
            ),
            "FOLDER_SEARCH_SCOPE_CHANGED" | "FOLDER_MODEL_CHANGED" => error(
                StatusCode::CONFLICT,
                "Папка или модель изменились. Повторите поиск.",
            ),
            "EMBEDDING_BUSY" => error(
                StatusCode::TOO_MANY_REQUESTS,
                "Локальная модель занята. Повторите запрос после завершения.",
            ),
            _ => error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Локальная модель поиска не ответила или не готова. Проверьте её в настройках.",
            ),
        },
    }
}
