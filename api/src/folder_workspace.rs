//! On-demand local folder workspace. Shares the native origin and access policy.
use crate::{auth, error, json_response, Context};
use axum::{
    extract::Request,
    http::{Method, StatusCode},
    response::Response,
    Router,
};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::OnceCell;
use tower::ServiceExt;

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
    let mut input = json!({"schema":"les.document-convert.v1","path":path,"folder_text_only":true});
    match purpose {
        les_forest::FormatReadPurpose::Index => {
            input["folder_project_data"] = json!(true);
            if dwg {
                input["folder_dwg_search"] = json!(true);
            }
            if extension == "rvt" {
                input["folder_rvt_search"] = json!(true);
            }
            if matches!(extension.as_str(), "xlsx" | "xlsm" | "xls" | "csv") {
                input["view"] = json!("folder");
            }
        }
        les_forest::FormatReadPurpose::Original(question) if dwg || extension == "rvt" => {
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
        "timeout_ms": if input["folder_rvt_search"] == true { 165_000 } else { 120_000 },
        "input": input
    });
    let large_rvt = cfg!(windows) && input["folder_rvt_search"] == true
        && path.metadata().is_ok_and(|metadata| metadata.len() >= 256 * 1024 * 1024);
    let reply = if large_rvt {
        les_core::run_native_large_rvt_document(&request)
            .or_else(|code| if code == "MEMORY_ADMISSION_BLOCKED" {
                les_core::run_native_documents(&request)
            } else {
                Err(code)
            })
    } else {
        les_core::run_native_documents(&request)
    };
    let code = match &reply {
        Ok(reply) => reply["result"]["code"]
            .as_str()
            .or_else(|| reply["code"].as_str()),
        Err(code) => Some(*code),
    }.map(str::to_owned);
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

pub fn routes(context: Arc<Context>) -> Router {
    let workspace = Arc::new(OnceCell::<(les_forest::Workspace, Router)>::new());
    Router::new().fallback(move |request: Request| {
        let context = context.clone();
        let workspace = workspace.clone();
        async move {
            let (cors, caller) = match auth::authorize_caller(&context, request.headers(), true).await {
                Ok(authorized) => authorized,
                Err(response) => return response,
            };
            if request.method() != Method::GET && !auth::origin_allowed(request.headers(), &cors) {
                return error(StatusCode::FORBIDDEN, "Недоступно с этого адреса.");
            }
            let app = workspace
                .get_or_try_init(|| async {
                    let storage = context.state_root.join("storage/folder-workspace");
                    let empty = storage.join("empty");
                    std::fs::create_dir_all(&empty)?;
                    let kit = std::env::var_os("LES_ENGINEERING_READERS")
                        .map(PathBuf::from)
                        .filter(|root| root.join("reader-receipt.json").is_file());
                    let engineering = |entry| {
                        kit.as_ref()
                            .filter(|root| root.join(entry).is_file())
                            .map(|_| read_document_text as les_forest::FormatReader)
                    };
                    let readers = les_forest::DocumentReaders {
                        pdf: std::env::var_os("LES_NATIVE_PDFIUM")
                            .filter(|path| Path::new(path).is_file())
                            .map(|_| crate::pdf_text::read_folder_text as les_forest::FormatReader),
                        dwg: engineering("read-data.mjs"),
                        rvt: engineering(crate::engineering_readers::rvt_name()),
                        ifc: engineering("node_modules/web-ifc/web-ifc-node.wasm"),
                        legacy_word: cfg!(windows)
                            .then_some(read_document_text as les_forest::FormatReader),
                        office: Some(read_document_text),
                        text_project_data: Some(project_data_from_index_text),
                    };
                    let workspace = les_forest::workspace_with_readers(
                        empty,
                        storage.join("index.sqlite"),
                        Some(format!("http://127.0.0.1:{}", context.listen_port)),
                        Some(context.database.clone()),
                        false,
                        true,
                        readers,
                    )?;
                    let router = workspace.router();
                    Ok::<_, Box<dyn std::error::Error + Send + Sync>>((workspace, router))
                })
                .await;
            let Ok((workspace, app)) = app else {
                return error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Не удалось открыть каталог папок.",
                );
            };
            let selected_id = request.uri().path().strip_prefix("/api/chat-source/")
                .and_then(|id| id.parse().ok()).filter(|id| *id > 0);
            let mut response: Response = if let (&Method::POST, Some(id)) = (request.method(), selected_id) {
                match workspace.select_original(id).await {
                    Ok(source) => match crate::attachments::save_folder_source(&context, source, &caller).await {
                        Ok(value) => json_response(StatusCode::OK, value, "rust.folder-source"),
                        Err(code) => crate::attachments::failure(&code),
                    },
                    Err(StatusCode::CONFLICT) => error(StatusCode::CONFLICT, "Оригинал или папка изменились. Обновите поиск и выберите файл снова."),
                    Err(StatusCode::UNPROCESSABLE_ENTITY) => error(StatusCode::UNPROCESSABLE_ENTITY, "Читалка для выбранного файла недоступна."),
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
