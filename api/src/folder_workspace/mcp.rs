//! Explicit read-only tools for the external MCP bridge.
use crate::{chat::Result, Context};
use les_forest::Workspace;
use serde_json::{json, Value};
use std::sync::Arc;

pub(crate) const TOOLS: &[&str] = &[
    "list_forest_folders",
    "read_forest_registry",
    "read_forest_file_metadata",
];

pub(crate) fn published_workspace(context: &Context) -> Result<&Workspace> {
    context
        .folder_workspace
        .get()
        .map(|(workspace, _)| workspace)
        .ok_or_else(|| "FOLDER_INDEX_NOT_READY".into())
}

pub(crate) fn folder_ids(args: &Value) -> Result<Option<Vec<String>>> {
    let Some(value) = args.get("folder_ids") else {
        return Ok(None);
    };
    let ids = value
        .as_array()
        .filter(|ids| (1..=32).contains(&ids.len()))
        .ok_or("TOOL_SCHEMA_INVALID")?;
    let mut selected = Vec::with_capacity(ids.len());
    for id in ids {
        let id = id
            .as_str()
            .filter(|id| {
                id.len() == 64 && id.bytes().all(|v| matches!(v, b'0'..=b'9' | b'a'..=b'f'))
            })
            .ok_or("TOOL_SCHEMA_INVALID")?
            .to_owned();
        if selected.contains(&id) {
            return Err("TOOL_SCHEMA_INVALID".into());
        }
        selected.push(id);
    }
    Ok(Some(selected))
}

pub(crate) async fn call(
    context: Arc<Context>,
    tool: &str,
    args: Value,
    folder_access: bool,
) -> Result<Value> {
    if !folder_access {
        return Err("FOLDER_ADMIN_REQUIRED".into());
    }
    let allowed: &[&str] = match tool {
        "list_forest_folders" => &[],
        "read_forest_registry" => &["folder_ids", "cursor", "limit"],
        "read_forest_file_metadata" => &["folder_ids", "doc_id", "index_revision"],
        _ => return Err("TOOL_NOT_ALLOWED".into()),
    };
    if !args
        .as_object()
        .is_some_and(|object| object.keys().all(|key| allowed.contains(&key.as_str())))
    {
        return Err("TOOL_SCHEMA_INVALID".into());
    }
    let ids = folder_ids(&args)?;
    let port = context.listen_port;
    let operation = tool.to_owned();
    tokio::task::spawn_blocking(move || {
        // Reading over MCP never initializes a catalog or schedules a scan.
        if operation == "list_forest_folders"
            && context.folder_workspace.get().is_none()
            && !super::catalog_path(&context).is_file()
        {
            return Ok(envelope(
                &operation,
                json!({"folders":[],"index_revision":null}),
            ));
        }
        let workspace = published_workspace(&context)?;
        execute(workspace, &operation, args, ids.as_deref(), port)
    })
    .await
    .map_err(|_| "FOLDER_UNAVAILABLE")?
}

fn execute(
    workspace: &Workspace,
    tool: &str,
    args: Value,
    ids: Option<&[String]>,
    port: u16,
) -> Result<Value> {
    let selection = workspace.forest_selection(ids)?;
    let result = match tool {
        "list_forest_folders" => json!({
            "folders":selection.folders(), "index_revision":selection.revision().to_string(),
        }),
        "read_forest_registry" => {
            let cursor = args
                .get("cursor")
                .map(|cursor| {
                    cursor
                        .as_str()
                        .filter(|text| !text.is_empty() && text.len() <= 128)
                        .ok_or("TOOL_SCHEMA_INVALID")
                })
                .transpose()?;
            let limit = args.get("limit").map_or(Ok(4), |limit| {
                limit
                    .as_u64()
                    .filter(|limit| (1..=12).contains(limit))
                    .map(|limit| limit as usize)
                    .ok_or("TOOL_SCHEMA_INVALID")
            })?;
            workspace.forest_registry_page(&selection, cursor, limit, port)?
        }
        "read_forest_file_metadata" => {
            let id = args["doc_id"]
                .as_str()
                .and_then(|id| id.strip_prefix("folder:"))
                .filter(|id| !id.starts_with('0') && id.bytes().all(|v| v.is_ascii_digit()))
                .and_then(|id| id.parse::<i64>().ok())
                .ok_or("TOOL_SCHEMA_INVALID")?;
            let revision = args["index_revision"]
                .as_str()
                .filter(|text| text.len() <= 20 && text.bytes().all(|v| v.is_ascii_digit()))
                .and_then(|revision| revision.parse::<u64>().ok())
                .ok_or("TOOL_SCHEMA_INVALID")?;
            workspace.forest_file_metadata(&selection, id, revision, port)?
        }
        _ => return Err("TOOL_NOT_ALLOWED".into()),
    };
    Ok(envelope(tool, result))
}

fn envelope(tool: &str, result: Value) -> Value {
    let records = result["documents"].as_array().into_iter().flatten();
    let sources: Vec<_> = result
        .get("source")
        .into_iter()
        .chain(records.filter_map(|row| row.get("source")))
        .filter(|source| source.is_object())
        .collect();
    json!({"schema":"les_tool_result_v1","tool":tool,"status":"ok","result":result,"sources":sources})
}
