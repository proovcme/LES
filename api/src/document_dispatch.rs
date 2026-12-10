//! The native format worker owns PDF extraction and the complete source -> node dispatch.
use serde_json::{json, Value};
use std::path::Path;

pub(crate) fn configured_ocr(owned_state: Option<&Path>) -> Result<Value, &'static str> {
    let root = std::env::var_os("LES_RUNTIME_HOME").ok_or("OCR_UNAVAILABLE")?;
    let state = owned_state
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("LES_STATE_ROOT").map(std::path::PathBuf::from))
        .ok_or("OCR_UNAVAILABLE")?;
    let root = Path::new(&root);
    let state = state.as_path();
    if !root.is_absolute() || !state.is_absolute() {
        return Err("OCR_UNAVAILABLE");
    }
    let file = std::env::var_os("LES_ENV_PATH")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| state.join(".env"));
    let values = les_core::model_secrets::file_values(&file)?;
    let setting = |key: &str, default: &str| {
        std::env::var(key)
            .ok()
            .or_else(|| values.get(key).cloned())
            .map(|value| {
                let value = value.trim();
                if value.len() >= 2
                    && ((value.starts_with('\'') && value.ends_with('\''))
                        || (value.starts_with('"') && value.ends_with('"')))
                {
                    value[1..value.len() - 1].to_owned()
                } else {
                    value.to_owned()
                }
            })
            .unwrap_or_else(|| default.into())
    };
    let backend = setting(
        "RAG_OCR_BACKEND",
        if cfg!(target_os = "macos") {
            "macos"
        } else {
            "windows"
        },
    );
    let (engine, helper) = match backend.trim().to_ascii_lowercase().as_str() {
        "windows" if cfg!(windows) => ("windows", root.join("tools/light_windows_ocr.ps1")),
        "macos" | "vision" if cfg!(target_os = "macos") => {
            ("vision", root.join("native/vision/les-ocr"))
        }
        "tesseract" => (
            "tesseract",
            std::path::PathBuf::from(setting("RAG_OCR_TESSERACT_BIN", "")),
        ),
        _ => return Err("OCR_UNAVAILABLE"),
    };
    let scratch = state.join("storage/ocr-tmp");
    std::fs::create_dir_all(&scratch).map_err(|_| "OCR_READ_FAILED")?;
    crate::pdf_ocr::cleanup(state);
    let dpi = setting(
        if engine == "tesseract" {
            "RAG_OCR_TESSERACT_DPI"
        } else {
            "RAG_OCR_DPI"
        },
        "300",
    )
    .parse::<u64>()
    .map_err(|_| "OCR_UNAVAILABLE")?
    .clamp(if engine == "windows" { 150 } else { 1 }, 2400);
    Ok(
        json!({"engine":engine,"helper":helper,"scratch":scratch,"dpi":dpi,
        "language":setting("RAG_OCR_TESSERACT_LANG","rus+eng"),"psm":setting("RAG_OCR_TESSERACT_PSM","6").parse::<u64>().map_err(|_|"OCR_UNAVAILABLE")?}),
    )
}

pub(crate) fn freeze_ocr(options: &mut Value, state: &Path) {
    if options["ocr"].is_object() {
        return;
    }
    match configured_ocr(Some(state)) {
        Ok(value) => options["ocr"] = value,
        Err(_) => options["ocr_unavailable"] = json!(true),
    }
}

pub(crate) fn external(request: &Value) -> Result<Value, &'static str> {
    let path = Path::new(request["path"].as_str().ok_or("DOCUMENT_PATH_INVALID")?);
    if let Some(format) = path
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|value| matches!(value.as_str(), "dwg" | "rvt" | "ifc"))
    {
        return crate::engineering_readers::read(request, path, &format);
    }
    if request["word_parser"] == "docling"
        && path
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("doc"))
    {
        return crate::document_parser::legacy_word(request);
    }
    let library = std::env::var_os("LES_NATIVE_PDFIUM").ok_or("PDFIUM_UNAVAILABLE")?;
    let mut options = request.clone();
    options["kind"] = json!("pdf_text");
    options["allow_partial_ocr"] = json!(true);
    options
        .as_object_mut()
        .ok_or("DOCUMENT_DISPATCH_INVALID")?
        .remove("ocr");
    let mut value = crate::pdf_text::convert(Path::new(&library), path, &options)?;
    if value["needs_ocr"] == true {
        options["ocr"] = if request["ocr"].is_object() {
            request["ocr"].clone()
        } else if request["ocr_unavailable"] == true {
            return Err("OCR_UNAVAILABLE");
        } else {
            configured_ocr(request["owned_state"].as_str().map(Path::new))?
        };
        options["kind"] = json!("pdf_ocr");
        options["pdf_table_projection_state"] = value["pdf_table_projection_state"].clone();
        value = crate::pdf_text::convert(Path::new(&library), path, &options)?;
    }
    if value["text"].as_str().is_none_or(|s| s.trim().is_empty()) {
        return Err("NO_SEARCHABLE_TEXT");
    }
    let mut metadata = json!({"page_count":value["pages"],"pdf_page_views":value["page_views"],"pdf_table_projection_warnings":value["table_projection_warnings"],"ocr":value["ocr"],"extractor":"les.pdfium.layout.v2"});
    if let Some(unread) = value["ocr_warnings"].as_array().filter(|v| !v.is_empty()) {
        metadata["pdf_ocr_warnings"] = json!(unread);
        metadata["visual_content"] = json!(true);
        metadata["unread_visual_count"] = json!(unread.len());
        metadata["visual_coverage"] = json!("partial");
    }
    Ok(json!({"kind":"pdf","text":value["text"],"metadata":metadata}))
}

pub fn serve() -> Result<(), &'static str> {
    let docling = crate::document_parser::enabled()?;
    les_core::serve_document_format_requests(&|input| {
        let mut input = input.clone();
        if docling {
            input["word_parser"] = json!("docling");
        }
        input["conversion_cache"] = json!(input["folder_text_only"] != true);
        let mut value = les_core::convert_document_with_parts(&input, &|input, part| match part {
            _ if input["part_kind"] == "word_conversion_cache" => {
                if let Some(bytes) = part {
                    let value: Value =
                        serde_json::from_slice(bytes).map_err(|_| "DOCUMENT_OUTPUT_FAILED")?;
                    crate::document_cache::store(input, &value)?;
                    Ok(json!({"stored":true}))
                } else {
                    let value = crate::document_cache::load(input)?;
                    Ok(json!({"hit":value.is_some(),"value":value}))
                }
            }
            Some(bytes) if input["part_kind"] == "word_structure" => {
                crate::document_parser::word(input, bytes)
            }
            Some(bytes) => crate::document_media::read(input, bytes),
            None => external(input),
        })?;
        if input["folder_text_only"] == true {
            let project_data = if input["folder_project_data"] == true {
                let mut data = value
                    .get_mut("project_data")
                    .map(Value::take)
                    .unwrap_or_else(|| les_core::project_data::extract(&value));
                if !les_core::project_data::is_empty(&data) {
                    data["source_sha256"] = value["source_sha256"].clone();
                    data["reader_coverage"] = value["metadata"]["engineering_origin"]["coverage"]
                        .as_object()
                        .map_or_else(
                            || value["engineering_coverage"].clone(),
                            |coverage| json!(coverage),
                        );
                    Some(data)
                } else {
                    None
                }
            } else {
                None
            };
            let mut projected = if value["engineering_coverage"].is_object() {
                value
            } else {
                folder_text(value, input["folder_question"].as_str())?
            };
            if let Some(data) = project_data {
                projected["project_data"] = data;
            }
            Ok(projected)
        } else {
            Ok(value)
        }
    })
}

fn folder_text(value: Value, question: Option<&str>) -> Result<Value, &'static str> {
    let text = value["text"].as_str().ok_or("NO_SEARCHABLE_TEXT")?;
    let origin = &value["metadata"]["engineering_origin"];
    let dwg = origin["reader"]["format"] == "dwg";
    let rvt = origin["reader"]["format"] == "rvt";
    let limit = if dwg && question.is_none() {
        512 * 1024
    } else {
        2 * 1024 * 1024
    };
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    // The local catalog needs a bounded text projection. Engineering cards
    // can exceed the worker frame even when the file itself is small.
    let mut projected = json!({"text": &text[..end]});
    if let Some(sections) = value["sections"].as_array() {
        projected["publication"] = json!({
            "source_sha256":value["source_sha256"],
            "sections":sections.iter().filter(|section| section["start"].as_u64().is_some_and(|start| start < end as u64)).collect::<Vec<_>>(),
            "skipped":value["sections_skipped"].as_u64().unwrap_or(0),
            "text_truncated":end < text.len(),
        });
    }
    if let Some(excerpt) = value.get("engineering_excerpt") {
        projected["engineering_excerpt"] = excerpt.clone();
    }
    if let Some(cards) = value["engineering_cards"]
        .as_array()
        .filter(|_| origin.is_object())
    {
        let details = &origin["coverage"]["details"];
        let mut records_indexed = cards
            .iter()
            .enumerate()
            .scan(0, |offset, (i, card)| {
                *offset += card["text"].as_str()?.len() + if i == 0 { 0 } else { 2 };
                Some(*offset)
            })
            .take_while(|offset| *offset <= end)
            .count();
        let mut text_truncated = end < text.len();
        if let Some(question) = question.filter(|_| (dwg || rvt) && text_truncated) {
            let (excerpt, count) = prioritize_engineering_quotes(cards, question, limit);
            projected["text"] = json!(excerpt);
            records_indexed = count;
        } else if rvt && text_truncated && question.is_none() {
            let heading = origin["source"]["filename"]
                .as_str()
                .map(|name| format!("# {name} — "));
            let (excerpt, count) = pack_engineering_records(
                cards
                    .iter()
                    .filter_map(|card| card["text"].as_str())
                    .map(|text| compact_rvt_record(text, heading.as_deref())),
                limit,
            );
            projected["text"] = json!(excerpt);
            records_indexed = count;
            text_truncated = count < cards.len();
        }
        projected["engineering_coverage"] = json!({
            "records_read": cards.len(),
            "records_indexed": records_indexed,
            "records_omitted": details["records_omitted_by_index_limit"].as_u64()
                .or_else(|| details["skipped_records"].as_u64()),
            "reader_reported_gaps": details["reader_reported_gaps"] == true,
            "reader_stop": details["reader_stop"].as_str().filter(|reason|
                matches!(*reason, "time_limit" | "record_limit" | "reader_limit")),
            "text_truncated": text_truncated,
        });
    }
    Ok(projected)
}

fn compact_rvt_record(text: &str, heading: Option<&str>) -> String {
    let text = heading
        .and_then(|prefix| text.strip_prefix(prefix))
        .unwrap_or(text);
    text.lines()
        .enumerate()
        .filter_map(|(index, line)| {
            // This fixed line describes the reader and carries no saved RVT data.
            (index != 2 || line != "Сохранённые свойства объекта; прочитана часть файла.")
                .then_some(line)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn prioritize_engineering_quotes(cards: &[Value], question: &str, limit: usize) -> (String, usize) {
    use std::cmp::Reverse;
    let phrase = question
        .chars()
        .take(500)
        .collect::<String>()
        .to_lowercase();
    let terms: Vec<_> = phrase
        .split(|c: char| !c.is_alphanumeric())
        .filter(|term| !term.is_empty())
        .take(24)
        .collect();
    let mut ranked: Vec<_> = cards
        .iter()
        .filter_map(|card| card["text"].as_str())
        .map(|text| {
            let folded = text.to_lowercase();
            let hits = terms.iter().filter(|term| folded.contains(**term)).count();
            let exact = !terms.is_empty() && folded.contains(&phrase);
            (Reverse((exact, hits)), text)
        })
        .collect();
    ranked.sort_by_key(|(score, _)| *score);
    pack_engineering_records(ranked.into_iter().map(|(_, text)| text), limit)
}

fn pack_engineering_records<T: AsRef<str>>(
    records: impl IntoIterator<Item = T>,
    limit: usize,
) -> (String, usize) {
    let mut result = String::new();
    let mut count = 0;
    for record in records {
        let text = record.as_ref();
        let separator = if count == 0 { "" } else { "\n\n" };
        if result.len() + separator.len() + text.len() <= limit {
            result.push_str(separator);
            result.push_str(text);
            count += 1;
        }
    }
    (result, count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dwg_original_uses_the_question_to_keep_late_coordinates_with_the_annotation() {
        let early = "Служебная геометрия.\n".repeat(60_000);
        let late = "Маркировка клапана\nСохранённые координаты DWG: x = 912.5";
        let value = folder_text(
            json!({"text":format!("{early}\n\n{late}"),
                "engineering_cards":[{"text":early},{"text":late}],
                "metadata":{"engineering_origin":{"reader":{"format":"dwg"}}}
            }),
            Some("Маркировка клапана"),
        )
        .unwrap();
        assert!(value["text"].as_str().unwrap().starts_with(late));
        assert_eq!(value["engineering_coverage"]["text_truncated"], true);
        assert_eq!(value["engineering_coverage"]["records_indexed"], 1);
    }

    #[test]
    fn folder_projection_bounds_utf8_and_drops_engineering_cards() {
        let text = format!("x{}", "я".repeat(1024 * 1024));
        let projected = folder_text(
            json!({"text":text,"engineering_cards":[{"id":"unused"}]}),
            None,
        )
        .unwrap();
        let text = projected["text"].as_str().unwrap();
        assert_eq!(text.len(), 2 * 1024 * 1024 - 1);
        assert!(text.ends_with('я'));
        assert!(projected.get("engineering_cards").is_none());
    }

    #[test]
    fn drawing_projection_keeps_late_text_and_reports_both_limits() {
        let late = format!("Контрольная надпись\n{}", "я".repeat(300_000));
        let prefix = "а".repeat(100_000);
        let value = folder_text(
            json!({
                "text": format!("{prefix}\n\n{late}"),
                "engineering_cards": [{"text":prefix},{"text":late}],
                "metadata":{"engineering_origin":{"reader":{"format":"dwg"},
                    "coverage":{"details":{"records_omitted_by_index_limit":17}}}}
            }),
            None,
        )
        .unwrap();
        let text = value["text"].as_str().unwrap();
        assert!(text.contains("Контрольная надпись"));
        assert!(text.len() <= 512 * 1024);
        assert_eq!(
            value["engineering_coverage"],
            json!({
                "records_read":2, "records_indexed":1, "records_omitted":17,
                "reader_reported_gaps":false, "reader_stop":null, "text_truncated":true,
            })
        );
        assert!(value.get("engineering_cards").is_none());
    }

    #[test]
    fn model_projection_reports_reader_stop_without_transmitting_source_metadata() {
        let value = folder_text(json!({
            "text":"Сохранённое свойство",
            "engineering_cards":[{"text":"Сохранённое свойство"}],
            "metadata":{"engineering_origin":{"reader":{"format":"rvt"},
                "source":{"filename":"fixture.rvt"},
                "coverage":{"details":{"reader_reported_gaps":true,"reader_stop":"time_limit"}}}}
        }), None).unwrap();
        assert_eq!(value["engineering_coverage"]["reader_stop"], "time_limit");
        assert_eq!(value["engineering_coverage"]["records_indexed"], 1);
        assert!(value.get("metadata").is_none());
    }

    #[test]
    fn large_rvt_keeps_late_properties_in_index_and_original() {
        let filename = "model.rvt";
        let boilerplate = "Сохранённые свойства объекта; прочитана часть файла.";
        let early_property = "я".repeat(1048);
        let mut cards: Vec<_> = (0..946).map(|id| {
            json!({"text":format!("# {filename} — Уровень\nID: {id}\n{boilerplate}\nproperties / test: {early_property}")})
        }).collect();
        let late = format!(
            "# {filename} — Марка\nID: 946\n{boilerplate}\nproperties / test: Клапан КР-350"
        );
        cards.push(json!({"text":late}));
        let text = cards
            .iter()
            .map(|card| card["text"].as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n\n");
        assert!(text.len() > 2 * 1024 * 1024);
        assert!(!text[..text.floor_char_boundary(2 * 1024 * 1024)].contains("Клапан КР-350"));
        let source = json!({"text":text,"engineering_cards":cards,
            "metadata":{"engineering_origin":{"reader":{"format":"rvt"},"source":{"filename":filename}}}});

        let index = folder_text(source.clone(), None).unwrap();
        let text = index["text"].as_str().unwrap();
        assert!(text.len() <= 2 * 1024 * 1024);
        assert!(text.contains("ID: 946\nproperties / test: Клапан КР-350"));
        assert_eq!(index["engineering_coverage"]["records_indexed"], 947);
        assert_eq!(index["engineering_coverage"]["text_truncated"], false);

        let original = folder_text(source, Some("Клапан КР-350")).unwrap();
        let text = original["text"].as_str().unwrap();
        assert!(text.starts_with(&late));
        assert!(text.len() <= 2 * 1024 * 1024);
        assert_eq!(original["engineering_coverage"]["text_truncated"], true);
    }
}
