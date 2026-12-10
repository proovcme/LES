//! Literal fields and table rows from already decoded project documents.
use serde_json::{json, Value};

const MAX_FIELDS: usize = 96;
const MAX_TABLES: usize = 24;
const MAX_ROWS: usize = 512;
const MAX_COLUMNS: usize = 32;
const MAX_CELL_CHARS: usize = 1024;
const MAX_PROJECTION_BYTES: usize = 256 * 1024;

#[derive(Default)]
pub struct ProjectData {
    fields: Vec<Value>,
    tables: Vec<Value>,
    rows: usize,
    bytes: usize,
    truncated: bool,
}

pub struct PdfGridRow {
    pub cells: Vec<String>,
    pub columns: Vec<(f64, f64)>,
}

fn label_key(value: &str) -> String {
    value
        .trim()
        .to_lowercase()
        .replace('ё', "е")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn field_kind(key: &str) -> Option<&'static str> {
    Some(match key {
        "адрес объекта"
        | "адрес строительства"
        | "строительный адрес"
        | "местоположение объекта"
        | "место строительства"
        | "project address"
        | "site address"
        | "адрес площадки" => "project_address",
        "наименование объекта"
        | "наименование объекта строительства"
        | "название объекта"
        | "наименование проекта"
        | "project name"
        | "object name" => "project_name",
        "шифр проекта"
        | "номер проекта"
        | "обозначение проекта"
        | "project number"
        | "project code" => "project_code",
        "раздел"
        | "раздел проекта"
        | "раздел проектной документации"
        | "марка комплекта"
        | "код раздела"
        | "discipline" => "section",
        "наименование листа" | "название листа" | "sheet name" | "sheet title" => {
            "sheet_title"
        }
        "номер листа" | "лист" | "sheet number" | "sheet no" => "sheet_number",
        _ => return None,
    })
}

pub fn table_kind(title: &str, headers: &[String]) -> Option<&'static str> {
    let title = label_key(title);
    let title = title
        .strip_prefix("таблица ")
        .and_then(|label| {
            let (number, title) = label.split_once(' ')?;
            number
                .bytes()
                .all(|ch| ch.is_ascii_digit())
                .then_some(title)
        })
        .unwrap_or(&title);
    if title.starts_with("состав проектной документации")
        || title.starts_with("состав проекта")
        || title.starts_with("состав рабочей документации")
    {
        return Some("project_contents");
    }
    if title.starts_with("ведомость рабочих чертежей")
        || title.starts_with("ведомость листов")
        || title.starts_with("перечень листов")
    {
        return Some("sheet_register");
    }
    if title.starts_with("экспликация помещений") {
        return Some("room_schedule");
    }
    if title == "спецификация" || title.starts_with("спецификация ") {
        return Some("specification");
    }
    if title.starts_with("расчет ")
        || title.starts_with("расчетная таблица")
        || title.starts_with("расчеты ")
    {
        return Some("calculation_table");
    }
    let columns: Vec<_> = headers.iter().map(|column| label_key(column)).collect();
    let any = |test: fn(&str) -> bool| columns.iter().any(|column| test(column));
    let name = any(|s| s == "наименование" || s.starts_with("наименование "));
    let code = any(|s| matches!(s, "шифр" | "обозначение" | "код" | "номер раздела"));
    let room = any(|s| {
        matches!(
            s,
            "помещение" | "номер помещения" | "помещения" | "номер комнат"
        )
    });
    let area = any(|s| s.starts_with("площадь"));
    let section = any(|s| matches!(s, "раздел" | "марка раздела" | "номер раздела"));
    let sheet = any(|s| matches!(s, "лист" | "номер листа" | "sheet number"));
    let quantity = any(|s| {
        matches!(s, "количество" | "кол во" | "кол" | "quantity")
            || s.starts_with("количество ")
            || s.starts_with("кол во ")
    });
    let unit = any(unit_label);
    if section && code && name {
        Some("project_contents")
    } else if sheet && name {
        Some("sheet_register")
    } else if room && area && name {
        Some("room_schedule")
    } else if any(|s| s.starts_with("расчетная ") || s.starts_with("расчетный "))
    {
        Some("calculation_table")
    } else if quantity && unit && (name || any(|s| matches!(s, "item" | "description" | "name"))) {
        Some("specification")
    } else {
        None
    }
}

fn unit_label(key: &str) -> bool {
    matches!(key, "ед" | "единица" | "unit")
        || key.starts_with("ед изм")
        || key.starts_with("единица измерения")
}

impl ProjectData {
    pub fn resume_pdf(value: Option<&Value>) -> Self {
        let Some(value) = value else {
            return Self::default();
        };
        let fields = value["fields"].as_array().cloned().unwrap_or_default();
        let tables = value["tables"].as_array().cloned().unwrap_or_default();
        let rows = tables
            .iter()
            .filter_map(|table| table["rows"].as_array())
            .map(Vec::len)
            .sum();
        let bytes = fields
            .iter()
            .chain(&tables)
            .map(|value| value.to_string().len())
            .sum();
        Self {
            fields,
            tables,
            rows,
            bytes,
            truncated: value["projection_truncated"] == true,
        }
    }

    fn admit(&mut self, value: &Value) -> bool {
        let next = self.bytes.saturating_add(value.to_string().len());
        if next > MAX_PROJECTION_BYTES {
            self.truncated = true;
            return false;
        }
        self.bytes = next;
        true
    }

    fn field(&mut self, label: &str, raw: &Value, source: Value) {
        if let Some(kind) = field_kind(&label_key(label)) {
            self.add(kind, label, raw, source);
        }
    }

    fn add(&mut self, kind: &str, label: &str, raw: &Value, source: Value) {
        let value = match raw {
            Value::String(value) => {
                let value = value.trim();
                if value.is_empty() || matches!(value, "-" | "—") {
                    return;
                }
                Value::String(self.bounded(value))
            }
            Value::Number(_) | Value::Bool(_) => raw.clone(),
            _ => return,
        };
        let field = json!({"kind":kind,"label":label,"value":value,"source":source});
        if self.fields.contains(&field) {
            return;
        }
        if self.fields.len() == MAX_FIELDS {
            self.truncated = true;
        } else if self.admit(&field) {
            self.fields.push(field);
        }
    }

    fn bounded(&mut self, value: &str) -> String {
        let mut chars = value.chars();
        let text = chars.by_ref().take(MAX_CELL_CHARS).collect();
        self.truncated |= chars.next().is_some();
        text
    }

    fn table(
        &mut self,
        kind: &str,
        title: &str,
        headers: &[String],
        rows: impl IntoIterator<Item = (Value, Vec<Value>)>,
        source: Value,
    ) {
        let existing = source["table"].as_str().and_then(|id| {
            self.tables
                .iter()
                .position(|table| table["source"]["table"] == id)
        });
        if (existing.is_none() && self.tables.len() == MAX_TABLES) || self.rows == MAX_ROWS {
            self.truncated = true;
            return;
        }
        self.truncated |= headers.len() > MAX_COLUMNS;
        let width = headers.len().min(MAX_COLUMNS);
        let headers: Vec<_> = headers
            .iter()
            .take(width)
            .map(|column| self.bounded(column))
            .collect();
        let title = self.bounded(title);
        let mut table =
            json!({"kind":kind,"title":title,"columns":headers,"rows":[],"source":source});
        if existing.is_none() && !self.admit(&table) {
            return;
        }
        let mut kept = Vec::new();
        for (locator, cells) in rows {
            if self.rows == MAX_ROWS {
                self.truncated = true;
                break;
            }
            self.truncated |= cells.len() > MAX_COLUMNS;
            let cells: Vec<_> = cells
                .iter()
                .take(width)
                .map(|cell| match cell {
                    Value::String(value) => json!(self.bounded(value)),
                    Value::Number(_) | Value::Bool(_) | Value::Null => cell.clone(),
                    // Spreadsheet conversion marks formulas whose result was never saved.
                    _ if cell["formula_cache"] == "missing" => json!({"formula_cache":"missing"}),
                    _ => Value::Null,
                })
                .collect();
            let row = json!({"source":locator,"cells":cells});
            if !self.admit(&row) {
                break;
            }
            kept.push(row);
            self.rows += 1;
        }
        if let Some(index) = existing {
            self.tables[index]["rows"]
                .as_array_mut()
                .unwrap()
                .extend(kept);
        } else {
            table["rows"] = json!(kept);
            self.tables.push(table);
        }
    }

    pub fn read_page(&mut self, page: u64, text: &str, grid: &[PdfGridRow]) {
        extract_text(text, self, Some(page));
        let titles = text
            .lines()
            .map(str::trim)
            .filter_map(|line| {
                table_kind(line, &[])
                    .filter(|_| line.chars().count() <= 160)
                    .map(|kind| (kind, line))
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        let mut index = 0;
        while let Some(header) = grid.get(index) {
            let cells = &header.cells;
            if let [label, value] = cells.as_slice() {
                self.field(
                    label,
                    &json!(value),
                    json!({"page":page,"row":index+1,"column":2}),
                );
            }
            let kind = table_kind("", cells).or_else(|| {
                (titles.len() == 1
                    && titles.contains_key("specification")
                    && cells.len() >= 4
                    && cells
                        .iter()
                        .any(|cell| label_key(cell).starts_with("наименование"))
                    && cells.iter().any(|cell| unit_label(&label_key(cell))))
                .then_some("specification")
            });
            if let Some(kind) = kind {
                let start = index + 1;
                let mut end = start;
                let mut rows = Vec::new();
                while let Some(row) = grid.get(end) {
                    if same_pdf_columns(&header.columns, &row.columns) {
                        if let Some(next_kind) = table_kind("", &row.cells) {
                            if next_kind != kind || row.cells != *cells {
                                break;
                            }
                        } else if row.cells.iter().any(|cell| !cell.trim().is_empty())
                            && !(end == start
                                && kind == "specification"
                                && row.cells.iter().enumerate().all(|(column, cell)| {
                                    cell.trim().parse::<usize>().ok() == Some(column + 1)
                                }))
                        {
                            let values = row
                                .cells
                                .iter()
                                .map(|cell| {
                                    if cell.is_empty() {
                                        Value::Null
                                    } else {
                                        json!(cell)
                                    }
                                })
                                .collect();
                            rows.push((json!({"page":page,"row":end+1}), values));
                        }
                    } else if !pdf_group_band(&header.columns, &row.columns) {
                        break;
                    }
                    end += 1;
                }
                if !rows.is_empty() {
                    self.table(
                        kind,
                        titles.get(kind).copied().unwrap_or(""),
                        cells,
                        rows,
                        json!({"page":page,"row":index+1}),
                    );
                    index = end;
                    continue;
                }
            }
            index += 1;
        }
    }

    pub fn finish(self) -> Value {
        json!({"schema":"les.project-data.v1","fields":self.fields,"tables":self.tables,
            "projection_truncated":self.truncated})
    }
}

fn same_pdf_columns(left: &[(f64, f64)], right: &[(f64, f64)]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|((a, b), (c, d))| (a - c).abs() <= 2. && (b - d).abs() <= 2.)
}

fn pdf_group_band(header: &[(f64, f64)], row: &[(f64, f64)]) -> bool {
    match (header.first(), header.last(), row) {
        (Some((left, _)), Some((_, right)), [(a, b)]) => {
            (left - a).abs() <= 2. && (right - b).abs() <= 2.
        }
        _ => false,
    }
}

fn table_cells(line: &str) -> Option<Vec<String>> {
    let line = line.trim();
    if !line.starts_with('|') || !line.ends_with('|') || line.len() < 3 {
        return None;
    }
    let columns = line[1..line.len() - 1]
        .split('|')
        .map(|cell| cell.trim().replace("&#124;", "|"))
        .collect::<Vec<_>>();
    (columns.len() >= 2).then_some(columns)
}

fn page_marker(line: &str) -> Option<u64> {
    let page = line
        .strip_prefix("## Page ")
        .or_else(|| line.strip_prefix("## Стр. "))?;
    page.split_whitespace().next()?.parse().ok()
}

fn extract_text(input: &str, out: &mut ProjectData, physical_page: Option<u64>) {
    let lines: Vec<_> = input.lines().collect();
    let mut page = physical_page;
    let mut heading = "";
    let mut index = 0;
    while let Some(line) = lines.get(index).map(|line| line.trim()) {
        let locator = json!({"page":page,"line":index+1});
        if let Some(number) = page_marker(line) {
            page = physical_page.or(Some(number));
            heading = "";
            index += 1;
            continue;
        }
        if line.starts_with('#') {
            heading = line.trim_start_matches('#').trim();
        } else {
            let (label, value) = line
                .split_once(':')
                .or_else(|| line.split_once(" — "))
                .unwrap_or((line, ""));
            let label = label.trim().trim_matches('*');
            let value = value.trim().trim_matches('*');
            if field_kind(&label_key(label)).is_some() && value.is_empty() {
                if let Some(next) = lines.get(index + 1).map(|line| line.trim()).filter(|next| {
                    !next.is_empty()
                        && !next.starts_with(['#', '|'])
                        && !next.contains(':')
                        && field_kind(&label_key(next)).is_none()
                }) {
                    out.field(
                        label,
                        &json!(next),
                        json!({"page":page,"line":index+1,"value_line":index+2}),
                    );
                    index += 2;
                    continue;
                }
            } else if !value.is_empty() {
                out.field(label, &json!(value), locator.clone());
            }
        }
        if let Some(mut headers) = table_cells(line) {
            let separator = lines.get(index + 1).and_then(|line| table_cells(line));
            if separator.is_some_and(|row| {
                row.len() == headers.len()
                    && row.iter().all(|cell| {
                        cell.contains('-') && cell.chars().all(|c| matches!(c, '-' | ':' | ' '))
                    })
            }) {
                let mut row_start = index + 2;
                let mut end = row_start;
                while lines
                    .get(end)
                    .is_some_and(|line| table_cells(line).is_some())
                {
                    end += 1;
                }
                // Word can export an unmarked header as the first data row.
                // Promote it only if the generated header is empty and the
                // saved column labels identify a known table on their own.
                if headers.iter().all(String::is_empty) && row_start < end {
                    if let Some(candidate) = table_cells(lines[row_start]).filter(|candidate| {
                        candidate.len() == headers.len() && table_kind("", candidate).is_some()
                    }) {
                        headers = candidate;
                        row_start += 1;
                    }
                }
                if headers.len() == 2 {
                    for row in row_start..end {
                        let cells = table_cells(lines[row]).unwrap();
                        if let [label, value] = cells.as_slice() {
                            out.field(
                                label,
                                &json!(value),
                                json!({"page":page,"line":row+1,"column":2}),
                            );
                        }
                    }
                }
                if let Some(kind) = table_kind(heading, &headers) {
                    let rows = (row_start..end).map(|row| {
                        (
                            json!({"page":page,"line":row+1}),
                            table_cells(lines[row])
                                .unwrap()
                                .into_iter()
                                .map(|cell| {
                                    if cell.is_empty() {
                                        Value::Null
                                    } else {
                                        json!(cell)
                                    }
                                })
                                .collect(),
                        )
                    });
                    out.table(kind, heading, &headers, rows, locator);
                }
                index = end;
                continue;
            }
            if headers.len() == 2 {
                out.field(&headers[0], &json!(headers[1]), locator);
            }
        }
        index += 1;
    }
}

fn extract_sheet(sheet: &Value, out: &mut ProjectData) {
    let Some(headers) = sheet["headers"].as_array() else {
        return;
    };
    let headers: Vec<_> = headers
        .iter()
        .map(|header| header.as_str().unwrap_or("").to_owned())
        .collect();
    let name = sheet["sheet_name"].as_str().unwrap_or("");
    let rows = sheet["rows"].as_array().into_iter().flatten();
    for (index, row) in rows.clone().enumerate() {
        let source = json!({"sheet":name,"row":sheet["row_numbers"][index],"column":2});
        if let Some(key) = row[0].as_str() {
            out.field(key, &row[1], source);
        }
    }
    if let Some(kind) = table_kind(name, &headers) {
        out.table(
            kind,
            name,
            &headers,
            rows.enumerate().filter_map(|(i, row)| {
                Some((
                    json!({"sheet":name,"row":sheet["row_numbers"][i]}),
                    row.as_array()?.clone(),
                ))
            }),
            json!({"sheet":name,"row":sheet["header_row"]}),
        );
    }
}

fn observe_object(data: &mut ProjectData, object: &Value) {
    let source = json!({"section":object["section"],"native_id":object["native_id"],
        "handle":object["identifiers"]["handle"],"element_id":object["identifiers"]["element_id"]});
    let properties = &object["properties"];
    if object["section"] == "layouts" {
        data.add(
            "layout_name",
            "Вкладка DWG",
            &properties["layoutName"],
            source.clone(),
        );
    }
    if object["section"] == "project_info" {
        for (key, kind) in [
            ("m_projectName", "project_name"),
            ("m_projectNumber", "project_code"),
            ("m_projectAddress", "project_address"),
        ] {
            data.add(
                kind,
                field_label(kind).unwrap(),
                &properties[key],
                source.clone(),
            );
        }
    }
    // A view name is a sheet title only when its saved record has a sheet number.
    if properties["m_sheetNumber"]
        .as_str()
        .is_some_and(|number| !number.trim().is_empty())
    {
        data.add(
            "sheet_number",
            "Номер листа",
            &properties["m_sheetNumber"],
            source.clone(),
        );
        let title = properties.get("m_viewName").unwrap_or(&object["name"]);
        data.add("sheet_title", "Наименование листа", title, source.clone());
    }
    if object["section"] == "schedules" {
        data.add(
            "schedule_name",
            "Наименование ведомости Revit",
            &object["name"],
            source.clone(),
        );
    }
    if let Some(tag) = properties["tag"].as_str() {
        data.field(tag, &properties["text"], source.clone());
    }
    for attribute in properties["attributes"].as_array().into_iter().flatten() {
        if let Some(label) = attribute["tag"].as_str() {
            let mut field_source = source.clone();
            if attribute["handle"].is_string() {
                field_source["handle"] = attribute["handle"].clone();
            }
            data.field(label, &attribute["value"], field_source);
        }
    }
    for parameter in object["saved_parameters"].as_array().into_iter().flatten() {
        if let Some(label) = parameter["name"].as_str() {
            data.field(label, &parameter["value"], source.clone());
        }
    }
    if let Some(line) = properties["text"].as_str() {
        if let Some((label, value)) = line.split_once(':') {
            data.field(label, &json!(value), source.clone());
        }
    }
    let row = &object["dwg_table_row"];
    if let Some(cells) = row["cells"].as_array() {
        let headers: Vec<_> = cells
            .iter()
            .map(|cell| cell["heading"].as_str().unwrap_or("").to_owned())
            .collect();
        let cells = cells
            .iter()
            .map(|cell| {
                cell["text"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map_or(Value::Null, |value| json!(value))
            })
            .collect::<Vec<_>>();
        let title = row["table_name"]
            .as_str()
            .or_else(|| row["title"].as_str())
            .unwrap_or("");
        let kind = table_kind(title, &headers).or_else(|| {
            matches!(
                row["method"].as_str(),
                Some("native" | "table_block" | "table_definition")
            )
            .then_some("cad_table")
        });
        if let Some(kind) = kind {
            let locator = json!({"native_id":object["native_id"],"row":row["row"],"table":row["table_handle"]});
            let table_source = json!({"table":row["table_handle"],"handle":row["table_handle"],"sheet":object["drawing_sheet"]["name"],
                "method":row["method"]});
            data.table(
                kind,
                title,
                &headers,
                std::iter::once((locator, cells)),
                table_source,
            );
        }
    }
}

pub(crate) fn engineering_object(object: &Value) -> Value {
    engineering_objects(std::iter::once(object))
}

pub(crate) fn engineering_objects<'a>(objects: impl IntoIterator<Item = &'a Value>) -> Value {
    let mut data = ProjectData::default();
    for object in objects {
        observe_object(&mut data, object);
    }
    data.finish()
}

pub fn is_empty(value: &Value) -> bool {
    ["fields", "tables"]
        .iter()
        .all(|key| value[key].as_array().is_none_or(Vec::is_empty))
}

pub fn index_summary(value: &Value) -> Option<Value> {
    if is_empty(value) {
        return None;
    }
    let fields = value["fields"]
        .as_array()
        .into_iter()
        .flatten()
        .take(12)
        .collect::<Vec<_>>();
    let table_types = value["tables"]
        .as_array()
        .into_iter()
        .flatten()
        .take(12)
        .map(|table| &table["kind"])
        .collect::<Vec<_>>();
    Some(json!({"fields":fields,"table_types":table_types}))
}

pub fn field_label(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "project_address" => "Адрес объекта",
        "project_name" => "Наименование объекта",
        "project_code" => "Шифр проекта",
        "section" => "Раздел проекта",
        "sheet_title" => "Наименование листа",
        "sheet_number" => "Номер листа",
        "layout_name" => "Вкладка DWG",
        "schedule_name" => "Наименование ведомости Revit",
        _ => return None,
    })
}

pub fn table_label(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "project_contents" => "Состав проекта",
        "sheet_register" => "Ведомость листов",
        "room_schedule" => "Экспликация помещений",
        "specification" => "Спецификация",
        "calculation_table" => "Расчётная таблица",
        "cad_table" => "Таблица DWG",
        _ => return None,
    })
}

/// Accept reader output. All locators describe the saved representation, not
/// inferred coordinates, design authority, or calculated quantities.
pub fn extract(document: &Value) -> Value {
    let mut data = ProjectData::default();
    if let Some(cards) = document["engineering_cards"].as_array() {
        for card in cards {
            let part = &card["project_data"];
            for field in part["fields"].as_array().into_iter().flatten() {
                data.add(
                    field["kind"].as_str().unwrap_or(""),
                    field["label"].as_str().unwrap_or(""),
                    &field["value"],
                    field["source"].clone(),
                );
            }
            for table in part["tables"].as_array().into_iter().flatten() {
                let headers = table["columns"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|column| column.as_str().map(str::to_owned))
                    .collect::<Vec<_>>();
                let rows = table["rows"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|row| {
                        Some((row["source"].clone(), row["cells"].as_array()?.clone()))
                    });
                data.table(
                    table["kind"].as_str().unwrap_or(""),
                    table["title"].as_str().unwrap_or(""),
                    &headers,
                    rows,
                    table["source"].clone(),
                );
            }
            data.truncated |= part["projection_truncated"] == true;
        }
    } else if let Some(sheets) = document["sheets"]
        .as_array()
        .filter(|sheets| sheets.iter().any(|sheet| sheet["headers"].is_array()))
    {
        for sheet in sheets {
            extract_sheet(sheet, &mut data);
        }
    } else if let Some(text) = document["text"].as_str() {
        extract_text(text, &mut data, None);
    }
    data.finish()
}

pub fn from_text(text: &str) -> Value {
    let mut data = ProjectData::default();
    extract_text(text, &mut data, None);
    data.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_specification_crosses_a_verified_merged_band_without_mixing_grids() {
        let columns = [(0., 10.), (10., 50.), (50., 70.), (70., 90.)];
        let row = |cells: &[&str], columns: &[(f64, f64)]| PdfGridRow {
            cells: cells.iter().map(|cell| (*cell).to_owned()).collect(),
            columns: columns.to_vec(),
        };
        let grid = [
            row(
                &["Поз.", "Наименование", "Ед.", "Количество, шт."],
                &columns,
            ),
            row(&["Подраздел"], &[(0., 90.)]),
            row(&["1", "Датчик", "шт.", "2"], &columns),
            row(
                &["2", "Чужая сетка", "шт.", "7"],
                &[(0., 30.), (30., 50.), (50., 70.), (70., 90.)],
            ),
        ];
        let mut data = ProjectData::default();
        data.read_page(12, "Спецификация", &grid);
        let data = data.finish();
        let table = &data["tables"][0];
        assert_eq!(table["kind"], "specification");
        assert_eq!(
            table["rows"],
            json!([{"source":{"page":12,"row":3},"cells":["1","Датчик","шт.","2"]}])
        );
    }

    #[test]
    fn keeps_pdf_physical_page_separate_from_sheet_and_rejects_unscoped_address() {
        let data = from_text(
            "## Page 7\nАдрес: контакты подрядчика\nЛист\nА-09\nНаименование листа: План\n\n## Page 8\nАдрес объекта: Тестовая, 12\n",
        );
        let records = data["fields"].as_array().unwrap();
        assert_eq!(records.len(), 3);
        assert_eq!(
            (
                records[0]["source"]["page"].as_u64(),
                records[0]["value"].as_str()
            ),
            (Some(7), Some("А-09"))
        );
        assert_eq!(records[1]["kind"], "sheet_title");
        assert_eq!(records[2]["source"]["page"], 8);
        assert_eq!(records[2]["kind"], "project_address");
    }

    #[test]
    fn binds_saved_cad_attributes_and_grouped_table_rows_to_exact_handles() {
        let row = |handle: &str, number: u64| {
            engineering_object(&json!({
                "native_id":handle,"section":"dwg_table_rows","drawing_sheet":{"name":"Чертёж"},
                "properties":{"attributes":[{"tag":"PROJECT_ADDRESS","value":"Тестовая, 12","handle":"ATTR-2"}]},
                "dwg_table_row":{"table_handle":"TAB-1","title":"Экспликация помещений","row":number,"method":"native",
                    "cells":[{"heading":"Номер помещения","text":"101"},{"heading":"Площадь","text":"0"}]},
            }))
        };
        let data = extract(&json!({"engineering_cards":[
            {"project_data":row("ROW-2",2)},{"project_data":row("ROW-3",3)},
        ]}));
        assert_eq!(data["fields"][0]["source"]["handle"], "ATTR-2");
        assert_eq!(data["tables"].as_array().unwrap().len(), 1);
        assert_eq!(data["tables"][0]["source"]["table"], "TAB-1");
        assert_eq!(data["tables"][0]["rows"][1]["source"]["native_id"], "ROW-3");
        assert_eq!(data["tables"][0]["rows"][1]["cells"][1], "0");
    }
}
