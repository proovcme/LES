//! Assemble a snapshot from the same structured rows shown in file cards.
use crate::{api, db, indexer, Workspace};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_FILES: usize = 1_024;
const MAX_ROWS: usize = 10_000;
const MAX_PROJECTED_BYTES: usize = 8 * 1024 * 1024;
const MAX_READ_BYTES: u64 = 512 * 1024 * 1024;
const MAX_COLUMNS: usize = 64;

pub fn known_kind(kind: &str) -> bool {
    matches!(kind, "all" | "sheet_register" | "specification" | "room_schedule" | "project_contents" | "calculation_table" | "cad_table")
}

pub struct Registry {
    pub revision: u64,
    pub total_files: usize,
    pub checked_files: usize,
    pub contributing_files: usize,
    pub partial_files: usize,
    pub invalid_files: usize,
    pub limited: bool,
    pub samples: Vec<String>,
    pub rows: Vec<RegistryRow>,
}

pub struct RegistryRow {
    pub kind: String,
    pub title: String,
    pub values: Vec<(String, String)>,
    pub origins: Vec<Origin>,
}

pub struct RegistryFile {
    pub id: i64,
    pub name: String,
    pub annotations: crate::model::FileAnnotations,
    sha: String,
    pdf: bool,
}

pub struct Origin {
    pub file: Arc<RegistryFile>,
    pub page: Option<u64>,
    pub label: String,
}

impl Origin {
    pub fn sha(&self) -> &str { &self.file.sha }

    pub fn path(&self) -> String {
        let RegistryFile { id, sha, pdf, .. } = self.file.as_ref();
        let base = format!("/folders/api/file/{id}/raw?sha256={sha}");
        if !pdf { return format!("{base}&attachment=true"); }
        self.page.map_or(base.clone(), |page| format!("{base}#page={page}"))
    }

    pub fn url(&self, port: u16) -> String {
        format!("http://127.0.0.1:{port}{}", self.path())
    }
}

fn cell(value: &Value) -> String {
    match value {
        Value::String(value) => value.trim().into(),
        Value::Null => String::new(),
        _ if value["formula_cache"] == "missing" => "Формула без сохранённого значения".into(),
        _ => value.to_string(),
    }
}

fn locator(value: &Value) -> String {
    [
        value["page"].as_u64().map(|n| format!("стр. {n}")),
        value["sheet"].as_str().map(|sheet| format!("лист «{sheet}»")),
        value["row"].as_u64().map(|n| format!("строка {n}")),
        value["handle"].as_str().map(|handle| format!("DWG {handle}")),
        value["element_id"].as_u64().map(|n| format!("ElementId {n}")),
        value["line"].as_u64().map(|n| format!("строка текста {n}")),
    ].into_iter().flatten().collect::<Vec<_>>().join(" · ")
}

fn row_values(columns: &[Value], row: &Value) -> Vec<(String, String)> {
    row["cells"].as_array().into_iter().flatten().enumerate()
        .map(|(n, value)| {
            let label = columns.get(n).and_then(Value::as_str).filter(|v| !v.trim().is_empty())
                .map_or_else(|| format!("Колонка {}", n + 1), |v| v.trim().to_owned());
            (label, cell(value))
        }).collect()
}

pub(crate) fn search_projection(data: &Value) -> String {
    let mut parts = Vec::new();
    for field in data["fields"].as_array().into_iter().flatten() {
        parts.push(cell(&field["label"]));
        parts.push(cell(&field["value"]));
    }
    for table in data["tables"].as_array().into_iter().flatten() {
        parts.push(cell(&table["title"]));
        parts.extend(table["columns"].as_array().into_iter().flatten().map(cell));
        for row in table["rows"].as_array().into_iter().flatten() {
            parts.extend(row["cells"].as_array().into_iter().flatten().map(cell));
        }
    }
    parts.join("\n")
}

pub(crate) fn matching_rows(
    data: &Value, query: &str, stem: Option<fn(&str) -> Option<String>>,
) -> Vec<Value> {
    let tokens: Vec<_> = db::search_terms(query).map(str::to_lowercase).filter_map(|word| {
        let literal = word.chars().any(|ch| ch.is_numeric());
        let variant = if literal { Some(word.clone()) }
            else if word.chars().count() >= 3 { stem.map_or_else(|| Some(word.clone()), |read| read(&word)) }
            else { None };
        Some((word, variant?, literal))
    }).collect();
    if tokens.is_empty() { return Vec::new(); }
    let mut ranked = Vec::new();
    for (table_no, table) in data["tables"].as_array().into_iter().flatten().enumerate() {
        let Some(kind) = table["kind"].as_str().filter(|kind| known_kind(kind) && *kind != "all") else { continue; };
        let title = table["title"].as_str().filter(|title| !title.is_empty()).unwrap_or_else(|| kind_title(kind));
        let columns = table["columns"].as_array().map(Vec::as_slice).unwrap_or_default();
        for (row_no, row) in table["rows"].as_array().into_iter().flatten().enumerate() {
            let values = row_values(columns, row);
            let contents = values.iter().map(|(_,value)| value.as_str()).collect::<Vec<_>>().join(" ").to_lowercase();
            let mut weight = 0;
            let mut missing_identifier = false;
            for (term, variant, literal) in &tokens {
                let mut words = contents.split(|ch: char| !ch.is_alphanumeric() && !matches!(ch, '-' | '_'));
                let found = words.any(|word| word == term || !literal && variant.chars().count() >= 4 && word.starts_with(variant));
                missing_identifier |= *literal && !found;
                weight += usize::from(found) * if *literal { 4 } else { 1 };
            }
            if missing_identifier || weight == 0 { continue; }
            let location = if row["source"].is_object() { &row["source"] } else { &table["source"] };
            let fields = values.iter().filter(|(_,value)| !value.is_empty())
                .map(|(label,value)| format!("{label} — {value}")).collect::<Vec<_>>().join(" · ");
            // Keep the full cell text in the registry. Very wide rows are already
            // bounded by the ordinary context packing in chat.
            let excerpt = format!("{title}\n{fields}");
            ranked.push((weight, json!({
                "index":row_no+1,"text":excerpt,"locator":locator(location),"page":location["page"],
                "sheet":location["sheet"],"row":location["row"],"section_address":format!("registry/{}:{}",table_no+1,row_no+1),
            })));
        }
    }
    ranked.sort_by(|left,right| right.0.cmp(&left.0));
    ranked.into_iter().take(2).map(|(_, value)| value).collect()
}

fn rejected(registry: &mut Registry, name: String) {
    registry.invalid_files += 1;
    if registry.samples.len() < 5 { registry.samples.push(name); }
}

impl Workspace {
    pub fn project_registry(&self, kind: &str) -> Result<Registry, &'static str> {
        self.collect_project_registry(kind, true)
    }

    pub fn indexed_project_registry(&self) -> Result<Registry, &'static str> {
        self.collect_project_registry("all", false)
    }

    fn collect_project_registry(&self, kind: &str, verify_originals: bool) -> Result<Registry, &'static str> {
        let generation = self.generation();
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut registry = Registry {
            revision: generation, total_files: 0, checked_files: 0, contributing_files: 0,
            partial_files: 0, invalid_files: 0, limited: false, samples: Vec::new(), rows: Vec::new(),
        };
        let mut seen = HashMap::new();
        let mut last_id = 0;
        let mut projected_bytes = 0;
        let mut read_bytes = 0;
        'files: loop {
            let (totals, batch) = api::registry_batch(&self.0, generation, last_id)?;
            if let Some(totals) = totals {
                registry.total_files = totals.files;
                registry.invalid_files = totals.unread;
                registry.samples = totals.examples;
            }
            if batch.is_empty() { break; }
            for api::RegistryInput { id, name, ext, data, partial, annotations } in batch {
                if registry.checked_files >= MAX_FILES || Instant::now() >= deadline {
                    registry.limited = true;
                    break 'files;
                }
                last_id = id;
                registry.checked_files += 1;
                let Ok(data) = serde_json::from_str::<Value>(&data) else {
                    rejected(&mut registry, name);
                    continue;
                };
                if partial || data["projection_truncated"] == true { registry.partial_files += 1; }
                let tables: Vec<_> = data["tables"].as_array().into_iter().flatten()
                    .filter(|table| table["kind"].as_str().is_some_and(|table_kind|
                        known_kind(table_kind) && table_kind != "all" && (kind == "all" || kind == table_kind)))
                    .filter(|table| table["rows"].as_array().is_some_and(|rows| !rows.is_empty()))
                    .collect();
                if tables.is_empty() { continue; }
                let Ok((path, _, stamp)) = self.indexed_original(id, generation) else {
                    rejected(&mut registry, name);
                    continue;
                };
                let max_file = if ext == "pdf" { 512 } else { 64 } * 1024 * 1024;
                if stamp.0 > max_file {
                    rejected(&mut registry, name);
                    continue;
                }
                read_bytes += stamp.0;
                if read_bytes > MAX_READ_BYTES {
                    registry.limited = true;
                    break 'files;
                }
                let sha = data["source_sha256"].as_str().filter(|sha|
                    sha.len() == 64 && sha.bytes().all(|v| v.is_ascii_hexdigit()))
                    .filter(|expected| !verify_originals
                        || indexer::sha256_file(&path).as_deref() == Some(*expected)
                            && api::source_stamp(&path).ok() == Some(stamp));
                let Some(sha) = sha else {
                    rejected(&mut registry, name);
                    continue;
                };
                registry.contributing_files += 1;
                let file = Arc::new(RegistryFile { id, name, annotations, sha: sha.to_owned(), pdf: ext == "pdf" });
                for table in tables {
                    let kind = table["kind"].as_str().unwrap_or_default();
                    let title = table["title"].as_str().unwrap_or_default();
                    let columns = table["columns"].as_array().map(Vec::as_slice).unwrap_or_default();
                    for row in table["rows"].as_array().into_iter().flatten() {
                        let values = row_values(columns, row);
                        if values.iter().all(|(_, value)| value.is_empty()) { continue; }
                        let source = if row["source"].is_object() { &row["source"] } else { &table["source"] };
                        let origin = Origin { file: file.clone(), page: source["page"].as_u64(), label: locator(source) };
                        // Literal equality preserves conflicting values and all source locations.
                        let key = serde_json::to_string(&(kind, title, columns, &row["cells"])).map_err(|_| "FOLDER_UNAVAILABLE")?;
                        projected_bytes += key.len() + file.name.len() + origin.label.len()
                            + file.annotations.summary.len() + file.annotations.topics.iter().map(String::len).sum::<usize>() + 200;
                        if projected_bytes > MAX_PROJECTED_BYTES {
                            registry.limited = true;
                            break 'files;
                        }
                        if let Some(&n) = seen.get(&key) {
                            let existing: &mut RegistryRow = &mut registry.rows[n];
                            existing.origins.push(origin);
                        } else {
                            if registry.rows.len() >= MAX_ROWS {
                                registry.limited = true;
                                break 'files;
                            }
                            seen.insert(key, registry.rows.len());
                            registry.rows.push(RegistryRow {
                                kind: kind.into(), title: title.into(), values, origins: vec![origin],
                            });
                        }
                    }
                }
            }
        }
        registry.rows.sort_by(|left, right|
            (&left.kind, &left.title, &left.values).cmp(&(&right.kind, &right.title, &right.values)));
        if !self.is_current_generation(generation) { return Err("FOLDER_SOURCE_CHANGED"); }
        Ok(registry)
    }
}

fn csv_cell(csv: &mut String, value: &str) {
    csv.push('"');
    // Spreadsheet apps otherwise evaluate untrusted cell values on open.
    let trimmed = value.trim_start_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}');
    let number = trimmed.parse::<f64>().is_ok_and(f64::is_finite);
    if trimmed.starts_with(['=', '@', '＝', '＋', '－', '＠'])
        || trimmed.starts_with(['+', '-']) && !number || value.starts_with(['\t', '\r', '\n'])
    {
        csv.push('\'');
    }
    for ch in value.chars() {
        if ch == '"' { csv.push('"'); }
        csv.push(ch);
    }
    csv.push_str("\";");
}

impl Registry {
    pub fn csv(&self, port: u16) -> String {
        let mut columns = BTreeMap::<(&str, usize), usize>::new();
        for row in &self.rows {
            let mut used = HashMap::new();
            for (label, _) in &row.values {
                let count = used.entry(label.as_str()).or_insert(0);
                if columns.len() < MAX_COLUMNS {
                    let next = columns.len();
                    columns.entry((label, *count)).or_insert(next);
                }
                *count += 1;
            }
        }
        let mut headers = vec![String::new(); columns.len()];
        for (&(label, count), &index) in &columns {
            headers[index] = if count == 0 { label.to_owned() } else { format!("{label} ({})", count + 1) };
        }
        let mut csv = String::from("\u{feff}");
        for title in ["Вид", "Таблица"].into_iter().chain(headers.iter().map(String::as_str))
            .chain(["Дополнительные поля", "Файлы", "Адреса", "Оригиналы", "Краткое содержание файлов", "Темы файлов"]) {
            csv_cell(&mut csv, title);
        }
        csv.pop();
        csv.push_str("\r\n");
        for row in &self.rows {
            let mut values = vec![""; columns.len()];
            let mut used = HashMap::new();
            let mut remaining = Vec::new();
            for (label, value) in &row.values {
                let count = used.entry(label.as_str()).or_insert(0);
                if let Some(&index) = columns.get(&(label, *count)) { values[index] = value; }
                else { remaining.push(format!("{label} — {value}")); }
                *count += 1;
            }
            csv_cell(&mut csv, kind_title(&row.kind));
            csv_cell(&mut csv, &row.title);
            for value in values { csv_cell(&mut csv, value); }
            csv_cell(&mut csv, &remaining.join("\n"));
            for values in [
                row.origins.iter().map(|source| source.file.name.clone()).collect::<Vec<_>>(),
                row.origins.iter().map(|source| source.label.clone()).collect(),
                row.origins.iter().map(|source| source.url(port)).collect(),
                row.origins.iter().map(|source| source.file.annotations.summary.clone()).collect(),
                row.origins.iter().map(|source| {
                    if source.file.annotations.topics.is_empty() {
                        source.file.annotations.suggested_topic.clone().unwrap_or_default()
                    } else { source.file.annotations.topics.join(", ") }
                }).collect(),
            ] { csv_cell(&mut csv, &values.join("\n")); }
            csv.pop();
            csv.push_str("\r\n");
        }
        csv
    }

    pub fn receipt(csv: &str) -> String {
        format!("{:x}", Sha256::digest(csv.as_bytes()))
    }

    pub fn download_url(&self, kind: &str, csv: &str) -> String {
        let receipt = Self::receipt(csv);
        format!("/folders/api/project-registry.csv?kind={kind}&revision={}&sha256={receipt}", self.revision)
    }
}

pub fn kind_title(kind: &str) -> &'static str {
    match kind {
        "sheet_register" => "Ведомость листов",
        "specification" => "Спецификация",
        "room_schedule" => "Экспликация помещений",
        "project_contents" => "Состав проекта",
        "calculation_table" => "Расчётная таблица",
        "cad_table" => "Таблица DWG",
        _ => "Сводный реестр",
    }
}
