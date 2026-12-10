//! Local reranking and bounded discovery using the assigned folder search model.
use crate::{embedding_inference, index_batch::configuration::Settings, Context};
use les_forest::{SearchQuery, Workspace};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc, time::Instant};
use tokio::sync::Mutex;

const CACHE_LIMIT: usize = 1280;
const DEFAULT_RESULTS: usize = 48;
const BATCH: usize = 16;

type Vector = Arc<[f32]>;

#[derive(Default)]
pub(crate) struct Cache {
    revision: String,
    vectors: HashMap<String, Vector>,
    warming: Option<u64>,
}

fn binding(context: &Context) -> Result<(String, String), String> {
    let execution = crate::chat::unwrap(crate::library::catalog(
        &context.database,
        "model_execution_snapshot",
        json!({"role":"embeddings"}),
    ))
    .map_err(|failure| failure.code)?;
    let revision = &execution["revision"];
    let id = revision["revision_id"]
        .as_str()
        .ok_or("EMBEDDING_MODEL_NOT_ASSIGNED")?;
    if revision["locality"] != "loopback" {
        return Err("FOLDER_LOCAL_EMBEDDING_REQUIRED".into());
    }
    let model = revision["model_id"]
        .as_str()
        .ok_or("EMBEDDING_MODEL_NOT_ASSIGNED")?;
    Ok((id.into(), model.into()))
}

fn vectors(raw: &[u8], expected: usize) -> Result<Vec<Vector>, String> {
    const INVALID: &str = "UPSTREAM_EMBEDDING_RESPONSE_INVALID";
    let end = raw.iter().position(|byte| *byte == b'\n').ok_or(INVALID)?;
    let header: Value = serde_json::from_slice(&raw[..end]).map_err(|_| INVALID)?;
    let dimension = header["dimension"]
        .as_u64()
        .filter(|dim| (1..=4096).contains(dim))
        .ok_or(INVALID)? as usize;
    let rows = &raw[end + 1..];
    if header["count"].as_u64() != Some(expected as u64) || rows.len() != expected * dimension * 8 {
        return Err(INVALID.into());
    }
    rows.chunks_exact(dimension * 8)
        .map(|row| {
            let vector: Vec<_> = row
                .chunks_exact(8)
                .map(|part| f64::from_le_bytes(part.try_into().expect("eight-byte vector value")))
                .collect();
            let norm = vector.iter().map(|value| value * value).sum::<f64>().sqrt();
            if !norm.is_finite() || norm <= 0.0 {
                return Err(INVALID.into());
            }
            Ok(vector
                .into_iter()
                .map(|value| (value / norm) as f32)
                .collect::<Vec<_>>()
                .into())
        })
        .collect()
}

async fn embed(
    context: &Arc<Context>,
    revision: &str,
    inputs: &[String],
) -> Result<Vec<Vector>, String> {
    let raw = embedding_inference::execute(
        context.clone(),
        &json!({
            "schema":"les.embedding-inference.v1","revision_id":revision,"inputs":inputs,
            "timeout_seconds":90,"allow_remote":false,"response_limit":4 * 1024 * 1024
        }),
    )
    .await?;
    vectors(&raw, inputs.len())
}

fn cosine(lhs: &[f32], rhs: &[f32]) -> Result<f32, String> {
    if lhs.len() != rhs.len() {
        return Err("EMBEDDING_DIMENSION_MISMATCH".into());
    }
    Ok(lhs.iter().zip(rhs).map(|(left, right)| left * right).sum())
}

fn gemma_model(model: &str) -> bool {
    let name = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .split(':')
        .next()
        .unwrap_or(model);
    matches!(name, "embeddinggemma" | "embeddinggemma-2")
}

fn document_input(raw: String, gemma: bool) -> String {
    if gemma {
        if let Some((title, body)) = raw.split_once('\n') {
            return format!("title: {title} | text: {body}");
        }
    }
    raw
}

async fn warm(
    context: Arc<Context>,
    workspace: Workspace,
    cache: Arc<Mutex<Cache>>,
    revision: String,
    generation: u64,
    pending: Vec<(String, String)>,
) {
    for batch in pending.chunks(4) {
        if !workspace.is_current_generation(generation) {
            break;
        }
        let mut state = cache.lock().await;
        if state.revision != revision
            || state.warming != Some(generation)
            || state.vectors.len() + batch.len() > CACHE_LIMIT
        {
            break;
        }
        let texts: Vec<_> = batch.iter().map(|(_, text)| text.clone()).collect();
        let Ok(found) = embed(&context, &revision, &texts).await else {
            break;
        };
        for ((key, _), vector) in batch.iter().zip(found) {
            state.vectors.insert(key.clone(), vector);
        }
        drop(state);
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    }
    let mut state = cache.lock().await;
    if state.revision == revision && state.warming == Some(generation) {
        state.warming = None;
    }
}

pub(crate) async fn search(
    context: Arc<Context>,
    workspace: &Workspace,
    query: SearchQuery,
    include_anchors: bool,
) -> Result<(Value, HashMap<i64, String>), String> {
    let start = Instant::now();
    let question = query.q.trim().to_owned();
    if question.is_empty() || question.chars().count() > 500 {
        return Err("FOLDER_SEMANTIC_QUERY_INVALID".into());
    }
    let limit = query
        .limit
        .unwrap_or(DEFAULT_RESULTS)
        .clamp(1, DEFAULT_RESULTS);
    let (revision, model) = binding(&context)?;
    let gemma = gemma_model(&model);
    let discover = gemma && !question.chars().any(|ch| ch.is_numeric());
    let input = if gemma {
        format!("task: search result | query: {question}")
    } else {
        Settings::load(&context.state_root)?.embedding_query(&question)?
    };
    let mut snapshot = workspace
        .semantic_candidates(query, discover)
        .await
        .map_err(|status| {
            if status == axum::http::StatusCode::CONFLICT {
                "FOLDER_SEARCH_SCOPE_CHANGED"
            } else {
                "FOLDER_SEARCH_FAILED"
            }
        })?;
    if snapshot.passages.is_empty() && snapshot.discovery.is_empty() {
        return Err("FOLDER_SEMANTIC_NO_TEXT".into());
    }

    let shared_cache = &context.folder_semantic_cache;
    let mut cache = tokio::time::timeout(std::time::Duration::from_secs(6), shared_cache.lock())
        .await
        .map_err(|_| "EMBEDDING_BUSY")?;
    if cache.revision != revision
        || cache.vectors.len().saturating_add(snapshot.passages.len()) > CACHE_LIMIT
    {
        cache.vectors.clear();
        cache.revision = revision.clone();
        cache.warming = None;
    }
    let mut missing = Vec::new();
    let mut assigned = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (doc, passage) in snapshot.passages {
        let passage = document_input(passage, gemma);
        let key = les_core::sha256_hex(passage.as_bytes());
        if !cache.vectors.contains_key(&key) && seen.insert(key.clone()) {
            missing.push((key.clone(), passage));
        }
        assigned.push((doc, key));
    }
    let mut query_vector = embed(&context, &revision, &[input]).await?;
    let query_vector = query_vector
        .pop()
        .ok_or("UPSTREAM_EMBEDDING_RESPONSE_INVALID")?;
    for batch in missing.chunks(BATCH) {
        if !workspace.is_current_generation(snapshot.generation) {
            return Err("FOLDER_SEARCH_SCOPE_CHANGED".into());
        }
        let texts: Vec<_> = batch.iter().map(|(_, text)| text.clone()).collect();
        let embeddings = embed(&context, &revision, &texts).await?;
        for ((key, _), embedding) in batch.iter().zip(embeddings) {
            cache.vectors.insert(key.clone(), embedding);
        }
    }
    if !workspace.is_current_generation(snapshot.generation) {
        return Err("FOLDER_SEARCH_SCOPE_CHANGED".into());
    }
    if binding(&context)?.0 != revision {
        return Err("FOLDER_MODEL_CHANGED".into());
    }

    let mut best = HashMap::<i64, f32>::new();
    for (doc, key) in assigned {
        let embedding = cache
            .vectors
            .get(&key)
            .ok_or("UPSTREAM_EMBEDDING_RESPONSE_INVALID")?;
        let score = cosine(&query_vector, embedding)?;
        best.entry(doc)
            .and_modify(|previous| *previous = previous.max(score))
            .or_insert(score);
    }
    let mut warm_pending = Vec::new();
    let mut extra_hits = Vec::new();
    let mut anchors = HashMap::new();
    for (hit, passages) in snapshot.discovery {
        let mut top = None::<(f32, Option<String>)>;
        for passage in passages {
            let anchor = include_anchors
                .then(|| {
                    let (_, body) = passage.split_once('\n')?;
                    let line = body.lines().map(str::trim).max_by_key(|line| line.len())?;
                    Some(
                        line.chars()
                            .take(80)
                            .collect::<String>()
                            .trim_end()
                            .to_owned(),
                    )
                })
                .flatten();
            let passage = document_input(passage, gemma);
            let key = les_core::sha256_hex(passage.as_bytes());
            if let Some(vector) = cache.vectors.get(&key) {
                let score = cosine(&query_vector, vector)?;
                if top.as_ref().is_none_or(|(previous, _)| score > *previous) {
                    top = Some((score, anchor));
                }
            } else if seen.insert(key.clone()) {
                warm_pending.push((key, passage));
            }
        }
        if let Some((score, anchor)) = top {
            best.insert(hit.id, score);
            if let Some(anchor) = anchor.filter(|text| !text.is_empty()) {
                anchors.insert(hit.id, anchor);
            }
            extra_hits.push(hit);
        }
    }
    let discovered = extra_hits.len();
    let reranked = best.len();
    let mut semantic: Vec<_> = best.into_iter().collect();
    semantic.sort_by(|(left_id, left), (right_id, right)| {
        right.total_cmp(left).then_with(|| left_id.cmp(right_id))
    });
    let by_semantic_rank: HashMap<_, _> = semantic
        .into_iter()
        .enumerate()
        .map(|(index, (id, _))| (id, index + 1))
        .collect();
    let lexical_size = snapshot.results.hits.len();
    let mut ranked = std::mem::take(&mut snapshot.results.hits)
        .into_iter()
        .chain(extra_hits)
        .enumerate()
        .map(|(index, mut hit)| {
            let exact = matches!(hit.match_kind.as_str(), "exact" | "hybrid");
            if !exact {
                if let Some(position) = by_semantic_rank.get(&hit.id) {
                    let lexical = if index < lexical_size {
                        0.25 / (9 + index) as f64
                    } else {
                        0.0
                    };
                    hit.score = 1.0 / (8 + position) as f64 + lexical;
                    hit.match_kind = "semantic".into();
                } else {
                    hit.score = 0.0;
                }
            }
            (exact, index, hit)
        })
        .collect::<Vec<_>>();
    ranked.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| {
                if a.0 {
                    a.1.cmp(&b.1)
                } else {
                    b.2.score.total_cmp(&a.2.score)
                }
            })
            .then_with(|| a.1.cmp(&b.1))
    });
    // Keep the strongest lexical result available beside semantic matches.
    // Full literal matches are already pinned above the entire semantic list.
    let protected_rank = limit.min(10);
    if let Some(position) = ranked
        .iter()
        .position(|(_, original_rank, _)| lexical_size > 0 && *original_rank == 0)
    {
        let destination = ranked
            .iter()
            .take_while(|(exact, _, _)| *exact)
            .count()
            .max(protected_rank - 1);
        if position > destination {
            let lexical_leader = ranked.remove(position);
            ranked.insert(destination, lexical_leader);
        }
    }
    if discover && cache.warming != Some(snapshot.generation) && !warm_pending.is_empty() {
        cache.warming = Some(snapshot.generation);
        tokio::spawn(warm(
            context.clone(),
            workspace.clone(),
            shared_cache.clone(),
            revision,
            snapshot.generation,
            warm_pending,
        ));
    }
    snapshot.results.hits = ranked
        .into_iter()
        .take(limit)
        .map(|(_, _, hit)| hit)
        .collect();
    snapshot.results.elapsed_ms = start.elapsed().as_millis() as f64;
    let mut result = serde_json::to_value(snapshot.results).map_err(|_| "FOLDER_SEARCH_FAILED")?;
    result["semantic"] = json!({"documents":reranked,"model_id":model,"outside_lexical":discovered,
        "preparing":discover && cache.warming == Some(snapshot.generation)});
    Ok((result, anchors))
}
