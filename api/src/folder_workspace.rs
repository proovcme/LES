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

fn read_project_data(path: &Path) -> Result<serde_json::Value, String> {
    let program = std::env::current_exe().map_err(|_| "DOCUMENT_WORKER_UNAVAILABLE")?;
    let request = json!({
        "schema":"les.worker-host.v1","program":program,"directory":program.parent(),
        "args":["--serve-document-formats"],"context":"les.format-dispatch.v1","timeout_ms":120_000,
        "input":{"schema":"les.document-convert.v1","path":path,"view":"tables","project_data":true}
    });
    let mut reply = les_core::run_native_documents(&request).map_err(str::to_owned)?;
    if reply["result"]["status"] != "completed" {
        return Err(reply["result"]["code"].as_str().or_else(|| reply["code"].as_str())
            .unwrap_or("DOCUMENT_READ_FAILED").to_owned());
    }
    Ok(reply["result"]["value"].take())
}

pub(crate) fn read_document_text(
    path: &Path,
    purpose: les_forest::FormatReadPurpose<'_>,
) -> Result<les_forest::FormatText, ()> {
    let program = std::env::current_exe().map_err(|_| ())?;
    let dwg = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("dwg"));
    let rvt = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("rvt"));
    let mut input = json!({"schema":"les.document-convert.v1","path":path,"folder_text_only":true});
    match purpose {
        les_forest::FormatReadPurpose::Index if dwg => input["folder_dwg_search"] = json!(true),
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
        "timeout_ms": 120_000,
        "input": input
    });
    let reply = les_core::run_native_documents(&request);
    let code = match &reply {
        Ok(reply) => reply["result"]["code"]
            .as_str()
            .or_else(|| reply["code"].as_str()),
        Err(code) => Some(*code),
    };
    let reply = if dwg
        && matches!(
            code,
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
                            .map(|_| crate::pdf_text::read_folder_text as les_forest::TextReader),
                        dwg: engineering("read-data.mjs"),
                        rvt: engineering(crate::engineering_readers::rvt_name()),
                        ifc: engineering("node_modules/web-ifc/web-ifc-node.wasm"),
                        legacy_word: cfg!(windows)
                            .then_some(read_document_text as les_forest::FormatReader),
                        project_data: Some(read_project_data),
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
