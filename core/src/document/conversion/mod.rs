//! Read-only, bounded format conversion. The worker owns parsing; callers own indexing.
pub(crate) mod mail;
pub(crate) mod msg;
mod pipeline;
mod presentation;
mod publications;
mod spreadsheet;
use serde_json::{json, Value};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    path::Path,
};

type Result<T> = std::result::Result<T, &'static str>;
pub(crate) fn csv_snapshot(path: &Path) -> Result<Value> {
    spreadsheet::snapshot_csv(&bytes(path)?)
}
const MAX_FILE: u64 = 64 * 1024 * 1024;
const MAX_TEXT: usize = 24 * 1024 * 1024;
pub(crate) fn supports_mail(path: &Path) -> bool {
    path.extension().and_then(|s| s.to_str()).is_some_and(|s| {
        matches!(s.to_ascii_lowercase().as_str(), "eml" | "emlx")
            || s.eq_ignore_ascii_case("msg") && msg::available()
    })
}
pub(super) const EXTENSIONS: &[&str] = &[
    "xlsx", "xlsm", "xls", "csv", "pptx", "docx", "doc", "txt", "md", "json", "jsonl", "pdf",
    "dwg", "rvt", "ifc", "epub", "fb2", "odt", "odp", "html", "htm",
];
pub(crate) fn supports(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|s| EXTENSIONS.contains(&s.to_ascii_lowercase().as_str()))
}

fn bytes(path: &Path) -> Result<Vec<u8>> {
    if !path.is_absolute() {
        return Err("DOCUMENT_PATH_INVALID");
    }
    let file = File::open(path).map_err(|_| "DOCUMENT_READ_FAILED")?;
    let metadata = file.metadata().map_err(|_| "DOCUMENT_READ_FAILED")?;
    if !metadata.is_file() {
        return Err("DOCUMENT_READ_FAILED");
    }
    let limit = if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
    {
        512 * 1024 * 1024
    } else {
        MAX_FILE
    };
    if metadata.len() > limit {
        return Err("DOCUMENT_FILE_LIMIT");
    }
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "DOCUMENT_READ_FAILED")?;
    if bytes.len() as u64 > limit {
        return Err("DOCUMENT_FILE_LIMIT");
    }
    Ok(bytes)
}

pub(super) fn archive(bytes: &[u8]) -> Result<zip::ZipArchive<std::io::Cursor<&[u8]>>> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|_| "DOCUMENT_ARCHIVE_INVALID")?;
    if archive.has_duplicate_names() {
        return Err("DOCUMENT_ARCHIVE_INVALID");
    }
    if archive.len() > 10_000 {
        return Err("DOCUMENT_ARCHIVE_LIMIT");
    }
    let mut remaining = 128 * 1024 * 1024;
    let mut names = std::collections::HashSet::new();
    for index in 0..archive.len() {
        let item = archive
            .by_index(index)
            .map_err(|_| "DOCUMENT_ARCHIVE_INVALID")?;
        if !names.insert(
            item.name()
                .map_err(|_| "DOCUMENT_ARCHIVE_INVALID")?
                .into_owned(),
        ) || item.enclosed_name().is_none()
        {
            return Err("DOCUMENT_ARCHIVE_INVALID");
        }
        let size = item.size();
        if size > remaining {
            return Err("DOCUMENT_ARCHIVE_LIMIT");
        }
        let count = std::io::copy(&mut item.take(size + 1), &mut std::io::sink())
            .map_err(|_| "DOCUMENT_ARCHIVE_INVALID")?;
        if count != size {
            return Err("DOCUMENT_ARCHIVE_INVALID");
        }
        remaining -= size;
    }
    Ok(archive)
}

fn xml(archive: &mut zip::ZipArchive<std::io::Cursor<&[u8]>>, name: &str) -> Result<String> {
    let mut item = archive
        .by_name(name)
        .map_err(|_| "DOCUMENT_ARCHIVE_INVALID")?;
    if item.size() > 16 * 1024 * 1024 {
        return Err("DOCUMENT_XML_LIMIT");
    }
    let mut text = String::new();
    item.read_to_string(&mut text)
        .map_err(|_| "DOCUMENT_XML_INVALID")?;
    Ok(text)
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('|', "&#124;")
        .replace('\r', "")
        .replace('\n', "<br>")
}

pub(crate) fn execute(request: &Value) -> Result<Value> {
    execute_with(request, &|_| Err("DOCUMENT_NATIVE_READER_REQUIRED"))
}

pub fn execute_with(request: &Value, external: &impl Fn(&Value) -> Result<Value>) -> Result<Value> {
    execute_inner(
        request,
        &|input, part| {
            if part.is_some() {
                return Err("DOCX_DRAWING_UNSUPPORTED");
            }
            external(input)
        },
        false,
    )
}

pub fn execute_with_parts(
    request: &Value,
    external: &impl Fn(&Value, Option<&[u8]>) -> Result<Value>,
) -> Result<Value> {
    execute_inner(request, external, true)
}
fn execute_inner(
    request: &Value,
    external: &impl Fn(&Value, Option<&[u8]>) -> Result<Value>,
    full_docx: bool,
) -> Result<Value> {
    if request["schema"] != "les.document-convert.v1" {
        return Err("DOCUMENT_CONVERT_SCHEMA_INVALID");
    }
    let path = Path::new(request["path"].as_str().ok_or("DOCUMENT_PATH_INVALID")?);
    let suffix = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    // Refuse unknown formats before opening them, without a second hidden parser.
    let mail = supports_mail(path);
    if !supports(path) && !mail {
        return Err("DOCUMENT_CONVERT_UNSUPPORTED");
    }
    if mail && request["pipeline"] == "nodes" && request["mail_index"] != true {
        // Generic folder publication does not yet enforce the mailbox egress policy.
        return Err("DOCUMENT_NATIVE_DISPATCH_REQUIRED");
    }
    if matches!(suffix.as_str(), "dwg" | "rvt" | "ifc") {
        return engineering(request, path, &suffix, external);
    }
    let bytes = bytes(path)?;
    let source_sha256 = crate::sha256_hex(&bytes);
    if request
        .get("source_sha256")
        .is_some_and(|v| v.as_str() != Some(source_sha256.as_str()))
    {
        return Err("SOURCE_CHANGED_DURING_INDEXING");
    }
    let table = matches!(suffix.as_str(), "xlsx" | "xlsm" | "xls" | "csv");
    let cache_word = full_docx
        && matches!(suffix.as_str(), "doc" | "docx")
        && request["conversion_cache"] == true;
    let mut cache_request = request.clone();
    cache_request["source_sha256"] = json!(source_sha256);
    cache_request["part_kind"] = json!("word_conversion_cache");
    let cached = if cache_word {
        external(&cache_request, None)?
    } else {
        Value::Null
    };
    let mut result = if cached["hit"] == true {
        if cached["value"]["source_sha256"] != source_sha256 {
            return Err("SOURCE_CHANGED_DURING_INDEXING");
        }
        cached["value"].clone()
    } else {
        match suffix.as_str() {
            "eml" | "emlx" => mail::read(&bytes, suffix == "emlx")?,
            "msg" => msg::read(&bytes)?,
            "epub" => publications::epub(&bytes)?,
            "fb2" => publications::fb2(&bytes)?,
            "odt" | "odp" => publications::odf(&bytes, &suffix)?,
            "html" | "htm" => publications::html(&bytes)?,
            "pptx" if request["pipeline"] != "nodes" => presentation::read(&bytes)?,
            "pptx" => Value::Null,
            "docx" if full_docx => super::docx::convert(&bytes, request, external)?,
            "docx" => {
                json!({"text":super::docx::checked(&bytes)?,"metadata":{"extractor":"les.docx-paragraphs.v1"}})
            }
            "doc" if request["word_parser"] == "docling" => {
                let mut input = request.clone();
                input["source_sha256"] = json!(source_sha256);
                external(&input, None)?
            }
            "doc" => {
                json!({"text":super::legacy_doc::read(path)?,"metadata":{"extractor":"les.ms-doc.v1"}})
            }
            "txt" | "md" => {
                let text = super::plain_text::decode(&bytes).ok_or("DOCUMENT_ENCODING_REQUIRED")?;
                if text
                    .chars()
                    .any(|c| c < ' ' && !matches!(c, '\t' | '\r' | '\n' | '\u{c}'))
                {
                    return Err("DOCUMENT_BINARY_TEXT");
                }
                json!({"text":text,"metadata":{"extractor":"les.unicode.v1"}})
            }
            "json" | "jsonl" => {
                if suffix == "json" {
                    if let Some(value) = crate::engineering::convert(&bytes)? {
                        return if request["pipeline"] == "nodes" {
                            pipeline::prepare(
                                request,
                                &bytes,
                                path,
                                &suffix,
                                &source_sha256,
                                Some(&value),
                            )
                        } else {
                            let mut value = value;
                            value["source_sha256"] = json!(source_sha256);
                            value["status"] = json!("completed");
                            value["owner"] = json!("rust.document.conversion");
                            Ok(value)
                        };
                    }
                }
                let text = super::plain_text::decode(&bytes).ok_or("DOCUMENT_ENCODING_REQUIRED")?;
                let value = super::json_source::convert(
                    &json!({"json_lines":suffix=="jsonl","max_chars":MAX_TEXT}),
                    &text,
                )?;
                if value["status"] != "completed" {
                    return Err(value["code"]
                        .as_str()
                        .and_then(json_error)
                        .unwrap_or("JSON_READ_FAILED"));
                }
                json!({"text":value["text"],"metadata":{"extractor":value["extractor"],"truncated":value["truncated"],"records":value["records"]}})
            }
            "pdf" => {
                let mut input = request.clone();
                input["source_sha256"] = json!(source_sha256);
                external(&input, None)?
            }
            _ if request["pipeline"] == "nodes" => Value::Null,
            _ => spreadsheet::read(&bytes, &suffix, path, request)?,
        }
    };
    // Path-based adapters must prove that they read the same registered revision.
    if matches!(suffix.as_str(), "doc" | "pdf")
        && crate::sha256_hex(&self::bytes(path)?) != source_sha256
    {
        return Err("SOURCE_CHANGED_DURING_INDEXING");
    }
    if cache_word {
        if result["text"].as_str().is_none_or(|s| s.trim().is_empty()) {
            return Err("NO_SEARCHABLE_TEXT");
        }
        if result["text"].as_str().is_some_and(|s| s.len() > MAX_TEXT) {
            return Err("DOCUMENT_TEXT_LIMIT");
        }
        result["source_sha256"] = json!(source_sha256);
        result["status"] = json!("completed");
        result["owner"] = json!("rust.document.conversion");
        if cached["hit"] != true {
            external(
                &cache_request,
                Some(&serde_json::to_vec(&result).map_err(|_| "DOCUMENT_OUTPUT_FAILED")?),
            )?;
        }
    }
    if request["pipeline"] == "nodes" {
        return pipeline::prepare(
            request,
            &bytes,
            path,
            &suffix,
            &source_sha256,
            (!table && suffix != "pptx").then_some(&result),
        );
    }
    if result["text"]
        .as_str()
        .is_none_or(|text| text.len() > MAX_TEXT)
    {
        return Err("DOCUMENT_TEXT_LIMIT");
    }
    result["source_sha256"] = json!(source_sha256);
    result["owner"] = json!("rust.document.conversion");
    result["status"] = json!("completed");
    if serde_json::to_vec(&result)
        .map_err(|_| "DOCUMENT_OUTPUT_FAILED")?
        .len()
        > 30 * 1024 * 1024
    {
        return Err("DOCUMENT_TEXT_LIMIT");
    }
    Ok(result)
}

fn engineering(
    request: &Value,
    path: &Path,
    suffix: &str,
    external: &impl Fn(&Value, Option<&[u8]>) -> Result<Value>,
) -> Result<Value> {
    const MAX_SOURCE: u64 = 1024 * 1024 * 1024;
    if !path.is_absolute() {
        return Err("DOCUMENT_PATH_INVALID");
    }
    let metadata = std::fs::metadata(path).map_err(|_| "DOCUMENT_READ_FAILED")?;
    if !metadata.is_file() {
        return Err("DOCUMENT_READ_FAILED");
    }
    if metadata.len() > MAX_SOURCE {
        return Err("DOCUMENT_FILE_LIMIT");
    }
    let fingerprint = || {
        crate::files::fingerprint(&json!({"path":path,"include_mtime":true,"deny_writers":true}))
            .map_err(|code| match code {
                "CORE_FILE_CHANGED" => "SOURCE_CHANGED_DURING_INDEXING",
                _ => "DOCUMENT_READ_FAILED",
            })
    };
    let before = fingerprint()?;
    let hash = before["sha256"].as_str().ok_or("DOCUMENT_READ_FAILED")?;
    if request
        .get("source_sha256")
        .is_some_and(|value| value != hash)
    {
        return Err("SOURCE_CHANGED_DURING_INDEXING");
    }
    let mut input = request.clone();
    input["source_sha256"] = json!(hash);
    let decoded = external(&input, None)?;
    if fingerprint()? != before {
        return Err("SOURCE_CHANGED_DURING_INDEXING");
    }
    if suffix == "dwg"
        && request["folder_text_only"] == true
        && request["folder_dwg_search"] == true
    {
        let mut result = crate::engineering::native_dwg_search_content(&decoded)?;
        result["source_sha256"] = json!(hash);
        return Ok(result);
    }
    if suffix == "rvt"
        && request["folder_text_only"] == true
        && request["folder_rvt_search"] == true
    {
        return crate::engineering::native_rvt_search_content(
            path.file_name()
                .and_then(|name| name.to_str())
                .ok_or("DOCUMENT_PATH_INVALID")?,
            hash,
            &decoded,
        );
    }
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("DOCUMENT_PATH_INVALID")?;
    if let Some(question) = request["folder_question"]
        .as_str()
        .filter(|_| request["folder_text_only"] == true)
    {
        return crate::engineering::native_folder_original_content(
            filename, hash, &decoded, question,
        );
    }
    let mut content = crate::engineering::native_content(filename, hash, &decoded)?;
    if suffix == "rvt" {
        crate::engineering::rvt_inventory::save(request, hash, &decoded)?;
    }
    if request["pipeline"] == "nodes" {
        return pipeline::prepare(request, &[], path, suffix, hash, Some(&content));
    }
    content["source_sha256"] = json!(hash);
    content["status"] = json!("completed");
    content["owner"] = json!("rust.document.conversion");
    Ok(content)
}

fn json_error(code: &str) -> Option<&'static str> {
    [
        "JSON_INVALID",
        "JSON_READ_FAILED",
        "JSON_RECORD_LIMIT",
        "NO_SEARCHABLE_TEXT",
        "JSON_DEPTH_LIMIT",
        "JSON_NUMBER_INVALID",
    ]
    .into_iter()
    .find(|v| *v == code)
}

pub fn serve() -> Result<()> {
    serve_with(&|_| Err("DOCUMENT_NATIVE_READER_REQUIRED"))
}
pub fn serve_with(external: &impl Fn(&Value) -> Result<Value>) -> Result<()> {
    serve_requests(&|input| execute_with(input, external))
}
pub fn serve_with_parts(external: &impl Fn(&Value, Option<&[u8]>) -> Result<Value>) -> Result<()> {
    serve_requests(&|input| execute_with_parts(input, external))
}

pub(super) fn embedded_spreadsheet(bytes: &[u8], name: &str) -> Result<Value> {
    let path = Path::new(name);
    let suffix = path
        .extension()
        .and_then(|s| s.to_str())
        .ok_or("DOCX_EMBEDDED_OBJECT_UNSUPPORTED")?;
    let value = spreadsheet::read(
        bytes,
        suffix,
        path,
        &json!({"read_rows":20000,"full_table_max_cells":300000,"retain_single_row":true}),
    )?;
    if value["sheets"].as_array().is_none_or(|sheets| {
        sheets.iter().any(|s| {
            s["truncated"] == true
                || s["projected"] == true
                || s["missing_formula_cache"].as_u64().unwrap_or(0) > 0
        })
    }) {
        return Err("SPREADSHEET_LIMIT");
    }
    Ok(value)
}
pub fn serve_requests(handler: &impl Fn(&Value) -> Result<Value>) -> Result<()> {
    let mut input = BufReader::new(std::io::stdin().lock());
    let mut output = std::io::stdout().lock();
    loop {
        let mut frame = Vec::new();
        if input
            .by_ref()
            .take(8 * 1024 * 1024 + 1)
            .read_until(b'\n', &mut frame)
            .map_err(|_| "DOCUMENT_INPUT_FAILED")?
            == 0
        {
            return Ok(());
        }
        if frame.len() > 8 * 1024 * 1024 || !frame.ends_with(b"\n") {
            return Err("DOCUMENT_INPUT_LIMIT");
        }
        let envelope: Value =
            serde_json::from_slice(&frame).map_err(|_| "DOCUMENT_INPUT_INVALID")?;
        let result = match handler(&envelope["input"]) {
            Ok(value) => json!({"status":"completed","value":value}),
            Err(code) => {
                eprintln!(
                    "{}",
                    json!({"event":"document_conversion_failed","code":code})
                );
                json!({"status":"failed","code":code})
            }
        };
        serde_json::to_writer(
            &mut output,
            &json!({"request_id":envelope["request_id"],"result":result}),
        )
        .map_err(|_| "DOCUMENT_OUTPUT_FAILED")?;
        output
            .write_all(b"\n")
            .and_then(|_| output.flush())
            .map_err(|_| "DOCUMENT_OUTPUT_FAILED")?;
    }
}
