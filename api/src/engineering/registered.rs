//! Explicit first read of a registered companion source, never an arbitrary path.
#[cfg(test)]
mod tests;
use super::*;

impl Companion {
    pub(super) async fn library_preview(
        &self,
        context: &Arc<Context>,
        body: &Value,
    ) -> Result<Value> {
        let doc_id = id(body, "doc_id")?;
        let dataset_id = id(body, "dataset_id")?;
        let request_id = id(body, "request_id")?;
        let doc = catalog(
            context,
            "library_document",
            json!({"doc_id":doc_id,"dataset_id":dataset_id}),
        )
        .await?;
        let name = doc["file_name"]
            .as_str()
            .and_then(|path| path.rsplit(['/', '\\']).next())
            .filter(|name| {
                name.rsplit_once('.').is_some_and(|(_, extension)| {
                    matches!(
                        extension.to_ascii_lowercase().as_str(),
                        "dwg" | "dxf" | "rvt" | "ifc" | "nwd" | "nwc"
                    )
                })
            })
            .ok_or("ENGINEERING_REQUEST_INVALID")?
            .to_owned();
        let owner = context.clone();
        let hash = tokio::task::spawn_blocking(move || {
            crate::documents::verified_original(&owner, &doc, "")
                .map(|(_, _, _, hash)| hash)
                .map_err(|code| match code {
                    "SOURCE_REVISION_CHANGED" => "ENGINEERING_SOURCE_CHANGED",
                    _ => "ENGINEERING_READ_FAILED",
                })
        })
        .await
        .map_err(|_| "ENGINEERING_READ_FAILED")??;
        let overview = self.projects().await?;
        let projects = overview["projects"]
            .as_array()
            .ok_or("ENGINEERING_RESPONSE_INVALID")?;
        let preferred = body["project_id"].as_str().unwrap_or("");
        let comparable_name = name.to_lowercase();
        let query: String = name.chars().take(64).collect();
        let mut possible = Vec::new();
        for project in projects
            .iter()
            .filter(|p| p["available"] == true && p["id"] == preferred)
            .chain(
                projects
                    .iter()
                    .filter(|p| p["available"] == true && p["id"] != preferred),
            )
        {
            let project_id = id(project, "id")?;
            let mut offset = 0;
            loop {
                let page = self
                    .registered_sources(&json!({"project_id":project_id,"q":query,"offset":offset}))
                    .await?;
                for item in page["items"]
                    .as_array()
                    .ok_or("ENGINEERING_RESPONSE_INVALID")?
                {
                    if item["available"] != true
                        || item["missing"] == true
                        || item["relative_path"]
                            .as_str()
                            .and_then(|p| p.rsplit(['/', '\\']).next())
                            .is_none_or(|basename| basename.to_lowercase() != comparable_name)
                    {
                        continue;
                    }
                    let target = json!({"action":"preview","project_id":project_id,"doc_id":id(item,"doc_id")?,
                        "expected_source_sha256":hash,"request_id":request_id});
                    if item["sha256"] == hash {
                        return Ok(target);
                    }
                    if item["sha256"].as_str().is_none_or(str::is_empty) {
                        possible.push(target);
                    }
                }
                let Some(next) = page["next_offset"].as_u64() else {
                    break;
                };
                offset = next;
            }
        }
        match possible.len() {
            0 => Err("ENGINEERING_LIBRARY_NOT_REGISTERED".into()),
            1 => Ok(possible.pop().unwrap()),
            _ => Err("ENGINEERING_LIBRARY_AMBIGUOUS".into()),
        }
    }

    pub(super) async fn registered_sources(&self, body: &Value) -> Result<Value> {
        let project = id(body, "project_id")?;
        let status = self.get("/api/models/status", &[]).await?;
        let readers = status["readers"]
            .as_object()
            .ok_or("ENGINEERING_RESPONSE_INVALID")?;
        let query = body["q"].as_str().unwrap_or("");
        if query.len() > 256 {
            return Err("ENGINEERING_REQUEST_INVALID".into());
        }
        let page = self
            .get(
                "/api/documents",
                &[
                    ("project_id", project.into()),
                    ("offset", body["offset"].as_u64().unwrap_or(0).to_string()),
                    ("q", query.into()),
                ],
            )
            .await?;
        if !page["next_offset"].is_null()
            && !page["next_offset"]
                .as_u64()
                .is_some_and(|n| n > body["offset"].as_u64().unwrap_or(0))
        {
            return Err("ENGINEERING_CURSOR_INVALID".into());
        }
        if page["project_id"] != project {
            return Err("ENGINEERING_IDENTITY_MISMATCH".into());
        }
        let mut items = Vec::new();
        for row in page["documents"]
            .as_array()
            .ok_or("ENGINEERING_RESPONSE_INVALID")?
        {
            let name = row["relative_path"]
                .as_str()
                .ok_or("ENGINEERING_RESPONSE_INVALID")?;
            let format = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
            let Some(reader) = readers.get(&format) else {
                continue;
            };
            id(row, "doc_id")?;
            items.push(
                json!({"doc_id":row["doc_id"],"relative_path":name,"format":format,
                "sha256":row["sha256"],"available":reader["available"]==true,
                "missing":row["status"]=="missing" || row["status"]=="MISSING"}),
            );
        }
        // Never return the companion's transient write token to the browser or model.
        Ok(json!({"project_id":project,"items":items,"next_offset":page["next_offset"]}))
    }

    pub(super) async fn read_registered(&self, body: &Value) -> Result<String> {
        let project = id(body, "project_id")?;
        let doc = id(body, "doc_id")?;
        let request = id(body, "request_id")?;
        if request.len() > 128 {
            return Err("ENGINEERING_REQUEST_INVALID".into());
        }
        let expected = body
            .get("expected_source_sha256")
            .filter(|v| v.as_str() != Some(""));
        if let Some(value) = expected {
            les_core::engineering::digest(value).map_err(str::to_owned)?;
        }
        // Use the companion's existing local handshake only after an explicit user action.
        let status = self.get("/api/models/status", &[]).await?;
        let token = status["write_token"]
            .as_str()
            // An opaque local credential, not a SHA digest. The companion uses
            // UUID hex today; other bounded header-safe tokens remain compatible.
            .filter(|s| (16..=1024).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_graphic()))
            .ok_or("ENGINEERING_PERMISSION_DENIED")?;
        let mut url = self
            .url
            .join("/api/models/read")
            .map_err(|_| "ENGINEERING_ENDPOINT_INVALID")?;
        url.query_pairs_mut().append_pair("project_id", project);
        let mut response = self
            .client
            .post(url)
            .timeout(Duration::from_secs(150))
            .header("Origin", self.url.as_str().trim_end_matches('/'))
            .header("X-Uvyazka-Token", token)
            .header("Content-Type", "application/json")
            .body(json!({"doc_id":doc,"request_id":request}).to_string())
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    "ENGINEERING_READ_TIMEOUT"
                } else {
                    "ENGINEERING_UNAVAILABLE"
                }
            })?;
        if response.status() == reqwest::StatusCode::FORBIDDEN {
            return Err("ENGINEERING_PERMISSION_DENIED".into());
        }
        if !response.status().is_success() {
            return Err("ENGINEERING_READ_FAILED".into());
        }
        let mut bytes = Vec::new();
        while let Some(part) = response
            .chunk()
            .await
            .map_err(|_| "ENGINEERING_READ_FAILED")?
        {
            if bytes.len() + part.len() > 1024 * 1024 {
                return Err("ENGINEERING_RESPONSE_LIMIT".into());
            }
            bytes.extend_from_slice(&part);
        }
        let result: Value =
            serde_json::from_slice(&bytes).map_err(|_| "ENGINEERING_RESPONSE_INVALID")?;
        if result["project_id"] != project || result["source"]["doc_id"] != doc {
            return Err("ENGINEERING_IDENTITY_MISMATCH".into());
        }
        if result["freshness"]["status"] != "content_hash_matches"
            || expected.is_some_and(|sha| result["source"]["sha256"] != *sha)
        {
            return Err("ENGINEERING_SOURCE_CHANGED".into());
        }
        Ok(id(&result, "dataset_id")?.to_owned())
    }
}
