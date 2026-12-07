//! A bounded view of a single saved object for the local-folder citation.
use serde_json::{json, Value};
use std::collections::BTreeSet;

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

fn saved_text(value: &Value) -> Option<&str> {
    let text = value.as_str()?.trim();
    (!text.is_empty()).then_some(text)
}

fn field(fields: &mut Vec<(String, String)>, label: &str, value: &Value) {
    let value = match value {
        Value::String(_) => saved_text(value).map(str::to_owned),
        Value::Number(_) | Value::Bool(_) => Some(value.to_string()),
        _ => None,
    };
    if let Some(value) = value {
        fields.push((label.to_owned(), bounded(&value, 320)));
    }
}

fn bounded(text: &str, limit: usize) -> String {
    let mut chars = text.chars();
    let mut value: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        value.push('…');
    }
    value
}

fn dwg(object: &Value) -> (Option<&str>, Vec<(String, String)>) {
    let mut fields = Vec::new();
    field(&mut fields, "Лист", &object["drawing_sheet"]["name"]);
    field(&mut fields, "Слой", &object["dwg_layer"]["name"]);
    let annotation = saved_text(&object["properties"]["text"]);
    (annotation.or_else(|| saved_text(&object["name"])), fields)
}

fn rvt<'a>(object: &'a Value, terms: &BTreeSet<&str>) -> (Option<&'a str>, Vec<(String, String)>) {
    let mut fields = Vec::new();
    let name = saved_text(&object["name"]);
    let context = &object["model_context"];
    if object["section"] == "levels" {
        field(&mut fields, "Уровень", &object["name"]);
    }
    for (key, label) in [
        ("levels", "Уровень"),
        ("systems", "Система"),
        ("types", "Тип"),
        ("families", "Семейство"),
    ] {
        let names = context[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| saved_text(&item["name"]))
            .take(3)
            .collect::<Vec<_>>();
        field(&mut fields, label, &json!(names.join(" · ")));
    }
    let properties = &object["properties"];
    for (key, label) in [
        ("m_mark", "Марка"),
        ("m_sheetNumber", "Номер листа"),
        ("m_scale", "Масштаб"),
    ] {
        field(&mut fields, label, &properties[key]);
    }
    let planes = "Сохранённые плоскости Revit";
    if let Some(planes_data) = properties[planes].as_array() {
        for plane in planes_data.iter().take(2) {
            if let Some(origin) = plane["начало"].as_array() {
                let coordinates = origin
                    .iter()
                    .filter_map(Value::as_number)
                    .map(ToString::to_string)
                    .collect::<Vec<_>>();
                if coordinates.len() == 3 {
                    field(
                        &mut fields,
                        planes,
                        &json!(format!("Начало: {}", coordinates.join(" · "))),
                    );
                }
            }
        }
    }
    for parameter in object["saved_parameters"].as_array().into_iter().flatten() {
        let Some(label) = saved_text(&parameter["name"]) else {
            continue;
        };
        let mut saved = Vec::new();
        field(&mut saved, label, &parameter["value"]);
        if let Some((label, mut value)) = saved.pop() {
            let searchable = format!("{label} {value}").to_lowercase();
            if words(&searchable).any(|word| terms.contains(word)) {
                if let Some(unit) = saved_text(&parameter["unit"]) {
                    value.push(' ');
                    value.push_str(&bounded(unit, 48));
                }
                fields.push((bounded(&label, 130), value));
            }
        }
    }
    (
        name.or_else(|| saved_text(&context["types"][0]["name"])),
        fields,
    )
}

pub(crate) fn select(decoded: &Value, cards: &Value, question: &str) -> Option<Value> {
    let format = decoded["reader"]["format"].as_str()?;
    if !matches!(format, "dwg" | "rvt") {
        return None;
    }
    let query = question.trim().to_lowercase();
    let terms: BTreeSet<_> = words(&query).take(24).collect();
    if terms.is_empty() || query.chars().count() > 500 {
        return None;
    }
    let mut best = None;
    for (object, card) in decoded["objects"].as_array()?.iter().zip(cards.as_array()?) {
        let (title, mut fields) = if format == "dwg" {
            dwg(object)
        } else {
            rvt(object, &terms)
        };
        if title.is_none() && fields.is_empty() {
            continue;
        }
        let mut visible = title.unwrap_or_default().to_owned();
        for (label, value) in &fields {
            visible.push_str(&format!("\n{label}: {value}"));
        }
        let visible = visible.to_lowercase();
        let visible_words: BTreeSet<_> = words(&visible).collect();
        if !terms.is_subset(&visible_words) {
            continue;
        }
        let direct = title.is_some_and(|label| label.to_lowercase().contains(&query));
        let phrase = fields
            .iter()
            .any(|(label, value)| format!("{label} {value}").to_lowercase().contains(&query));
        let rank = (direct || phrase, direct);
        if best.as_ref().is_some_and(|(score, _)| *score >= rank) {
            continue;
        }
        // Keep the requested saved value visible even when the object has many named relations.
        fields.sort_by_key(|(label, value)| {
            let searchable = format!("{label} {value}").to_lowercase();
            let matches = words(&searchable).any(|word| terms.contains(word));
            !matches
        });
        fields.truncate(6);
        let raw = card["text"].as_str()?;
        best = Some((
            rank,
            json!({
                "title": title.map(|name| bounded(name, 320)),
                "fields": fields.into_iter().map(|(label,value)| json!({"label":label,"value":value})).collect::<Vec<_>>(),
                "raw": bounded(raw, 6000)
            }),
        ));
    }
    best.map(|(_, record)| record)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drawing_excerpt_uses_the_matching_objects_sheet_and_layer() {
        let decoded = json!({"reader":{"format":"dwg"}, "objects":[
            {"properties":{"text":"Клапан КР-350"},"drawing_sheet":{"name":"ОВ-03"},"dwg_layer":{"name":"Оборудование"}},
            {"properties":{"text":"Клапан КР-351"},"drawing_sheet":{"name":"ОВ-04"}}
        ]});
        let cards = json!([{"text":"ID: 1"}, {"text":"ID: 2"}]);
        let excerpt = select(&decoded, &cards, "КР-350").unwrap();
        assert_eq!(excerpt["title"], "Клапан КР-350");
        assert_eq!(
            excerpt["fields"],
            json!([
                {"label":"Лист","value":"ОВ-03"},{"label":"Слой","value":"Оборудование"}
            ])
        );
        assert_eq!(excerpt["raw"], "ID: 1");
        assert!(select(&decoded, &cards, "КР-350 ОВ-04").is_none());
    }

    #[test]
    fn model_excerpt_preserves_zero_units_and_related_objects() {
        let decoded = json!({"reader":{"format":"rvt"}, "objects":[{
            "name":"Установка",
            "model_context":{"levels":[{"name":"Уровень 1"}], "systems":[{"name":"Приточная"}]},
            "saved_parameters":[{"name":"Давление","value":0,"unit":"Па"}, {"name":"Работает","value":null}]
        }]});
        let excerpt = select(&decoded, &json!([{"text":"ID: 123"}]), "давление").unwrap();
        assert_eq!(excerpt["title"], "Установка");
        assert_eq!(
            excerpt["fields"],
            json!([
                {"label":"Давление","value":"0 Па"},
                {"label":"Уровень","value":"Уровень 1"},
                {"label":"Система","value":"Приточная"}
            ])
        );
        assert_eq!(excerpt["raw"], "ID: 123");
    }
}
