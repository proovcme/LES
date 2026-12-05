//! On-demand local folder workspace. Shares the native origin and access policy.
use crate::{auth, error, Context};
use axum::{
    extract::Request,
    http::{Method, StatusCode},
    response::Response,
    Router,
};
use std::sync::Arc;
use tokio::sync::OnceCell;
use tower::ServiceExt;

pub fn routes(context: Arc<Context>) -> Router {
    let workspace = Arc::new(OnceCell::<Router>::new());
    Router::new().fallback(move |request: Request| {
        let context = context.clone();
        let workspace = workspace.clone();
        async move {
            let cors = match auth::authorize(&context, request.headers(), true).await {
                Ok(cors) => cors,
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
                    les_forest::router(
                        empty,
                        storage.join("index.sqlite"),
                        Some(format!("http://127.0.0.1:{}", context.listen_port)),
                        Some(context.database.clone()),
                        false,
                        true,
                    )
                })
                .await;
            let Ok(app) = app else {
                return error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Не удалось открыть каталог папок.",
                );
            };
            let mut response: Response = app.clone().oneshot(request).await.unwrap();
            response.headers_mut().extend(cors);
            response
        }
    })
}
