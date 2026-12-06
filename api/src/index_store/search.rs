//! Shared owned-storage reads and Server/Edge hybrid retrieval for native consumers.
use super::Store;
use crate::Context;
use les_core::retrieval_fusion::retrieve as fuse;
use serde_json::{json, Value};
use std::{collections::HashMap, time::Duration};
type Result<T> = std::result::Result<T, String>;
pub(super) async fn server_read(
    client: &reqwest::Client,
    target: &reqwest::Url,
    key: &str,
    collection: &str,
    operation: &str,
    body: &Value,
) -> std::result::Result<Value, &'static str> {
    let mut url = target.clone();
    {
        let mut path = url
            .path_segments_mut()
            .map_err(|_| "INDEX_READ_UNAVAILABLE")?;
        path.pop_if_empty()
            .extend(["collections", collection, "points"]);
        if operation == "query_groups" {
            path.extend(["query", "groups"]);
        } else if operation != "retrieve" {
            path.push(operation);
        }
    }
    let mut reply = client
        .post(url)
        .header("api-key", key)
        .header("content-type", "application/json")
        .body(body.to_string())
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|_| "INDEX_READ_UNAVAILABLE")?;
    if !reply.status().is_success() {
        return Err("INDEX_READ_UNAVAILABLE");
    }
    let mut bytes = Vec::new();
    while let Some(part) = reply.chunk().await.map_err(|_| "INDEX_READ_UNAVAILABLE")? {
        if bytes.len() + part.len() > 24 * 1024 * 1024 {
            return Err("INDEX_READ_LIMIT");
        }
        bytes.extend(part);
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| "INDEX_READ_INVALID")?;
    if value["status"] != "ok" {
        return Err("INDEX_READ_UNAVAILABLE");
    }
    Ok(value["result"].clone())
}

impl Store {
    pub(crate) async fn read_owned(
        &self,
        context: &Context,
        collection: &str,
        operation: &str,
        body: Value,
    ) -> Result<Value> {
        if let Some(code) = self.recovery_error() {
            return Err(code.into());
        }
        if !matches!(
            operation,
            "scroll" | "retrieve" | "query" | "query_groups" | "count"
        ) {
            return Err("INDEX_READ_OPERATION_INVALID".into());
        }
        #[cfg(feature = "edge")]
        if let Some(edge) = self.edge.get() {
            if edge.collection() != collection {
                return Err("INDEX_COLLECTION_MISMATCH".into());
            }
            let edge = edge.clone();
            let operation = operation.to_owned();
            return tokio::task::spawn_blocking(move || {
                edge.call(&operation, &body).map_err(str::to_owned)
            })
            .await
            .map_err(|_| "INDEX_READ_UNAVAILABLE".to_owned())?;
        }
        Ok(server_read(
            &context.client,
            &self.target,
            &self.key,
            collection,
            operation,
            &body,
        )
        .await?)
    }
    pub(crate) async fn hybrid_owned(&self, context: &Context, request: Value) -> Result<Value> {
        if let Some(code) = self.recovery_error() {
            return Err(code.into());
        }
        #[cfg(feature = "edge")]
        if let Some(edge) = self.edge.get() {
            if request["collection"] != edge.collection() {
                return Err("INDEX_COLLECTION_MISMATCH".into());
            }
            let edge = edge.clone();
            return tokio::task::spawn_blocking(move || {
                edge.hybrid_search(&request).map_err(str::to_owned)
            })
            .await
            .map_err(|_| "INDEX_READ_UNAVAILABLE".to_owned())?;
        }
        let collection = request["collection"]
            .as_str()
            .ok_or("INDEX_COLLECTION_MISMATCH")?;
        let mut revision = self.revision(context, collection).await?;
        let limit = request["limit"]
            .as_u64()
            .filter(|v| (1..=512).contains(v))
            .ok_or("INDEX_READ_LIMIT")? as usize;
        let mut filters = request["filters"].clone();
        filters["node_roles"] = json!(["evidence", ""]);
        let mut global = self
            .server_leg(context, &request, &filters, &revision, limit)
            .await;
        if global
            .as_ref()
            .is_err_and(|code| code == "INDEX_SPARSE_STALE")
        {
            self.refresh_postings(
                context,
                collection,
                &les_core::sha256_hex(collection.as_bytes()),
            )
            .await?;
            revision = self.revision(context, collection).await?;
            global = self
                .server_leg(context, &request, &filters, &revision, limit)
                .await;
        }
        let mut points = global?;
        let literal_limit = request["literal_limit"].as_u64().unwrap_or(0) as usize;
        if literal_limit > 0
            && request["overview"] != true
            && filters["doc_filter"].as_array().is_none_or(Vec::is_empty)
        {
            let literal = self
                .literal_evidence(
                    context,
                    collection,
                    &request,
                    &filters,
                    literal_limit.min(limit),
                )
                .await;
            match literal {
                Ok(mut literal) => {
                    points.retain(|point| !literal.iter().any(|hit| hit["id"] == point["id"]));
                    literal.extend(points);
                    literal.truncate(limit);
                    points = literal;
                }
                Err(code) => eprintln!(
                    "{}",
                    json!({"event":"index_literal_search_unavailable","code":code})
                ),
            }
        }
        let mut hierarchy_candidates = Vec::new();
        if request["hierarchy"] == true {
            filters["node_roles"] = json!(["navigation"]);
            let navigation = self
                .server_leg(
                    context,
                    &request,
                    &filters,
                    &revision,
                    (limit / 2).clamp(4, 16),
                )
                .await?;
            let ids: Vec<_> = navigation
                .iter()
                .filter_map(|p| p["payload"]["node_id"].as_str())
                .filter(|s| !s.is_empty())
                .collect();
            if !ids.is_empty() {
                filters["node_roles"] = json!(["evidence", ""]);
                filters["ancestor_ids"] = json!(ids);
                let children = self
                    .server_leg(context, &request, &filters, &revision, limit)
                    .await?;
                hierarchy_candidates =
                    les_core::bm25::hierarchy_candidates(&points, children, limit);
            }
        }
        points.retain(|p| p["payload"]["text"].as_str().is_some_and(|s| !s.is_empty()));
        if self.revision(context, collection).await? != revision {
            return Err("INDEX_CHANGED_DURING_SEARCH".into());
        }
        Ok(
            json!({"points":points,"revision":revision,"channels":["dense","bm25_postings"],"fusion":request["fusion"].as_str().unwrap_or("rrf"),"hierarchy":request["hierarchy"]==true,"hierarchy_candidates":hierarchy_candidates}),
        )
    }
    async fn literal_evidence(
        &self,
        context: &Context,
        collection: &str,
        request: &Value,
        filters: &Value,
        limit: usize,
    ) -> Result<Vec<Value>> {
        let query = request["text"]
            .as_str()
            .ok_or("INDEX_QUERY_INVALID")?
            .to_owned();
        let database = context.database.clone();
        let datasets = filters["dataset_ids"].clone();
        let owner = collection.to_owned();
        let ids = tokio::task::spawn_blocking(move || {
            les_core::lexical_schema::phrase_candidates(&database, &owner, &datasets, &query, limit)
        })
        .await
        .map_err(|_| "INDEX_LITERAL_SEARCH_UNAVAILABLE")??;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut filter = query_filter(filters);
        filter["must"]
            .as_array_mut()
            .ok_or("INDEX_QUERY_INVALID")?
            .push(json!({"has_id": ids}));
        let rows = self
            .read_owned(
                context,
                collection,
                "scroll",
                json!({"filter":filter,"limit":ids.len(),"with_payload":true,"with_vector":false}),
            )
            .await?;
        let mut rows: HashMap<_, _> = rows["points"]
            .as_array()
            .ok_or("INDEX_READ_INVALID")?
            .iter()
            .cloned()
            .map(|point| (point["id"].to_string(), point))
            .collect();
        Ok(ids
            .iter()
            .filter_map(|id| rows.remove(&id.to_string()))
            .filter(|point| {
                point["payload"]["text"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
            })
            .map(|mut point| {
                point["score"] = json!(0.0);
                point["retrieval_fusion"] = json!({"literal_phrase": true});
                point
            })
            .collect())
    }

    pub(crate) async fn lexical_hits(
        &self,
        context: &Context,
        collection: &str,
        text: &str,
        filters: &Value,
        revision: &Value,
        prefetch: usize,
        overview: bool,
    ) -> Result<Value> {
        let database = self
            .content_root(context)
            .join(".index-replacements")
            .join(&les_core::sha256_hex(collection.as_bytes())[..24])
            .join("bm25.sqlite");
        let text = text.to_owned();
        let filters = filters.clone();
        let revision = revision.clone();
        tokio::task::spawn_blocking(move||->Result<Value>{
            let tokens=les_core::lexical::query(&text)?;
            let terms=tokens["documents"][0]["terms"].as_object().ok_or("INDEX_SPARSE_CONTRACT_INVALID")?.keys().cloned().collect::<Vec<_>>();
            if terms.is_empty(){return Ok(json!({"hits":[]}));}
            let mut query=json!({"action":"search","database":database,"revision":revision,"terms":terms,"limit":prefetch*if overview{2}else{1},
                "dataset_ids":filters["dataset_ids"],"doc_filter":filters["doc_filter"],"node_roles":filters["node_roles"],"ancestor_ids":filters["ancestor_ids"]});
            if overview {query["group_size"]=json!(2);}
            Ok(les_core::bm25::execute(&query)?)
        }).await.map_err(|_|"INDEX_SPARSE_OWNER_FAILED")?
    }
    async fn server_leg(
        &self,
        context: &Context,
        request: &Value,
        filters: &Value,
        revision: &Value,
        limit: usize,
    ) -> Result<Vec<Value>> {
        let collection = request["collection"]
            .as_str()
            .ok_or("INDEX_COLLECTION_MISMATCH")?;
        let prefetch = (limit * 2).max(24);
        let filter = query_filter(filters);
        let dense_request = json!({"query":request["vector"],"using":request["dense_name"],"filter":filter,"limit":prefetch,"with_payload":true});
        let overview = request["overview"] == true;
        let dense = if overview {
            let mut points = Vec::new();
            for query in
                les_core::overview::dense_requests(&dense_request, &filters["dataset_ids"])?
            {
                let groups = self
                    .read_owned(context, collection, "query_groups", query)
                    .await?;
                les_core::overview::merge_dense(&mut points, &groups, prefetch)?;
            }
            points
        } else {
            self.read_owned(context, collection, "query", dense_request)
                .await?["points"]
                .as_array()
                .cloned()
                .ok_or("INDEX_READ_INVALID")?
        };
        let lexical = self
            .lexical_hits(
                context,
                collection,
                request["text"].as_str().ok_or("INDEX_QUERY_INVALID")?,
                filters,
                revision,
                prefetch,
                overview,
            )
            .await?;
        let hits = lexical["hits"]
            .as_array()
            .ok_or("INDEX_SPARSE_CONTRACT_INVALID")?;
        let ids = hits
            .iter()
            .map(|hit| {
                serde_json::from_str::<Value>(
                    hit[0].as_str().ok_or("INDEX_SPARSE_CONTRACT_INVALID")?,
                )
                .map_err(|_| "INDEX_SPARSE_CONTRACT_INVALID")
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut lexical_points = Vec::new();
        if !ids.is_empty() {
            let read = self
                .read_owned(
                    context,
                    collection,
                    "retrieve",
                    json!({"ids":ids,"with_payload":true,"with_vector":false}),
                )
                .await?;
            let rows = read.as_array().ok_or("INDEX_READ_INVALID")?;
            let mut map: HashMap<_, _> = rows
                .iter()
                .map(|p| (p["id"].to_string(), p.clone()))
                .collect();
            if map.len() != ids.len() {
                return Err("INDEX_CHANGED_DURING_SEARCH".into());
            }
            for (id, hit) in ids.iter().zip(hits) {
                let mut point = map
                    .remove(&id.to_string())
                    .ok_or("INDEX_CHANGED_DURING_SEARCH")?;
                point["score"] = hit[1].clone();
                lexical_points.push(point);
            }
        }
        let fusion = if overview {
            les_core::overview::fuse_documents
        } else {
            fuse
        };
        fusion(
            &[dense, lexical_points],
            limit,
            request["rank_constant"].as_f64().unwrap_or(2.),
            request["fusion"].as_str().unwrap_or("rrf"),
            request["preserve_heads"] == true,
        )
        .map_err(str::to_owned)
    }
}
fn query_filter(filters: &Value) -> Value {
    let mut must = Vec::new();
    for (name, key) in [
        ("dataset_ids", "dataset_id"),
        ("doc_filter", "file_name"),
        ("node_roles", "node_role"),
        ("ancestor_ids", "ancestor_ids"),
    ] {
        if let Some(values) = filters[name].as_array().filter(|v| !v.is_empty()) {
            let condition = json!({"key":key,"match":{"any":values}});
            must.push(if name == "node_roles" && values.iter().any(|v| v == "") {
                json!({"should":[condition,{"is_empty":{"key":"node_role"}}]})
            } else {
                condition
            });
        }
    }
    let mut result = json!({"must":must});
    if filters["node_roles"]
        .as_array()
        .is_some_and(|v| v.iter().any(|v| v == "evidence") && !v.iter().any(|v| v == "navigation"))
    {
        result["must_not"] = json!([{"key":"evidence_admissible","match":{"value":false}}]);
    }
    result
}
