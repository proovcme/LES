//! Request-owned native chat. No request or model/tool callback is delegated to Python.
mod budget;
pub mod commands;
mod discovery;
mod document_review;
mod egress;
mod error;
mod evidence;
pub mod http;
mod inspection;
mod journal;
mod model;
pub(crate) mod prepare;
mod protocol;
mod runner;
pub mod sources_api;
mod table_document;
mod table_facts;
mod tools;
mod view;
use crate::Context;
pub(crate) use error::Result;
pub use journal::Service;
use serde_json::Value;
#[derive(Clone)]
pub struct Sink {
    sender: tokio::sync::mpsc::Sender<Value>,
    checkpoint: std::sync::Arc<std::sync::Mutex<(String, usize)>>,
}
impl Sink {
    pub async fn emit(&self, event: &str, data: Value) -> Result<()> {
        self.sender
            .send(serde_json::json!({"event":event,"data":data}))
            .await
            .map_err(|_| "CHAT_CANCELLED".into())
    }
    fn model_call(&self, number: usize) {
        if let Ok(mut current) = self.checkpoint.lock() {
            current.1 = number;
        }
    }
    pub async fn progress(&self, stage: &str, label: &str) -> Result<()> {
        if let Ok(mut current) = self.checkpoint.lock() {
            current.0 = stage.to_owned();
        }
        self.emit("progress", serde_json::json!({"stage":stage,"label":label}))
            .await
    }
}
pub(crate) fn unwrap(value: Value) -> Result<Value> {
    if value["status"] == "completed" {
        Ok(value["value"].clone())
    } else {
        Err(value["code"]
            .as_str()
            .unwrap_or("CHAT_STORAGE_UNAVAILABLE")
            .into())
    }
}
