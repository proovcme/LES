//! Read-only access to the indexed Forest catalog for the native MCP gateway.
use crate::{api, db, Workspace};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::atomic::Ordering;

const PAGE_BYTES: usize = 320 * 1024;
const MAX_PAGE_FILES: usize = 12;

pub struct ForestSelection {
    revision: u64,
    folders: Vec<Value>,
    roots: Vec<String>,
    key: String,
}

impl ForestSelection {
    pub fn folders(&self) -> &[Value] {
        &self.folders
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn roots(&self) -> Value {
        json!(self.roots)
    }

    fn filter(&self) -> String {
        // SearchQuery stores JSON-encoded roots for both HTTP and in-process callers.
        json!({"roots":self.roots().to_string()}).to_string()
    }
}

fn root_id(path: &str) -> String {
    format!("{:x}", Sha256::digest(path.as_bytes()))
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|v| v.is_ascii_hexdigit())
}

impl Workspace {
    pub fn forest_selection(
        &self,
        selected: Option<&[String]>,
    ) -> Result<ForestSelection, &'static str> {
        // Use the registered roots only. The UI's suggested home folders do
        // not grant access and are never exposed over MCP.
        let _root = self.0.root.read().unwrap();
        let db = self.0.db.lock().unwrap();
        let revision = self.generation();
        let mut roots = Vec::new();
        let mut folders = Vec::new();
        for path in db::workspace_roots(&db).map_err(|_| "FOLDER_UNAVAILABLE")? {
            let path = path.to_string_lossy().into_owned();
            let id = root_id(&path);
            if selected.is_some_and(|ids| !ids.contains(&id)) {
                continue;
            }
            let name = Path::new(&path)
                .file_name()
                .and_then(|part| part.to_str())
                .unwrap_or("Корень");
            folders.push(json!({"folder_id":id,"name":name}));
            roots.push(path);
        }
        if selected.is_some_and(|ids| {
            ids.is_empty()
                || ids.iter().any(|id| {
                    !folders
                        .iter()
                        .any(|folder| folder["folder_id"] == id.as_str())
                })
        }) {
            return Err("TOOL_SCOPE_VIOLATION");
        }
        let key = root_id(
            &json!(folders
                .iter()
                .map(|folder| &folder["folder_id"])
                .collect::<Vec<_>>())
            .to_string(),
        );
        Ok(ForestSelection {
            revision,
            folders,
            roots,
            key,
        })
    }

    pub fn forest_registry_page(
        &self,
        selection: &ForestSelection,
        cursor: Option<&str>,
        limit: usize,
        port: u16,
    ) -> Result<Value, &'static str> {
        if !(1..=MAX_PAGE_FILES).contains(&limit) {
            return Err("TOOL_SCHEMA_INVALID");
        }
        let after = match cursor {
            None => 0,
            Some(cursor) => {
                let mut fields = cursor.split(':');
                let revision = fields.next().and_then(|field| field.parse::<u64>().ok());
                let after = fields
                    .next()
                    .and_then(|field| field.parse::<i64>().ok())
                    .filter(|id| *id > 0);
                let scope = fields.next().filter(|key| valid_digest(key));
                let (Some(revision), Some(after), Some(scope)) = (revision, after, scope) else {
                    return Err("TOOL_SCHEMA_INVALID");
                };
                if fields.next().is_some() {
                    return Err("TOOL_SCHEMA_INVALID");
                }
                if revision != selection.revision {
                    return Err("FOLDER_SOURCE_CHANGED");
                }
                if scope != selection.key {
                    return Err("TOOL_SCOPE_VIOLATION");
                }
                after
            }
        };
        self.require_ready_forest(selection.revision)?;
        let page = {
            let (_root, conn) =
                api::current_catalog(&self.0).map_err(|_| "FOLDER_SOURCE_CHANGED")?;
            self.require_ready_forest(selection.revision)?;
            let sql = format!(
                "SELECT f.id,f.rel_path,f.ext,f.text_status,f.project_data,
                 (coalesce(json_extract(f.engineering_coverage,'$.reader_reported_gaps')=1,0)
                  OR coalesce(json_extract(f.engineering_coverage,'$.text_truncated')=1,0)
                  OR coalesce(json_extract(f.pdf_read,'$.failed_pages')>0,0)
                  OR coalesce(json_extract(f.pdf_read,'$.deferred_pages')>0,0)
                  OR coalesce(json_extract(f.pdf_read,'$.text_truncated')=1,0))
                 FROM files f WHERE f.id>?2 AND {} ORDER BY f.id LIMIT ?3",
                db::FOLDER_ROOT_SCOPE
            );
            let mut statement = conn.prepare(&sql).map_err(|_| "FOLDER_UNAVAILABLE")?;
            let rows = statement
                .query_map(
                    params![selection.filter(), after, (limit + 1) as i64],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, bool>(5)?,
                        ))
                    },
                )
                .map_err(|_| "FOLDER_UNAVAILABLE")?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|_| "FOLDER_UNAVAILABLE")?
        };
        let count = page.len();
        let revision = selection.revision.to_string();
        let mut documents = Vec::new();
        let mut last_id = after;
        let mut bytes = 0;
        for (id, name, ext, read_status, raw_projection, partial) in page.into_iter().take(limit) {
            let projection = raw_projection
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
            let sha = projection
                .as_ref()
                .and_then(|data| data["source_sha256"].as_str())
                .filter(|value| valid_digest(value));
            let original = self.indexed_original(id, selection.revision);
            let available = original.is_ok();
            let source = original.as_ref().ok().and_then(|(_, _, stamp)| {
                sha.map(|sha| original_reference(id, &name, &ext, stamp.0, sha, &revision, port))
            });
            let projection_status = match (available, &projection, &raw_projection) {
                (false, _, _) => original.err().unwrap_or("SOURCE_UNAVAILABLE"),
                (true, Some(_), _) => "indexed_projection",
                (true, None, Some(_)) => "projection_invalid",
                (true, None, None) => "no_project_data",
            };
            let mut document = json!({"doc_id":format!("folder:{id}"),"name":name,
                "read_status":read_status,"status":projection_status,
                "partial":partial || projection.as_ref().is_some_and(|data| data["projection_truncated"]==true),
                "source":source,"project_data":if available {projection} else {None}});
            let mut size = document.to_string().len();
            if size > PAGE_BYTES {
                document["project_data"] = Value::Null;
                document["status"] = json!("projection_too_large");
                document["partial"] = json!(true);
                size = document.to_string().len();
            }
            if bytes + size > PAGE_BYTES && !documents.is_empty() {
                break;
            }
            bytes += size;
            last_id = id;
            documents.push(document);
        }
        self.require_ready_forest(selection.revision)?;
        let next = (documents.len() < count)
            .then(|| format!("{}:{last_id}:{}", selection.revision, selection.key));
        Ok(
            json!({"index_revision":revision,"folders":selection.folders(),"documents":documents,
            "next_cursor":next,"coverage":"saved_catalog"}),
        )
    }

    pub fn forest_file_metadata(
        &self,
        selection: &ForestSelection,
        id: i64,
        revision: u64,
        port: u16,
    ) -> Result<Value, &'static str> {
        if revision != selection.revision {
            return Err("FOLDER_SOURCE_CHANGED");
        }
        self.require_ready_forest(revision)?;
        let (root, conn) = api::current_catalog(&self.0).map_err(|_| "FOLDER_SOURCE_CHANGED")?;
        self.require_ready_forest(revision)?;
        let sql = format!(
            "SELECT f.rel_path,f.path,f.ext,f.size,f.mtime,f.mtime_ns,f.text_status,
               coalesce(nullif(json_extract(f.project_data,'$.source_sha256'),''),f.hash)
               FROM files f WHERE f.id=?2 AND {}",
            db::FOLDER_ROOT_SCOPE
        );
        let (name, path, ext, size, mtime, mtime_ns, read_status, sha) = conn
            .query_row(&sql, params![selection.filter(), id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)? as u64,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)? as u32,
                    r.get::<_, String>(6)?,
                    r.get::<_, Option<String>>(7)?,
                ))
            })
            .optional()
            .map_err(|_| "FOLDER_UNAVAILABLE")?
            .ok_or("SOURCE_DOCUMENT_NOT_FOUND")?;
        let (_, path) =
            api::verify_catalog_path(&conn, &root, Path::new(&path)).ok_or("SOURCE_UNAVAILABLE")?;
        if api::source_stamp(&path).ok() != Some((size, mtime, mtime_ns)) {
            return Err("FOLDER_SOURCE_CHANGED");
        }
        let notes = db::file_annotations(&conn, id).map_err(|_| "FOLDER_UNAVAILABLE")?;
        let revision_text = revision.to_string();
        let source = sha
            .as_deref()
            .filter(|sha| valid_digest(sha))
            .map(|sha| original_reference(id, &name, &ext, size, sha, &revision_text, port));
        self.require_ready_forest(revision)?;
        Ok(
            json!({"doc_id":format!("folder:{id}"),"name":name,"index_revision":revision_text,
            "read_status":read_status,"summary":notes.summary,"summary_origin":"catalog",
            "manual_topics":notes.topics,"suggested_topic":notes.suggested_topic,"source":source}),
        )
    }

    pub fn require_ready_forest(&self, revision: u64) -> Result<(), &'static str> {
        let progress = self.0.progress.read().unwrap();
        if self.0.generation.load(Ordering::SeqCst) != revision {
            return Err("FOLDER_SOURCE_CHANGED");
        }
        if progress.completed_generation != Some(revision) || progress.phase != "ready" {
            return Err("FOLDER_INDEX_NOT_READY");
        }
        Ok(())
    }
}

fn original_reference(
    id: i64,
    name: &str,
    ext: &str,
    size: u64,
    sha: &str,
    revision: &str,
    port: u16,
) -> Value {
    let (limit, suffix) = if ext == "pdf" {
        (512, "")
    } else {
        (64, "&attachment=true")
    };
    let url = (size <= limit * 1024 * 1024)
        .then(|| format!("http://127.0.0.1:{port}/folders/api/file/{id}/raw?sha256={sha}{suffix}"));
    json!({"doc_id":format!("folder:{id}"),"doc_name":name,"source_sha256":sha,
        "index_revision":revision,"url":url,"verification":"sha256_on_open"})
}
