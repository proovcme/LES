//! Query-time dense/BM25/RRF followed by generation-checked parent reads.
use super::*;
use crate::index_batch::configuration::{identity, tokenizer, Settings};
mod addressed_rows;
mod envelope;
pub(super) mod failures;
mod indexed_page;
mod indexed_workbooks;
mod matching;
mod packing;
mod pagination;
mod physical;
mod query_cache;
mod ready;
mod rvt_records;
mod trial;
mod views;
pub(super) fn original_reader(name: &str) -> &'static str {
    match name
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "pdf" => "read_pdf_source",
        "xlsx" | "xlsm" | "xls" | "csv" | "parquet" => "read_excel_source",
        _ => "read_source",
    }
}
#[cfg(test)]
#[test]
fn incomplete_search_slices_point_to_the_original_format_reader() {
    assert_eq!(original_reader("Папка/Скан.PDF"), "read_pdf_source");
    assert_eq!(original_reader("Schedule.XLSX"), "read_excel_source");
    assert_eq!(original_reader("Manual.docx"), "read_source");
}
use envelope::fit_envelope_budget;
#[cfg(test)]
use envelope::{canonical_chars, json_item_count};
use pagination::Page;
pub(super) async fn rank_units(
    points: Vec<Value>,
    query: String,
    automatic: bool,
) -> Result<Vec<Value>> {
    Ok(
        tokio::task::spawn_blocking(move || matching::rank(points, query, automatic))
            .await
            .map_err(|_| "SOURCE_READ_FAILED")??,
    )
}
pub(super) fn bound_word(reply: &mut Value) -> Result<()> {
    fit_envelope_budget(reply, 22000, 230)
}
pub(super) fn bound_pdf_excerpts(reply: &mut Value, max_chars: usize) -> Result<()> {
    envelope::fit_context(reply, max_chars, true)?;
    *reply = super::packet::encode(reply)?;
    Ok(())
}

fn pinned_revision(args: &Value, revision: &Value) -> Result<()> {
    if args["index_revision"]
        .as_str()
        .is_some_and(|v| !v.is_empty() && revision != v)
    {
        return Err("INDEX_CHANGED_DURING_SEARCH".into());
    }
    Ok(())
}
#[cfg(test)]
#[test]
fn a_continuation_never_silently_reads_another_index_generation() {
    let args = json!({"index_revision":"generation-a"});
    assert!(pinned_revision(&args, &json!("generation-a")).is_ok());
    assert_eq!(
        pinned_revision(&args, &json!("generation-b"))
            .unwrap_err()
            .code,
        "INDEX_CHANGED_DURING_SEARCH"
    );
}

/// Keep distinct ranked hits on the same PDF page so two different facts on one
/// page are never collapsed away before answer assembly; deduplicate only
/// identical materialized Word reading units or identical PDF page text.
fn reading_units(points: &[Value]) -> Vec<Value> {
    let word_key = |p: &Value| {
        let p = &p["payload"];
        p["source_unit_id"].as_u64().map(|unit| {
            json!([
                p["dataset_id"],
                p["file_name"],
                p["source_sha256"],
                "word",
                unit
            ])
            .to_string()
        })
    };
    let materialized_word: std::collections::HashSet<_> = points
        .iter()
        .filter(|p| p["payload"]["word_reading_schema"] == "les.document-reading.v1")
        .filter_map(&word_key)
        .collect();
    let page_key = |payload: &Value, page: u64| {
        json!([
            payload["dataset_id"],
            payload["file_name"],
            payload["source_sha256"],
            page
        ])
        .to_string()
    };
    let projected_pages: std::collections::HashSet<_> = points
        .iter()
        .map(|row| &row["payload"])
        .filter(|p| {
            p["pdf_page_view_schema"] == "les.pdf-page-view.v1"
                && p["pdf_page_view"]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty())
        })
        .filter_map(|p| p["page"].as_u64().map(|page| page_key(p, page)))
        .collect();
    let mut seen_word = std::collections::HashSet::new();
    let mut seen_pdf_text = std::collections::HashSet::new();
    points
        .iter()
        .filter(|p| {
            if let Some(key) = word_key(p) {
                if materialized_word.contains(&key) {
                    return seen_word.insert(key);
                }
            }
            let payload = &p["payload"];
            if let Some(page) = payload["page"].as_u64() {
                let text = payload["text"].as_str().unwrap_or("").trim();
                let key = page_key(payload, page);
                // Only a materialized page guarantees that textless hits point to
                // the same reading unit. Unprojected continuations retain their IDs.
                if text.is_empty() && !projected_pages.contains(&key) {
                    return true;
                }
                return seen_pdf_text.insert((key, text.to_owned()));
            }
            true
        })
        .cloned()
        .collect()
}
fn visuals_complete(payload: &Value) -> bool {
    payload["visual_coverage"] != "partial"
        && payload["unread_visual_count"].as_u64().unwrap_or(0) == 0
}
fn query_text(settings: &Settings, query: &str) -> Result<String> {
    match settings.get("RAG_QUERY_EMBEDDING_MODE","raw-v1") {
        "raw-v1"=>Ok(query.into()),
        "e5-retrieval-v1"=>Ok(format!("query: {query}")),
        "bge-retrieval-v1"=>Ok(format!("Represent this sentence for searching relevant passages: {query}")),
        // The same explicit asymmetric contract as the legacy adapter. It changes
        // only query embeddings; indexed document vectors are never rewritten.
        "qwen-retrieval-v1" if settings.get("LES_EMBED_PROFILE","legacy")=="qwen"=>Ok(format!("Instruct: Given a search query, retrieve relevant passages from the selected corpus\nQuery: {query}")),
        _=>Err("QUERY_EMBEDDING_CONTRACT_INVALID".into())
    }
}
pub(crate) async fn configuration(
    context: Arc<Context>,
    embedding: bool,
) -> Result<(Value, Value, String, bool)> {
    scoped_configuration(context, embedding, None).await
}
async fn scoped_configuration(
    context: Arc<Context>,
    embedding: bool,
    remote_scope: Option<Value>,
) -> Result<(Value, Value, String, bool)> {
    tokio::task::spawn_blocking(move||->Result<_>{
        let settings=Settings::load(&context.state_root)?;
        let (_,path)=identity(&context,&settings)?;
        let bytes=std::fs::read(path).map_err(|_|"INDEX_NOT_CONFIGURED")?;
        if bytes.len()>1024*1024{return Err("INDEX_SETTINGS_INVALID".into());}
        let contract:Value=serde_json::from_slice(&bytes).map_err(|_|"INDEX_SETTINGS_INVALID")?;
        let mut frozen=les_core::index_configuration::execute(&json!({"contract":contract,"settings":settings.core_values(),"tokenizer":tokenizer(&settings,&contract)?}))?;
        let fusion=settings.get("RAG_HYBRID_FUSION","rrf");
        if !matches!(fusion,"rrf"|"dbsf") { return Err("FUSION_METHOD_INVALID".into()); }
        frozen["fusion"]=json!(fusion);
        if !embedding {return Ok((frozen,Value::Null,String::new(),false));}
        let execution=super::super::super::unwrap(crate::library::catalog(&context.database,"model_execution_snapshot",json!({"role":"embeddings"})))?;
        if execution.is_null(){return Err("EMBEDDING_MODEL_NOT_ASSIGNED".into());}
        if execution["revision"]["locality"]=="remote"{
            let scope=remote_scope.as_ref().ok_or("CLOUD_EMBEDDING_SCOPE_UNVERIFIED")?;
            super::super::super::egress::check(&context,scope)?;
        }
        let env=std::env::var_os("LES_ENV_PATH").map(PathBuf::from).unwrap_or_else(||context.state_root.join(".env"));
        let binding=crate::model_runtime::resolve(&execution,"embeddings",&env)?;
        if les_core::index_bootstrap::model_key(binding.revision["model_id"].as_str().unwrap_or(""))!=les_core::index_bootstrap::model_key(contract["embedding_model"].as_str().unwrap_or("")){
            return Err("EMBEDDING_INDEX_MODEL_MISMATCH".into());
        }
        let consent=["true","1","yes","on"].contains(&settings.get("LES_CLOUD_CONSENT","false").to_ascii_lowercase().as_str());
        if binding.endpoint.locality=="remote"&&!consent{return Err("CLOUD_CONSENT_REQUIRED".into());}
        let revision=binding.revision["revision_id"].clone();
        // Keep the query transform in this frozen request rather than global state.
        let prefix=query_text(&settings,"")?;
        Ok((frozen,revision,prefix,consent))
    }).await.map_err(|_|"INDEX_SETTINGS_INVALID")?
}
pub(in crate::chat) fn initial_budget(turn: &Prepared) -> Result<u64> {
    // This is only an IO ceiling. The shared model packer owns final admission
    // with the actual prompt, schemas and dialogue. A fixed 6000-char pre-cut
    // discarded continuation pages before that packer could consider them.
    let profile = &turn.connection.profile;
    Ok(profile["input_token_limit"]
        .as_u64()
        .ok_or("CHAT_CONTEXT_INVALID")?
        .saturating_sub(
            profile["generation_reserve_tokens"]
                .as_u64()
                .ok_or("CHAT_CONTEXT_INVALID")?,
        )
        .saturating_sub(
            profile["safety_reserve_tokens"]
                .as_u64()
                .ok_or("CHAT_CONTEXT_INVALID")?,
        )
        .saturating_mul(2)
        .clamp(1, 16000))
}
/// The coordinator and recovery use the same initial read policy as tools.
pub(in crate::chat) async fn initial(context: Arc<Context>, turn: &Prepared) -> Result<Value> {
    let chars = initial_budget(turn)?;
    let focus_pdf = turn.profile["mode"] == "search"
        && matches!(
            turn.request["retrieval_mode"].as_str().unwrap_or("pull"),
            "pull" | "hybrid"
        );
    let scope = SourceContext::from(turn);
    let question = turn.request["question"]
        .as_str()
        .ok_or("INDEX_QUERY_INVALID")?;
    let mut result = search_view(
        context.clone(),
        &scope,
        json!({"q":question,"max_chars":chars,"_pull_pdf_focus":focus_pdf}),
        ReadView::Prefetch,
    )
    .await?;
    // Large books have searchable catalog points. Use those points to choose
    // a book, then retrieve actual rows from that book before model admission.
    let selected = selected_scoped(&scope);
    let mut seen = std::collections::HashSet::new();
    let candidates = result["sources"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|source| {
            let file = source["doc_name"].as_str()?;
            if original_reader(file) != "read_excel_source" {
                return None;
            }
            let query = crate::chat::inspection::read_question(question, Some(file), &selected);
            (source["workbook_projection"] == true
                || (query != question && selected.contains(&source["doc_name"])))
            .then_some((source.clone(), query))
        })
        .filter(|(source, _)| seen.insert(source["doc_id"].clone()))
        .take(2)
        .collect::<Vec<_>>();
    for (source, query) in candidates {
        let budget = (chars / 3).clamp(1, 4000);
        let mut args = json!({"doc_id":source["doc_id"],"source_sha256":source["source_sha256"],
            "q":query,"limit":4,"max_chars":budget});
        super::workbook::addressed_range(query, &mut args);
        let rows = match super::workbook::read(context.clone(), &scope, &args).await {
            Ok(Some(read))
                if read["result"]["passages"]
                    .as_array()
                    .is_some_and(|p| !p.is_empty()) =>
            {
                read
            }
            Ok(_) => continue,
            Err(error) => {
                if let Some(failures) = result["result"]["read_failures"].as_array_mut() {
                    failures.push(json!({"code":error.code,"doc_id":source["doc_id"]}));
                }
                continue;
            }
        };
        let point = &source["qdrant_point_id"];
        if let Some(passages) = result["result"]["passages"].as_array_mut() {
            passages.retain(|p| p["source"]["doc_id"] != source["doc_id"]);
            for mut row in rows["result"]["passages"]
                .as_array()
                .into_iter()
                .flatten()
                .rev()
                .cloned()
            {
                row["source"]["qdrant_point_id"] = point.clone();
                passages.insert(0, row);
            }
            let count = passages.len();
            let sources = json!(passages.iter().map(|p| &p["source"]).collect::<Vec<_>>());
            result["sources"] = sources;
            result["result"]["included_fragments"] = json!(count);
        }
        result["result"]["coverage"] = json!("bounded");
    }
    // For deliberately separate file questions, place focused reading units
    // before broad page snippets. The latter remain available if the budget permits.
    if selected.len() > 1 {
        if let Some(passages) = result["result"]["passages"].as_array_mut() {
            passages.sort_by_key(|row| {
                let source = &row["source"];
                let named = crate::chat::inspection::read_question(
                    question,
                    source["doc_name"].as_str(),
                    &selected,
                ) != question;
                if source["evidence_kind"] == "physical_workbook_row"
                    || (named && source["pdf_excerpt_line"].is_u64())
                {
                    0
                } else if named && source["page"].is_u64() {
                    2
                } else {
                    1
                }
            });
            let sources = json!(passages.iter().map(|p| &p["source"]).collect::<Vec<_>>());
            result["sources"] = sources;
        }
    }
    Ok(result)
}
/// Folder answers use the same hybrid store with bounded expansion from indexed text only.
pub(in crate::chat) async fn indexed(context: Arc<Context>, turn: &Prepared) -> Result<Value> {
    let scope = SourceContext::from(turn);
    let workbook_names = indexed_workbooks::names(turn.request["question"].as_str().unwrap_or(""));
    let named = indexed_workbooks::named(context.clone(), &scope, &workbook_names).await?;
    let ranked = search_view(
        context.clone(),
        &scope,
        json!({"q":turn.request["question"],"max_chars":10000,"limit":10}),
        ReadView::Indexed,
    )
    .await;
    let ranked = ranked.map(|mut result| {
        indexed_workbooks::remove_unrequested_books(&mut result, &workbook_names);
        result
    });
    let mut result = match (ranked, named) {
        (Ok(mut result), Some(named)) => {
            indexed_workbooks::merge_named(&mut result, named);
            result
        }
        (Ok(result), None) => result,
        (Err(error), Some(mut named))
            if matches!(
                error.code.as_str(),
                "EMBEDDING_MODEL_NOT_ASSIGNED"
                    | "INDEX_NOT_CONFIGURED"
                    | "UPSTREAM_UNREACHABLE"
                    | "UPSTREAM_SERVICE_UNAVAILABLE"
            ) =>
        {
            named["result"]["selection_policy"]["dataset_search_error"] = json!(error.code);
            return Ok(named);
        }
        (Err(error), _) => return Err(error),
    };
    if result["result"]["selection_policy"]["named_workbooks"] != true {
        indexed_workbooks::append_related(context, &scope, &mut result).await;
    }
    Ok(result)
}

pub(in crate::chat) async fn search(
    context: Arc<Context>,
    turn: &SourceContext,
    args: Value,
) -> Result<Value> {
    super::validate_search_cursor(&args)?;
    let view = if super::context_snapshot(&args) {
        ReadView::Context
    } else {
        ReadView::Navigation
    };
    search_view(context, turn, args, view).await
}
fn focused_pdf_seeds(points: &[Value], limit: usize) -> Vec<Value> {
    let is_pdf = |point: &Value| super::pdf_focus::is_pdf(&point["payload"]);
    let ordinary = points.iter().filter(|p| !is_pdf(p)).count();
    let available_pdf = points.len() - ordinary;
    let mut pdf_left = available_pdf.min((limit / 2).max(limit.saturating_sub(ordinary)));
    let mut ordinary_left = limit - pdf_left;
    points
        .iter()
        .filter(|point| {
            let slots = if is_pdf(point) {
                &mut pdf_left
            } else {
                &mut ordinary_left
            };
            let fits = *slots > 0;
            *slots = slots.saturating_sub(1);
            fits
        })
        .cloned()
        .collect()
}

async fn search_view(
    context: Arc<Context>,
    turn: &SourceContext,
    args: Value,
    view: ReadView,
) -> Result<Value> {
    let indexed = view == ReadView::Indexed;
    let navigation = matches!(view, ReadView::Navigation | ReadView::Indexed);
    let control = trial::Control::requested(&args)?;
    let compact = super::packet::requested()? && super::context_snapshot(&args);
    let overview_requested = args["view"] == "overview";
    let overview = control == trial::Control::DocumentCoverage;
    if overview && !compact {
        return Err("OVERVIEW_COMPACT_PACKET_REQUIRED".into());
    }
    if compact && control == trial::Control::RrfWire {
        return Err("CONTEXT_EXPERIMENT_CONFLICT".into());
    }
    let started = std::time::Instant::now();
    let requested = args["dataset_ids"].as_array().cloned().unwrap_or_else(|| {
        turn.scope["resolved_dataset_ids"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    });
    let datasets = if let Some(id) = args["dataset_id"].as_str().filter(|s| !s.is_empty()) {
        vec![json!(id)]
    } else {
        requested
    };
    if datasets.is_empty() {
        return Err("CHAT_SCOPE_EMPTY".into());
    }
    for dataset in &datasets {
        scoped(turn, dataset)?;
    }
    let query = args["q"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.chars().count() <= 20000)
        .ok_or("INDEX_QUERY_INVALID")?;
    let spreadsheet_addresses = if view == ReadView::Prefetch {
        les_core::chat_request::sheet_rows(query)
    } else {
        Default::default()
    };
    let (datasets, pinned_file) = if args["doc_id"].as_str().is_some_and(|id| !id.is_empty()) {
        let doc = document(&context, &args).await?;
        scoped_document(turn, &doc)?;
        if !datasets.contains(&doc["dataset_id"]) {
            return Err("TOOL_SCOPE_VIOLATION".into());
        }
        (
            vec![doc["dataset_id"].clone()],
            Some(doc["file_name"].clone()),
        )
    } else {
        (datasets, None)
    };
    if args["view"] == "documents" {
        return super::catalog::search(context, turn, &args, &datasets, pinned_file).await;
    }
    let remote_scope = Some(turn.scope["resolved_dataset_ids"].clone());
    let cached = query_cache::load(context.clone(), query.to_owned()).await?;
    let (config, revision, prefix, allow_remote) =
        scoped_configuration(context.clone(), cached.is_none(), remote_scope).await?;
    let raw = if let Some(raw) = cached {
        raw
    } else {
        crate::embedding_inference::execute(context.clone(),&json!({"schema":"les.embedding-inference.v1","revision_id":revision,"inputs":[format!("{prefix}{query}")],
        "dimension":config["embedding"]["vector_size"].as_str().and_then(|s|s.parse::<u64>().ok()),"timeout_seconds":120,"allow_remote":allow_remote,"response_limit":1048576,"release_after":true})).await?
    };
    let embedding_ms = started.elapsed().as_millis();
    let end = raw
        .iter()
        .position(|c| *c == b'\n')
        .ok_or("UPSTREAM_EMBEDDING_RESPONSE_INVALID")?;
    let header: Value =
        serde_json::from_slice(&raw[..end]).map_err(|_| "UPSTREAM_EMBEDDING_RESPONSE_INVALID")?;
    let dimension = header["dimension"]
        .as_u64()
        .filter(|n| *n <= 65536)
        .ok_or("UPSTREAM_EMBEDDING_RESPONSE_INVALID")? as usize;
    let expected = config["embedding"]["vector_size"]
        .as_str()
        .and_then(|s| s.parse::<usize>().ok())
        .ok_or("INDEX_CONTRACT_MISMATCH")?;
    if header["count"] != 1 || dimension != expected || raw.len() - end - 1 != dimension * 8 {
        return Err("EMBEDDING_DIMENSION_MISMATCH".into());
    }
    let vector: Vec<_> = raw[end + 1..]
        .chunks_exact(8)
        .map(|b| f64::from_le_bytes(b.try_into().unwrap()))
        .collect();
    if vector.iter().any(|v| !v.is_finite()) {
        return Err("UPSTREAM_EMBEDDING_RESPONSE_INVALID".into());
    }
    let files = if let Some(file) = pinned_file {
        vec![file]
    } else if let Some(name) = args["doc_name"].as_str().filter(|s| !s.is_empty()) {
        vec![json!(name)]
    } else {
        selected_scoped(turn)
    };
    if turn.request["selected_sources_only"] == true {
        let selected = selected_scoped(turn);
        if !selected.is_empty() && files.iter().any(|v| !selected.contains(v)) {
            return Err("TOOL_SCOPE_VIOLATION".into());
        }
    }
    let policy = les_core::chat_profiles::retrieval_policy(&turn.profile);
    let limit = args["limit"]
        .as_u64()
        .unwrap_or(policy["model_evidence_k"].as_u64().unwrap_or(6))
        .clamp(1, 16) as usize;
    let offset = args["offset"].as_u64().unwrap_or(0) as usize;
    let candidate_limit = policy["retrieval_candidate_k"].as_u64().unwrap_or(64) as usize;
    if offset > candidate_limit {
        return Err("SOURCE_OFFSET_INVALID".into());
    }
    let store = context
        .index_store
        .as_ref()
        .ok_or("INDEX_STORAGE_UNAVAILABLE")?;
    let automatic_pdf = args["_pull_pdf_focus"] == true && focus_snapshot(view, &args);
    let pool_limit = if automatic_pdf {
        candidate_limit.max(128)
    } else {
        candidate_limit
    };
    let mut request = json!({"collection":config["collection"],"text":query,"vector":vector,"dense_name":config["vector_names"]["dense"],
        "limit":pool_limit,"rank_constant":policy["rrf_rank_constant"],"fusion":config["fusion"],"preserve_heads":!navigation,"filters":{"dataset_ids":datasets,"doc_filter":files},"hierarchy":navigation,"overview":overview});
    request["literal_limit"] = json!(match view {
        ReadView::Navigation => pool_limit.min(64),
        ReadView::Indexed => 4,
        _ => 0,
    });
    for attempt in 0..16 {
        let result: Result<Value> = async {
            let store_started = std::time::Instant::now();
            let result = store.hybrid_owned(&context, request.clone()).await?;
            let store_ms = store_started.elapsed().as_millis();
            pinned_revision(&args, &result["revision"])?;
            let raw_points = result["points"].as_array().ok_or("INDEX_READ_INVALID")?;
            control.snapshot("retrieval",query,raw_points);
            // Keep navigation in ranked order across pages, ensuring per-document diversity
            // across multi-file searches so one large document never starves other matching files.
            let ranked = reading_units(raw_points);
            let ranked = if indexed { spread_dwg_labels(ranked) } else { ranked };
            let doc_diversity = policy["document_diversity_k"]
                .as_u64()
                .unwrap_or(2)
                .clamp(1, 8) as usize;
            let ranked = if files.len() != 1 {
                let mut primary = Vec::with_capacity(ranked.len());
                let mut overflow = Vec::new();
                let mut per_doc: std::collections::HashMap<String, usize> =
                    std::collections::HashMap::new();
                for pt in ranked {
                    let key = json!([pt["payload"]["dataset_id"], pt["payload"]["file_name"]])
                        .to_string();
                    let count = per_doc.entry(key).or_insert(0);
                    if *count < doc_diversity {
                        *count += 1;
                        primary.push(pt);
                    } else {
                        overflow.push(pt);
                    }
                }
                primary.extend(overflow);
                primary
            } else {
                ranked
            };
            let pdf_focus = automatic_pdf && raw_points.iter().any(|p| super::pdf_focus::is_pdf(&p["payload"]));
            let navigation = navigation && !pdf_focus;
            let points: Vec<Value> = if pdf_focus {
                // A page can hold several unrelated search hits. Keep the
                // original PDF hit positions until after excerpt selection.
                focused_pdf_seeds(raw_points, candidate_limit.min(64))
            } else if navigation {
                ranked.iter().skip(offset).take(limit).cloned().collect()
            } else {
                // The model limit is not an I/O shortlist. Hydrate candidates
                // before context admission so a late hit has readable parents.
                ranked.iter().take(64).cloned().collect()
            };
            // These identities remain discoverable even when the corresponding
            // text did not fit. They are navigation, never admitted evidence.
            let mut candidates = Vec::new();
            let mut documents = std::collections::HashSet::new();
            // Discovery must describe the searched pool, not only the few hits
            // whose text was read. A relevant lower-ranked document is still
            // reachable through its registered ID without repeating retrieval.
            for point in if navigation { &points } else { raw_points } {
                let p = &point["payload"];
                if !documents.insert(json!([p["dataset_id"],p["file_name"]]).to_string()) { continue; }
                let doc = match document(&context, &json!({"dataset_id":p["dataset_id"],"file_name":p["file_name"]})).await {
                    Ok(doc) => doc,
                    Err(error) if error.code == "SOURCE_DOCUMENT_NOT_FOUND" => continue,
                    Err(error) => return Err(error),
                };
                scoped_document(turn, &doc)?;
                if p["source_sha256"].as_str().is_some_and(|hash| !hash.is_empty() && doc["file_hash"] != hash) {
                    // Selected text was checked by passages(). An unread stale
                    // catalog card cannot invalidate otherwise verified evidence.
                    continue;
                }
                candidates.push(json!({"doc_id":doc["id"],"dataset_id":doc["dataset_id"],
                    "title":les_core::context_selection::catalog_title(doc["file_name"].as_str().unwrap_or("")),
                    "path":doc["file_name"],
                    "file_name":doc["file_name"].as_str().unwrap_or("").rsplit(['/', '\\']).next().unwrap_or(""),
                    "source_sha256":doc["file_hash"],"page":p.get("source_page").filter(|v|!v.is_null()).unwrap_or(&p["page"]),
                    "evidence_admissible":false}));
                if candidates.len() >= 64 { break; }
            }
            let max_chars=args["max_chars"].as_u64().or_else(||args["_context_budget_chars"].as_u64()).unwrap_or(3000).clamp(1,16000) as usize;
            let context_budget = if navigation && !indexed {
                Some(
                    args["_context_budget_chars"]
                        .as_u64()
                        .map(|n| n as usize)
                        .unwrap_or(14000)
                        .min(14000),
                )
            } else {
                None
            };
            let point_count = points.len();
            let addressed = addressed_rows::read(
                &context, store, config["collection"].as_str().ok_or("INDEX_COLLECTION_MISMATCH")?,
                &datasets, &files, &spreadsheet_addresses,
            ).await?;
            let view = if pdf_focus && view == ReadView::Navigation { ReadView::Context } else { view };
            let mut reply=passages(&context,turn,&config["collection"],points,result["revision"].clone(),max_chars,"search_sources",context_budget,ReadMode{view,control,query,addressed,pdf_focus}).await?;
            let compact = compact || (pdf_focus && view != ReadView::Prefetch);
            eprintln!("{}", json!({"event":"source_search_timing","embedding_ms":embedding_ms,
                "store_ms":store_ms,"reading_and_catalog_ms":store_started.elapsed().as_millis().saturating_sub(store_ms),
                "total_ms":started.elapsed().as_millis(),"navigation":navigation}));
            reply["result"]["candidate_documents"] = json!(candidates);
            let total = ranked.len();
            reply["result"]["selection_policy"] = json!({"schema":"les.context-selection.v1","seed_limit":if navigation{limit}else{64},"per_document_seed_limit":Value::Null,"raw_candidates":raw_points.len(),"eligible_candidates":total,"hydrated_candidates":point_count,"navigation_requested":navigation});
            if overview {
                reply["result"]["selection_policy"]["per_document_seed_limit"]=json!(2);
                reply["result"]["selection_policy"]["fusion_unit"]=json!("document");
            }
            // Diagnostics belong to the initial request receipt, never to the
            // model's repeated search-tool exchanges or their result budget.
            if !navigation {
                reply["result"]["fusion"] = result["fusion"].clone();
                reply["result"]["fusion_trace"] = json!(raw_points.iter().map(|p|json!({"id":p["id"],"score":p["score"],"provenance":p["retrieval_fusion"]})).collect::<Vec<_>>());
            }
            let next = offset + point_count;
            reply["result"]["offset"] = json!(offset);
            reply["result"]["total_candidates"] = json!(total);
            reply["result"]["next_offset"] = if navigation && next < total { json!(next) } else { Value::Null };
            let mut seen=std::collections::HashSet::new();
            reply["result"]["navigation_hints"]=json!(result["hierarchy_candidates"].as_array().into_iter().flatten()
                .filter(|p|seen.insert(json!([p["payload"]["dataset_id"],p["payload"]["file_name"],p["payload"]["parent_id"]]).to_string()))
                .take(2).map(|p|json!({"dataset_id":p["payload"]["dataset_id"],"doc_name":p["payload"]["file_name"],
                    "parent_id":p["payload"]["parent_id"],"evidence_admissible":false})).collect::<Vec<_>>());
            // Public tool replies have a wire limit. Internal prefetch must
            // retain its complete candidate catalog and fitting page units:
            // the model packer, not an MCP envelope, owns their admission.
            if overview_requested && control == trial::Control::Off {
                reply["result"]["overview"] = json!({"status":"context_fallback","complete_corpus":false});
            }
            if overview {
                reply["result"]["overview"] = json!({"schema":"les.overview-coverage.v2",
                    "discovery":"native-document-rrf","fusion_unit":"document","per_channel_document_limit":2,
                    "complete_corpus":false,"scope_datasets":datasets.len()});
                envelope::fit_overview_context(&mut reply,max_chars)?;
                if reply["result"]["ready_evidence"]["schema"]=="les.ready-evidence.v1" {
                    super::verification::physical(context.clone(), &reply["sources"]).await?;
                }
            } else if compact {
                envelope::fit_context(&mut reply,max_chars,true)?;
            } else if control==trial::Control::RrfWire {
                envelope::fit_ranked_context(&mut reply,max_chars)?;
            } else if args["view"] == "context" || overview_requested {
                envelope::fit_context(&mut reply,max_chars,false)?;
            } else if navigation && !indexed {
                fit_envelope_budget(&mut reply, 22500, 240)?;
            }
            control.reply(query,&reply);
            if compact { reply = super::packet::encode(&reply)?; }
            if navigation && !indexed {
                Page::new(offset, total).apply(&mut reply, "total_candidates")?;
                if args["_pull_pdf_focus"] == true && args["view"] == "passages" && offset == 0 {
                    let pdf: Vec<_> = raw_points.iter()
                        .filter(|point| super::pdf_focus::is_pdf(&point["payload"]))
                        .take(32).cloned().collect();
                    if !pdf.is_empty() {
                        match passages(&context, turn, &config["collection"], pdf, result["revision"].clone(),
                            max_chars, "search_sources", None, ReadMode {view: ReadView::Context, query,
                                pdf_focus: true, ..ReadMode::default()}).await.and_then(|mut evidence| {
                            bound_pdf_excerpts(&mut evidence, max_chars)?;
                            evidence["result"]["pull_search"] = json!(true);
                            Ok(evidence)
                        }) {
                            Ok(evidence) => reply["_pull_evidence"] = evidence,
                            Err(error) => eprintln!("{}", json!({"event":"pull_pdf_evidence_unavailable","code":error.code})),
                        }
                    }
                }
            }
            if args["_pull_pdf_focus"] == true && offset == 0 && !overview_requested {
                // Read matching descendants in shortlisted books even if the
                // index returned only the group heading or neighbouring rows.
                let groups = super::workbook::group_evidence(
                    context.clone(), turn, query,
                    reply["result"]["candidate_documents"].as_array().map(Vec::as_slice).unwrap_or_default(),
                    max_chars,
                ).await;
                if groups.is_object() {
                    reply["_pull_workbook_evidence"] = groups;
                }
            }
            Ok(reply)
        }
        .await;
        match result {
            Err(code)
                if attempt < 15
                    && matches!(
                        code.code.as_str(),
                        "INDEX_UPDATE_BUSY"
                            | "INDEX_RECOVERY_REQUIRED"
                            | "INDEX_CHANGED_DURING_SEARCH"
                            | "INDEX_SPARSE_STALE"
                            | "INDEX_RECOVERING"
                    ) =>
            {
                if attempt == 0 {
                    eprintln!(
                        "{}",
                        json!({"event":"search_waiting_for_publication","reason":code.code})
                    );
                }
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
            _ => return result,
        }
    }
    unreachable!()
}

fn focus_snapshot(view: ReadView, args: &Value) -> bool {
    args["offset"].is_null()
        && args["index_revision"].is_null()
        && (matches!(view, ReadView::Prefetch)
            || args["view"].is_null()
            || args["view"] == "context")
}

#[cfg(test)]
#[test]
fn pull_pdf_context_never_overrides_passage_pagination() {
    for offset in [Value::Null, json!(0), json!(2)] {
        assert!(!focus_snapshot(
            ReadView::Navigation,
            &json!({"view":"passages","offset":offset})
        ));
    }
    assert!(focus_snapshot(
        ReadView::Context,
        &json!({"view":"context"})
    ));
    assert!(focus_snapshot(ReadView::Navigation, &json!({})));
    assert!(!focus_snapshot(ReadView::Navigation, &json!({"offset":0})));
}

#[cfg(test)]
mod selection_tests {
    use super::*;
    #[test]
    fn repeated_dwg_label_keeps_its_handle_and_follows_distinct_labels() {
        let label = |id: &str, sheet: &str, text: &str| {
            json!({"id":id,"payload":{
                "dataset_id":"d","file_name":"plan.dwg","source_sha256":"r",
                "model_locator":{"reader":{"format":"dwg"},"section":"elements",
                                 "native_id":id,"drawing_sheet":{"handle":sheet}},
                "text":format!("ID: {id}; раздел: elements; категория: MTEXT\nproperties / layer: Room labels\nproperties / text: {text}\nvalue_semantics: saved_dwg")
            }})
        };
        let first = label("a", "layout", "Room schedule");
        let repeat = label("b", "layout", "Room schedule");
        let distinct = label("c", "layout", "Corridor");
        let other_sheet = label("d", "other", "Room schedule");
        assert_eq!(
            spread_dwg_labels(vec![
                first.clone(),
                repeat.clone(),
                distinct.clone(),
                other_sheet.clone()
            ]),
            vec![first, distinct, other_sheet, repeat]
        );
    }

    #[test]
    fn projected_page_duplicates_do_not_spend_the_other_page_slot() {
        let mut first = point(1, "a", "source.pdf", "r1");
        first["payload"]["page"] = json!(1);
        first["payload"]["pdf_page_view_schema"] = json!("les.pdf-page-view.v1");
        first["payload"]["pdf_page_view"] = json!("Complete first page");
        let mut tail = point(2, "a", "source.pdf", "r1");
        tail["payload"]["page"] = json!(1);
        let mut later = point(3, "a", "source.pdf", "r1");
        later["payload"]["page"] = json!(3);
        let rows = vec![tail.clone(), first.clone(), later.clone()];
        let units = reading_units(&rows);
        assert_eq!(units, vec![tail.clone(), later.clone()]);
        assert_eq!(rows.len(), 3);
        // Unprojected text must retain its continuation chunks.
        first["payload"]
            .as_object_mut()
            .unwrap()
            .remove("pdf_page_view_schema");
        assert_eq!(
            reading_units(&[tail.clone(), first.clone(), later.clone()]),
            vec![tail, first, later]
        );
    }
    #[test]
    fn distinct_facts_on_one_projected_page_survive_an_exact_duplicate() {
        let mut a = point(7, "a", "sample.pdf", "rev");
        a["payload"]["page"] = json!(1);
        a["payload"]["pdf_page_view_schema"] = json!("les.pdf-page-view.v1");
        a["payload"]["pdf_page_view"] = json!("Pressure and temperature");
        a["payload"]["text"] = json!("Pressure 29 Pa");
        let mut b = a.clone();
        b["id"] = json!(8);
        b["payload"]["text"] = json!("Temperature 17 C");
        let mut duplicate = a.clone();
        duplicate["id"] = json!(9);
        assert_eq!(
            reading_units(&[a.clone(), duplicate, b.clone()]),
            vec![a, b]
        );
    }

    fn point(id: usize, dataset: &str, path: &str, revision: &str) -> Value {
        json!({"id":id,"payload":{"dataset_id":dataset,"file_name":path,"source_sha256":revision}})
    }
    #[test]
    fn envelope_budget_guard_bounds_oversized_passages_and_candidates_within_24k_256() {
        let long_path = format!(
            "{}Спецификация_оборудования.pdf",
            "Раздел_ПД_Подраздел/".repeat(12)
        );
        let mut passages = Vec::new();
        let mut sources = Vec::new();
        for i in 0..16 {
            let source = json!({
                "doc_id": "doc-0",
                "dataset_id": "ds-1",
                "doc_name": long_path,
                "source_sha256": "a".repeat(64),
                "page": i + 1,
                "source_page": i + 1,
                "locator": {"source_sha256": "a".repeat(64), "source_page": i + 1},
                "url": format!("/api/documents/by-id/doc-0/raw?source_sha256={}#page={}", "a".repeat(64), i + 1),
                "qdrant_point_id": format!("pt-{i}"),
                "parent_id": format!("parent-{i}"),
                "source_ref": format!("{long_path}#page={}", i + 1),
                "context_unit": "document:doc-0:aaaa",
                "document_fragment_count": 16,
                "context_origin": "document"
            });
            sources.push(source.clone());
            passages.push(json!({
                "text": format!(
                    "{}ЗАПРЕЩАЕТСЯ эксплуатация блока #{i} без заземления.",
                    "Позиция спецификации и технические характеристики оборудования. ".repeat(18)
                ),
                "source": source,
                "chunk_ord": i,
                "source_ref": format!("{long_path}#page={}", i + 1)
            }));
        }
        let mut reply = envelope(
            "search_sources",
            "indexed_sections",
            json!({
                "passages": passages,
                "index_revision": "rev-1",
                "read_receipt": {
                    "schema": "les.indexed-read.v1",
                    "index_revision": "rev-1",
                    "point_ids": (0..16).map(|i| json!(format!("pt-{i}"))).collect::<Vec<_>>()
                },
                "candidate_documents": (0..64).map(|i| json!({
                    "doc_id": format!("cand-{i}"),
                    "dataset_id": "ds-1",
                    "path": long_path,
                    "file_name": "Спецификация_оборудования.pdf",
                    "source_sha256": "a".repeat(64),
                    "page": i + 1,
                    "evidence_admissible": false
                })).collect::<Vec<_>>(),
                "coverage": "complete",
                "total_fragments": 16,
                "included_fragments": 16
            }),
            sources,
        );
        assert!(canonical_chars(&reply) > 24000);
        fit_envelope_budget(&mut reply, 22500, 240).unwrap();
        assert!(canonical_chars(&reply) <= 22500);
        assert!(json_item_count(&reply) <= 240);
        assert_eq!(reply["result"]["coverage"], "bounded");
        Page::new(0, 16)
            .apply(&mut reply, "total_fragments")
            .unwrap();
        let kept = reply["result"]["passages"].as_array().unwrap();
        assert!(!kept.is_empty() && kept.len() < 16);
        assert_eq!(reply["result"]["offset"], 0);
        assert_eq!(reply["result"]["next_offset"], kept.len());
        for (i, p) in kept.iter().enumerate() {
            let text = p["text"].as_str().unwrap();
            assert!(
                text.ends_with(&format!(
                    "ЗАПРЕЩАЕТСЯ эксплуатация блока #{i} без заземления."
                )),
                "passage #{i} was truncated mid-text"
            );
            assert!(p["source"].get("context_unit").is_none());
            assert!(p["source"].get("document_fragment_count").is_none());
            assert!(p["source"].get("context_origin").is_none());
        }
        for s in reply["sources"].as_array().unwrap() {
            assert!(s.get("context_unit").is_none());
            assert!(s.get("document_fragment_count").is_none());
            assert!(s.get("context_origin").is_none());
        }
        assert_eq!(kept.len(), reply["sources"].as_array().unwrap().len());
        assert_eq!(
            kept.len(),
            reply["result"]["read_receipt"]["point_ids"]
                .as_array()
                .unwrap()
                .len()
        );
    }

    #[test]
    fn envelope_budget_never_truncates_single_passage_mid_text_and_rejects_unfitting_single_block()
    {
        let source = json!({
            "doc_id": "doc-0",
            "dataset_id": "ds-1",
            "doc_name": "Регламент.pdf",
            "source_sha256": "a".repeat(64),
            "page": 1,
            "source_page": 1,
            "locator": {"source_sha256": "a".repeat(64), "source_page": 1},
            "url": "/api/documents/by-id/doc-0/raw",
            "qdrant_point_id": "pt-0",
            "parent_id": "parent-0",
            "source_ref": "Регламент.pdf#page=1",
            "context_unit": "document:doc-0:aaaa",
            "document_fragment_count": 1,
            "context_origin": "document"
        });
        let full_text = format!(
            "{}ЗАПРЕЩАЕТСЯ подача напряжения при открытых дверцах шкафа.",
            "Технические условия эксплуатации. ".repeat(120)
        );
        let mut reply = envelope(
            "read_source",
            "indexed_sections",
            json!({
                "passages": [{
                    "text": full_text,
                    "source": source,
                    "chunk_ord": 0,
                    "source_ref": "Регламент.pdf#page=1"
                }],
                "index_revision": "rev-1",
                "read_receipt": {
                    "schema": "les.indexed-read.v1",
                    "index_revision": "rev-1",
                    "point_ids": ["pt-0"]
                },
                "coverage": "complete",
                "total_fragments": 1,
                "included_fragments": 1
            }),
            vec![source],
        );
        // When the single block fits in the envelope budget, its ending prohibition and
        // complete-document marker are preserved verbatim.
        fit_envelope_budget(&mut reply, 22500, 240).unwrap();
        assert_eq!(reply["result"]["passages"][0]["text"], full_text);
        assert_eq!(
            reply["result"]["passages"][0]["source"]["context_unit"],
            "document:doc-0:aaaa"
        );
        // When the budget is smaller than the single indivisible block, it is never cut mid-text.
        let err = fit_envelope_budget(&mut reply, 1500, 240).unwrap_err();
        assert_eq!(err.code, "CONTEXT_REQUIRED_SECTION_OVERFLOW");
        assert!(reply["result"]["passages"].as_array().unwrap().is_empty());
        assert!(reply["sources"].as_array().unwrap().is_empty());
    }
}
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum ReadView {
    #[default]
    Context,
    Navigation,
    Indexed,
    Prefetch,
}

#[derive(Default)]
struct ReadMode<'a> {
    view: ReadView,
    control: trial::Control,
    query: &'a str,
    addressed: Vec<Value>,
    pdf_focus: bool,
}

fn spread_dwg_labels(points: Vec<Value>) -> Vec<Value> {
    let mut seen = std::collections::HashSet::new();
    let (mut first, repeated): (Vec<_>, Vec<_>) = points.into_iter().partition(|point| {
        let p = &point["payload"];
        let locator = &p["model_locator"];
        if locator["reader"]["format"] != "dwg" || locator["section"] != "elements" {
            return true;
        }
        let Some(sheet) = locator["drawing_sheet"]["handle"].as_str() else {
            return true;
        };
        let Some((properties, text)) = p["text"]
            .as_str()
            .and_then(|card| card.split_once("\nproperties / text: "))
        else {
            return true;
        };
        if !properties.lines().any(|line| {
            line.ends_with("; раздел: elements; категория: MTEXT")
                || line.ends_with("; раздел: elements; категория: TEXT")
        }) {
            return true;
        }
        let Some(text) = text.trim_end().strip_suffix("\nvalue_semantics: saved_dwg") else {
            return true;
        };
        let layer = properties
            .lines()
            .find_map(|line| line.strip_prefix("properties / layer: "));
        seen.insert(
            json!([
                p["dataset_id"],
                p["file_name"],
                p["source_sha256"],
                sheet,
                layer,
                text
            ])
            .to_string(),
        )
    });
    // Duplicate labels are still addressable, but they follow distinct labels
    // in the small model window. Each point keeps its own handle and locator.
    first.extend(repeated);
    first
}

fn indexed_neighbors(mut points: Vec<Value>, hydrated: &Value) -> Vec<Value> {
    let mut seen: std::collections::HashSet<_> = points.iter().map(|p| p["id"].clone()).collect();
    let mut neighbours = Vec::new();
    for anchor in points.iter().take(6) {
        let p = &anchor["payload"];
        let Some(ordinal) = p["chunk_ord"].as_u64() else {
            continue;
        };
        for point in hydrated["sections"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|section| section["points"].as_array().into_iter().flatten())
        {
            let candidate = &point["payload"];
            let Some(other) = candidate["chunk_ord"].as_u64() else {
                continue;
            };
            if ordinal.abs_diff(other) > 1
                || [
                    "dataset_id",
                    "file_name",
                    "parent_id",
                    "source_sha256",
                    "page",
                    "source_page",
                    "sheet_name",
                ]
                .iter()
                .any(|field| p[*field] != candidate[*field])
                || !seen.insert(point["id"].clone())
            {
                continue;
            }
            neighbours.push(point.clone());
        }
    }
    // Append neighbors AFTER direct hits so neighbor expansion only uses remaining
    // budget and never evicts a lower-ranked direct hit (e.g. 7th hit).
    points.extend(neighbours);
    points
}

async fn passages(
    context: &Context,
    turn: &SourceContext,
    collection: &Value,
    points: Vec<Value>,
    revision: Value,
    max_chars: usize,
    name: &str,
    context_budget: Option<usize>,
    mode: ReadMode<'_>,
) -> Result<Value> {
    let ReadMode {
        view,
        control,
        query,
        addressed,
        pdf_focus,
    } = mode;
    let indexed = view == ReadView::Indexed;
    let paginated = matches!(view, ReadView::Navigation | ReadView::Indexed);
    let model_pack = view == ReadView::Prefetch;
    let expand_document = !paginated;
    let store = context
        .index_store
        .as_ref()
        .ok_or("INDEX_STORAGE_UNAVAILABLE")?;
    let mut seeds = Vec::new();
    let mut scopes = Vec::new();
    for point in &points {
        let mut seed = point["payload"].clone();
        scoped(turn, &seed["dataset_id"])?;
        seed["id"] = json!(point["id"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| point["id"].to_string()));
        let scope = json!({"dataset_id":seed["dataset_id"],"file_name":seed["file_name"],"parent_id":seed["parent_id"]});
        if seed["parent_id"].as_str().is_some_and(|v| !v.is_empty())
            && !scopes.contains(&scope)
            && scopes.len() < 64
        {
            scopes.push(scope);
        }
        seeds.push(seed);
    }
    if points.is_empty() && addressed.is_empty() {
        return Ok(envelope(
            name,
            "hybrid_search",
            json!({"passages":[],"coverage":"no_matches","index_revision":revision}),
            vec![],
        ));
    }
    let stage = std::time::Instant::now();
    let hydrated = if seeds.is_empty() {
        Value::Null
    } else {
        crate::index_store::sections::read(
            context,
            store,
            &json!({"collection":collection,"revision":revision,"seeds":seeds,"scopes":scopes,
                "document_budget_chars":if expand_document{Some(max_chars)}else{None}}),
        )
        .await?
    };
    let sections_ms = stage.elapsed().as_millis();
    let mut hydrated = hydrated;
    let mut related = if expand_document || indexed {
        rvt_records::read(
            context,
            store,
            collection.as_str().ok_or("INDEX_COLLECTION_MISMATCH")?,
            &revision,
            &points,
            query,
        )
        .await?
    } else {
        Vec::new()
    };
    related.sort_by_key(|point| point["payload"]["retrieval_source_rank"].as_u64());
    if expand_document && !related.is_empty() {
        hydrated["sections"]
            .as_array_mut()
            .ok_or("INDEX_READ_INVALID")?
            .push(json!({"points":related}));
    }
    let (points, hydrated) = if expand_document {
        let (points, hydrated) = views::project_with_pdf_hits(points, hydrated, pdf_focus)?;
        tokio::task::spawn_blocking(move || packing::read_plan(&points, hydrated))
            .await
            .map_err(|_| "SOURCE_READ_FAILED")??
    } else {
        (points, hydrated)
    };
    let plan_ms = stage.elapsed().as_millis().saturating_sub(sections_ms);
    control.snapshot("read_plan", query, &points);
    let word_started = std::time::Instant::now();
    let (points, hydrated) = if expand_document {
        super::word::hydrate(
            context,
            turn,
            collection.as_str().ok_or("INDEX_COLLECTION_MISMATCH")?,
            points,
            hydrated,
            max_chars,
        )
        .await?
    } else {
        (points, hydrated)
    };
    let word_ms = word_started.elapsed().as_millis();
    let pdf_started = std::time::Instant::now();
    let (points, hydrated) = if expand_document {
        physical::hydrate(context, turn, points, hydrated).await?
    } else {
        (points, hydrated)
    };
    let pdf_ms = pdf_started.elapsed().as_millis();
    let packing_started = std::time::Instant::now();
    let (mut points, mut hydrated) = if indexed {
        let mut points = indexed_neighbors(points, &hydrated);
        let insertion = points.len().min(1);
        points.splice(insertion..insertion, related.drain(..related.len().min(4)));
        (points, hydrated)
    } else {
        views::project_with_pdf_hits(points, hydrated, pdf_focus)?
    };
    if pdf_focus {
        points = super::pdf_focus::index_excerpts(points, query, &selected_scoped(turn))?;
        // Focused PDF hits already carry their reading text. Broad parent
        // expansion would add the same page again as an unfiltered block.
        for group in ["sections", "documents"] {
            for section in hydrated[group].as_array_mut().into_iter().flatten() {
                if let Some(rows) = section["points"].as_array_mut() {
                    rows.retain(|p| !super::pdf_focus::is_pdf(&p["payload"]));
                }
            }
        }
    }
    let addressed_extra = if addressed.is_empty() {
        0
    } else {
        let ranked_ids: std::collections::HashSet<_> = points
            .iter()
            .chain(["sections", "documents"].into_iter().flat_map(|key| {
                hydrated[key]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .flat_map(|group| group["points"].as_array().into_iter().flatten())
            }))
            .map(|p| &p["id"])
            .collect();
        addressed
            .iter()
            .filter(|p| !ranked_ids.contains(&p["id"]))
            .count()
    };
    let (mut selected, total) = if paginated {
        (
            packing::prefix(&points, max_chars, context_budget),
            points.len(),
        )
    } else {
        let candidates = points.clone();
        let sections = hydrated["sections"].clone();
        let documents = hydrated["documents"].clone();
        let query = query.to_owned();
        tokio::task::spawn_blocking(move || {
            packing::controlled_query(
                &candidates,
                &sections,
                &documents,
                max_chars,
                &query,
                control,
                model_pack,
            )
        })
        .await
        .map_err(|_| "SOURCE_READ_FAILED")??
    };
    if view == ReadView::Context && !related.is_empty() {
        // Keep a matching type/instance record beside its search hit before
        // the public tool's wire limit trims the remaining candidates.
        related.truncate(2);
        selected.retain(|point| !related.iter().any(|record| record["id"] == point["id"]));
        let insertion = selected.len().min(1);
        selected.splice(insertion..insertion, related);
        selected = packing::prefix(&selected, max_chars, context_budget);
    }
    let addressed_row_count = addressed.len();
    let selected = addressed_rows::prioritize(addressed, selected);
    let total = total + addressed_extra;
    eprintln!(
        "{}",
        json!({"event":"source_context_timing","sections_ms":sections_ms,"plan_ms":plan_ms,
        "word_ms":word_ms,"pdf_ms":pdf_ms,"packing_ms":packing_started.elapsed().as_millis()})
    );
    let all_visuals_read = selected.iter().all(|p| visuals_complete(&p["payload"]));
    let selected_ids: std::collections::HashSet<_> =
        selected.iter().map(|p| p["id"].to_string()).collect();
    let mut output = Vec::new();
    let mut sources = Vec::new();
    let mut catalog = trial::Documents::default();
    for point in selected {
        let p = &point["payload"];
        let text = p["text"].as_str().unwrap_or("");
        if indexed && (p["type"] == "table_navigation_projection" || text.trim().is_empty()) {
            continue;
        }
        let doc = catalog
            .get(
                context,
                turn,
                json!({"dataset_id":p["dataset_id"],"file_name":p["file_name"]}),
            )
            .await?;
        scoped_document(turn, &doc)?;
        if p["source_sha256"]
            .as_str()
            .is_some_and(|h| !h.is_empty() && doc["file_hash"] != h)
        {
            return Err("INDEX_CHANGED_DURING_SEARCH".into());
        }
        let page = p
            .get("source_page")
            .filter(|v| !v.is_null())
            .unwrap_or(&p["page"])
            .clone();
        let mut source = reference(&doc, page);
        if p["type"] == "table_navigation_projection" {
            source["evidence_admissible"] = json!(false);
            source["read_required"] = json!("read_excel_source");
            source["workbook_projection"] = json!(true);
        }
        if p["table_projection_warning"].is_string() {
            source["table_projection_warning"] = p["table_projection_warning"].clone();
        }
        if p["project_data"].is_object() {
            source["project_data"] = p["project_data"].clone();
        }
        if p["model_locator"].is_object() {
            source["model_locator"] = p["model_locator"].clone();
            source["evidence_kind"] = json!("engineering_snapshot");
        }
        if hydrated["read_failures"]
            .as_array()
            .is_some_and(|v| !v.is_empty())
        {
            source["retrieval_incomplete"] = json!(true);
        }
        if p["physical_pdf_read"].is_object() {
            let structured = p["physical_pdf_read"]["selection"] == "structured_page_unit";
            source["evidence_kind"] = json!(if structured {
                "physical_pdf_unit"
            } else {
                "physical_pdf_page"
            });
            source["page_text_complete"] =
                json!(!structured && p["physical_pdf_read"]["complete"] == true);
            for field in [
                "ocr",
                "ocr_engine",
                "ocr_dpi",
                "ocr_numbers_verified",
                "view_sha256",
                "extractor",
                "offset",
                "next_offset",
            ] {
                source[field] = p["physical_pdf_read"][field].clone();
            }
            if structured {
                for field in [
                    "ordinal",
                    "start_byte",
                    "end_byte",
                    "reading_unit_schema",
                    "reading_unit_sha256",
                    "read_offset",
                ] {
                    source[field] = p["physical_pdf_read"][field].clone();
                }
            }
            source["table_projection_warning"] = crate::document_parser::read_projection_warning(
                &p["table_projection_warning"],
                &p["physical_pdf_read"],
            );
        }
        if p["ocr"] == true
            && doc["file_name"]
                .as_str()
                .is_some_and(|s| s.to_ascii_lowercase().ends_with(".pdf"))
            && !p["physical_pdf_read"].is_object()
        {
            source["evidence_admissible"] = json!(false);
            source["read_required"] = json!("read_pdf_source");
        }
        if p["source_read_required"] == true
            && p["word_physical"] != true
            && !p["physical_pdf_read"].is_object()
        {
            source["evidence_admissible"] = json!(false);
            source["read_required"] =
                json!(original_reader(doc["file_name"].as_str().unwrap_or("")));
        }
        if super::word::supports(&doc) {
            if p["reading_representation"] != "word_structure" {
                // Legacy overlapping fragments remain discovery locators only.
                // Read the registered original through the same read_source
                // available to chat, MCP and CLI before treating it as proof.
                source["evidence_admissible"] = json!(false);
                source["read_required"] = json!("read_source");
            } else {
                for field in [
                    "ordinal",
                    "table_id",
                    "row_start",
                    "row_end",
                    "start_byte",
                    "end_byte",
                ] {
                    source[field] = p[field].clone();
                }
                if p["word_physical"] == true {
                    source["evidence_kind"] = json!("physical_word_section");
                    source["view_sha256"] = p["word_snapshot_sha256"].clone();
                    source["read_offset"] = p["word_read_offset"].clone();
                    if p["reading_origin"] == "published_canonical_unit" {
                        source["reading_origin"] = p["reading_origin"].clone();
                        source["read_offset"] = p["word_read_offset"].clone();
                    }
                }
            }
        }
        if p["ocr"] == true {
            source["ocr"] = json!(true);
        }
        for field in ["visual_content", "unread_visual_count", "visual_coverage"] {
            if !p[field].is_null() {
                source[field] = p[field].clone();
            }
        }
        if p["visual_content"] == true {
            source["parts_url"] = json!(format!(
                "/api/documents/by-id/{}/parts?source_sha256={}",
                doc["id"].as_str().unwrap_or(""),
                doc["file_hash"].as_str().unwrap_or("")
            ));
        }
        for field in ["sheet_name", "row", "source_ref"] {
            if !p[field].is_null() {
                source[field] = p[field].clone();
            }
        }
        source["qdrant_point_id"] = p.get("retrieval_anchor_id").unwrap_or(&point["id"]).clone();
        source["parent_id"] = p["parent_id"].clone();
        for field in ["section_heading", "parent_heading"] {
            if p[field].is_string() {
                source[field] = p[field].clone();
            }
        }
        let mut equivalents = Vec::new();
        for alias in p["equivalent_points"].as_array().into_iter().flatten() {
            let a = &alias["source"];
            let origin = catalog
                .get(
                    context,
                    turn,
                    json!({"dataset_id":a["dataset_id"],"file_name":a["file_name"]}),
                )
                .await?;
            scoped_document(turn, &origin)?;
            if origin["file_hash"] != a["source_sha256"] {
                return Err("INDEX_CHANGED_DURING_SEARCH".into());
            }
            let page = a
                .get("source_page")
                .filter(|v| !v.is_null())
                .unwrap_or(&a["page"])
                .clone();
            let mut origin = reference(&origin, page);
            origin["qdrant_point_id"] = a
                .get("qdrant_point_id")
                .unwrap_or(&alias["unit_id"])
                .clone();
            equivalents.push(origin);
        }
        if !equivalents.is_empty() {
            source["equivalent_sources"] = json!(equivalents);
        }
        if p["reading_representation"].is_string() {
            source["reading_representation"] = p["reading_representation"].clone();
        }
        if p["verified_cells"] == true {
            source["verified_cells"] = json!(true);
        }
        if p["pdf_excerpt_line"].is_u64() {
            source["pdf_excerpt_line"] = p["pdf_excerpt_line"].clone();
            source["reading_unit_sha256"] = p["reading_unit_sha256"].clone();
            if p["pdf_quantity_columns"].is_object() {
                source["pdf_quantity_columns"] = p["pdf_quantity_columns"].clone();
            }
            if source["evidence_kind"].is_null()
                && source["verified_cells"] == true
                && source["reading_representation"] == "pdf_excerpt"
            {
                source["evidence_kind"] = json!("indexed_pdf_row");
            }
        }
        if let Some(document) = hydrated["documents"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|d| {
                point["prefer_fragments"] != true
                    && d["points"]
                        .as_array()
                        .is_some_and(|rows| rows.iter().any(|r| r["id"] == point["id"]))
            })
        {
            let rows = document["points"].as_array().unwrap();
            // Complete documents with distinct query matches may fit whole.
            // Documents matching the same query terms compete by fragment.
            if visuals_complete(p)
                && document["read_plan_original_units"]
                    .as_u64()
                    .unwrap_or(rows.len() as u64)
                    == rows.len() as u64
                && rows
                    .iter()
                    .all(|r| selected_ids.contains(&r["id"].to_string()))
            {
                source["context_unit"] = json!(format!(
                    "document:{}:{}",
                    doc["id"].as_str().unwrap_or(""),
                    doc["file_hash"].as_str().unwrap_or("")
                ));
                source["document_fragment_count"] = json!(rows.len());
                source["context_origin"] = json!("document");
            }
        }
        if indexed {
            // This proves the stored excerpt and locator for this revision. It
            // does not claim a physical read or verification of OCR numbers.
            source["evidence_admissible"] = json!(true);
            source["evidence_kind"] = json!("indexed_chunk");
            if source["sheet_name"].is_string() && source["row"].is_u64() {
                source["locator"]["sheet"] = source["sheet_name"].clone();
                source["locator"]["row"] = source["row"].clone();
            }
            source.as_object_mut().unwrap().remove("read_required");
        }
        sources.push(source.clone());
        output.push(json!({"text":text,"canonical":p["canonical"],"source":source,"chunk_ord":p["chunk_ord"],"source_ref":p["source_ref"]}));
    }
    let lookup_cells = model_pack
        && turn.profile["mode"] == "search"
        && turn.request["retrieval_mode"] == "hybrid"
        && crate::chat::table_facts::lookup::Lookup::named_record(
            turn.request["question"].as_str().unwrap_or(""),
        );
    super::workbook::attach_groups(context, &mut output, &mut sources, lookup_cells).await;
    if output.is_empty() {
        if let Some(code) = hydrated["read_failures"][0]["code"].as_str() {
            return Err(code.into());
        }
        // Exhausted search pages are ordinary empty results. A nonempty
        // reading pool that cannot admit one atomic unit is an overflow.
        if total > 0 {
            return Err("CONTEXT_REQUIRED_SECTION_OVERFLOW".into());
        }
    }
    if store
        .revision(
            context,
            collection.as_str().ok_or("INDEX_COLLECTION_MISMATCH")?,
        )
        .await?
        != revision
    {
        return Err("INDEX_CHANGED_DURING_SEARCH".into());
    }
    let included = output.len();
    let mut reply = envelope(
        name,
        "indexed_sections",
        json!({"passages":output,"index_revision":revision,
            "read_receipt":{"schema":"les.indexed-read.v1","index_revision":revision,
                "semantics":"verified_index_locators_and_reading_views",
                "point_ids":sources.iter().map(|s|s["qdrant_point_id"].clone()).collect::<Vec<_>>()},
            "coverage":if included==total && all_visuals_read && hydrated["read_failures"].as_array().is_none_or(Vec::is_empty) && hydrated["read_plan"]["omitted_original_anchors"].as_u64().unwrap_or(0)==0 && hydrated["read_plan"]["word"]["omitted_units"].as_u64().unwrap_or(0)==0 && hydrated["read_plan"]["word"]["unresolved_anchors"].as_u64().unwrap_or(0)==0{"complete"}else{"bounded"},
            "complete_corpus":false,"coverage_scope":"selected_retrieval_candidates","read_plan":hydrated["read_plan"],
            "read_failures":hydrated["read_failures"].as_array().cloned().unwrap_or_default(),
            "total_fragments":total,"included_fragments":included,"addressed_row_count":addressed_row_count}),
        sources,
    );
    if reply["result"]["read_failures"]
        .as_array()
        .is_some_and(|a| !a.is_empty())
    {
        reply["warnings"] = json!(["Часть найденных оригиналов не прочитана. Доказательства относятся только к успешно прочитанным источникам; нельзя объявлять обзор полным или утверждать отсутствие ответа в непрочитанных файлах."]);
    }
    if reply["sources"]
        .as_array()
        .is_some_and(|s| s.iter().any(|s| s["evidence_admissible"] == false))
    {
        if !reply["warnings"].is_array() {
            reply["warnings"] = json!([]);
        }
        reply["warnings"].as_array_mut().unwrap().push(json!("Помеченные поисковые фрагменты служат только для навигации. Прочитайте оригинал инструментом read_required или запросите view=context; их текст не подтверждает ответ."));
    }
    if reply["result"]["coverage"] == "bounded" {
        if !reply["warnings"].is_array() {
            reply["warnings"] = json!([]);
        }
        reply["warnings"].as_array_mut().unwrap().push(json!("В контекст вошла ограниченная подборка. Полнота обзора всего набора и отсутствие ответа в остальных фрагментах не проверены."));
    }
    Ok(reply)
}

pub(super) async fn read(
    context: Arc<Context>,
    turn: &SourceContext,
    args: Value,
) -> Result<Value> {
    let doc = document(&context, &args).await?;
    scoped_document(turn, &doc)?;
    if args["source_sha256"]
        .as_str()
        .is_some_and(|h| !h.is_empty() && doc["file_hash"] != h)
    {
        return Err("SOURCE_REVISION_CHANGED".into());
    }
    if args["view"] != "indexed" && super::word::supports(&doc) {
        return super::word::read(context, doc, args, Value::Null).await;
    }
    let (config, _, _, _) = configuration(context.clone(), false).await?;
    let store = context
        .index_store
        .as_ref()
        .ok_or("INDEX_STORAGE_UNAVAILABLE")?;
    let collection = config["collection"]
        .as_str()
        .ok_or("INDEX_COLLECTION_MISMATCH")?;
    let revision = store.revision(&context, collection).await?;
    pinned_revision(&args, &revision)?;
    let read_offset = args["offset"].as_u64().unwrap_or(0) as usize;
    if read_offset > 0 && args["index_revision"].as_str().is_none_or(str::is_empty) {
        return Err("SOURCE_CONTINUATION_REVISION_REQUIRED".into());
    }
    let limit = args["limit"].as_u64().unwrap_or(6).clamp(1, 16) as usize;
    let positional = args["q"].as_str().is_none_or(|q| q.trim().is_empty())
        && args["clause"].as_str().is_none_or(str::is_empty);
    let page = if positional {
        indexed_page::read(
            &context,
            store,
            collection,
            &doc,
            &revision,
            read_offset,
            limit,
        )
        .await?
    } else {
        let (total, ids) = indexed_matches(
            &context,
            store,
            collection,
            &doc,
            &args,
            &revision,
            read_offset,
            limit,
        )
        .await?;
        if total == 0 && args["_automatic_focus"] == true {
            indexed_page::read(
                &context,
                store,
                collection,
                &doc,
                &revision,
                read_offset,
                limit,
            )
            .await?
        } else {
            if total == 0 {
                return Err("SOURCE_SECTION_NOT_FOUND".into());
            }
            if read_offset >= total {
                return Err("SOURCE_OFFSET_INVALID".into());
            }
            let points = read_match_ids(&context, store, collection, &doc, ids).await?;
            Some((points, total))
        }
    };
    let (page_points, total_units, document_units) = match page {
        Some((points, total)) => (
            points,
            total,
            doc["chunk_count"].as_u64().unwrap_or(total as u64) as usize,
        ),
        None => {
            let (points, document_units) =
                scan_indexed_source(&context, store, collection, &doc, &args).await?;
            let total = points.len();
            if read_offset >= total {
                return Err("SOURCE_OFFSET_INVALID".into());
            }
            (
                points.into_iter().skip(read_offset).take(limit).collect(),
                total,
                document_units,
            )
        }
    };
    // Admission follows query relevance. Reading order is presentation only.
    let mut reply = passages(
        &context,
        turn,
        &config["collection"],
        page_points,
        revision,
        args["max_chars"].as_u64().unwrap_or(3000).clamp(1, 16000) as usize,
        "read_source",
        args["_context_budget_chars"].as_u64().map(|n| n as usize),
        ReadMode {
            view: ReadView::Navigation,
            ..ReadMode::default()
        },
    )
    .await?;
    fit_envelope_budget(&mut reply, 22000, 230)?;
    if args["_automatic_focus"] != true {
        if let Some(rows) = reply["result"]["passages"].as_array_mut() {
            rows.sort_by_key(|p| p["chunk_ord"].as_u64().unwrap_or(0));
        }
    }
    Page::new(read_offset, total_units).apply(&mut reply, "total_fragments")?;
    pagination::reading_scope(&mut reply, &args, document_units);
    Ok(reply)
}

async fn indexed_matches(
    context: &Context,
    store: &crate::index_store::Store,
    collection: &str,
    doc: &Value,
    args: &Value,
    revision: &Value,
    offset: usize,
    limit: usize,
) -> Result<(usize, Vec<String>)> {
    if let Some(clause) = args["clause"].as_str().filter(|s| !s.is_empty()) {
        let database = context.database.clone();
        let collection = collection.to_owned();
        let dataset = doc["dataset_id"]
            .as_str()
            .ok_or("SOURCE_IDENTITY_INVALID")?
            .to_owned();
        let file = doc["file_name"]
            .as_str()
            .ok_or("SOURCE_IDENTITY_INVALID")?
            .to_owned();
        let clause = clause.to_owned();
        return Ok(tokio::task::spawn_blocking(move || {
            les_core::index_publication::clause_positions(
                &database,
                &collection,
                &dataset,
                &file,
                &clause,
                offset,
                limit,
            )
        })
        .await
        .map_err(|_| "INDEX_READ_UNAVAILABLE")??);
    }
    let q = args["q"].as_str().ok_or("INDEX_QUERY_INVALID")?;
    let filters = json!({"dataset_ids":[doc["dataset_id"]],"doc_filter":[doc["file_name"]],
        "node_roles":["evidence",""]});
    // The ordered pool is capped by the same upper bound as collection search.
    let result = store
        .lexical_hits(context, collection, q, &filters, revision, 512, false)
        .await?;
    let hits = result["hits"].as_array().ok_or("INDEX_READ_INVALID")?;
    let ids = hits
        .iter()
        .skip(offset)
        .take(limit)
        .map(|hit| {
            let encoded = hit[0].as_str().ok_or("INDEX_READ_INVALID")?;
            serde_json::from_str::<String>(encoded).map_err(|_| "INDEX_READ_INVALID")
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok((hits.len(), ids))
}

async fn read_match_ids(
    context: &Context,
    store: &crate::index_store::Store,
    collection: &str,
    doc: &Value,
    ids: Vec<String>,
) -> Result<Vec<Value>> {
    let rows = store
        .read_owned(
            context,
            collection,
            "retrieve",
            json!({"ids":ids,"with_payload":true,"with_vector":false}),
        )
        .await?;
    let mut by_id = rows
        .as_array()
        .ok_or("INDEX_READ_INVALID")?
        .iter()
        .filter_map(|p| p["id"].as_str().map(|id| (id, p)))
        .collect::<std::collections::HashMap<_, _>>();
    let mut ordered = Vec::new();
    for id in ids {
        let point = by_id
            .remove(id.as_str())
            .ok_or("INDEX_CHANGED_DURING_SEARCH")?;
        let payload = &point["payload"];
        if payload["dataset_id"] != doc["dataset_id"] || payload["file_name"] != doc["file_name"] {
            return Err("TOOL_SCOPE_VIOLATION".into());
        }
        ordered.push(point.clone());
    }
    Ok(ordered)
}

async fn scan_indexed_source(
    context: &Context,
    store: &crate::index_store::Store,
    collection: &str,
    doc: &Value,
    args: &Value,
) -> Result<(Vec<Value>, usize)> {
    let filter = indexed_page::filter(doc);
    let mut points = Vec::new();
    let mut offset = Value::Null;
    let mut seen = std::collections::HashSet::new();
    let mut bytes = 0;
    loop {
        let mut query =
            json!({"filter":filter,"limit":128,"with_payload":true,"with_vector":false});
        if !offset.is_null() {
            query["offset"] = offset.clone();
        }
        let result = store
            .read_owned(context, collection, "scroll", query)
            .await?;
        let rows = result["points"].as_array().ok_or("INDEX_READ_INVALID")?;
        for row in rows {
            if row["payload"]["dataset_id"] != doc["dataset_id"]
                || row["payload"]["file_name"] != doc["file_name"]
            {
                return Err("TOOL_SCOPE_VIOLATION".into());
            }
            bytes += row.to_string().len();
            if points.len() >= 4096 || bytes > 16 * 1024 * 1024 {
                return Err("SOURCE_READ_LIMIT".into());
            }
            points.push(row.clone());
        }
        offset = result["next_page_offset"].clone();
        if offset.is_null() {
            break;
        }
        if rows.is_empty() || !seen.insert(offset.to_string()) {
            return Err("INDEX_READ_INVALID".into());
        }
    }
    let document_units = reading_units(&points).len();
    let clause = args["clause"].as_str().unwrap_or("");
    if !clause.is_empty() {
        les_core::chat_request::clause_heading("", clause)?;
        points.retain(|p| {
            let heading = p["payload"]["section_heading"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| p["payload"]["parent_heading"].as_str())
                .unwrap_or("");
            les_core::chat_request::clause_heading(heading, clause).unwrap_or(false)
        });
        let headings = points
            .iter()
            .map(|p| {
                json!([
                    p["payload"]["section_heading"],
                    p["payload"]["source_sha256"]
                ])
                .to_string()
            })
            .collect::<std::collections::HashSet<_>>();
        if headings.len() > 1 {
            return Err("SOURCE_CLAUSE_AMBIGUOUS".into());
        }
    }
    let query = args["q"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && clause.is_empty());
    if let Some(query) = query {
        let query = query.to_owned();
        points = rank_units(points, query, args["_automatic_focus"] == true).await?;
    }
    if points.is_empty() {
        return Err("SOURCE_SECTION_NOT_FOUND".into());
    }
    if query.is_none() {
        points.sort_by_key(|p| p["payload"]["chunk_ord"].as_u64().unwrap_or(0));
    }
    points = reading_units(&points);
    Ok((points, document_units))
}

pub(super) fn page_workbook(
    reply: &mut Value,
    args: &Value,
    offset: usize,
    total: usize,
    rows: usize,
) -> Result<()> {
    fit_envelope_budget(reply, 22000, 230)?;
    Page::new(offset, total).apply(reply, "total_fragments")?;
    reading_scope(reply, args, rows);
    Ok(())
}

pub(super) fn reading_scope(reply: &mut Value, args: &Value, document_units: usize) {
    pagination::reading_scope(reply, args, document_units);
}
