use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::process::Command;

use serde_json::Value;

/// Cleans AutoCAD MTEXT/TEXT control codes (\A1;, \P, {\f...;text}, %%d, etc.)
fn clean_cad_text(raw: &str) -> String {
    let s = raw
        .replace("\\P", " ")
        .replace("\\p", " ")
        .replace("%%d", "°")
        .replace("%%D", "°")
        .replace("%%c", "Ø")
        .replace("%%C", "Ø")
        .replace("%%p", "±")
        .replace("%%P", "±")
        .replace("\\~", " ");

    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '{' || ch == '}' {
            i += 1;
            continue;
        }
        if ch == '\\' && i + 1 < chars.len() {
            let next = chars[i + 1];
            // MTEXT inline formatting codes end with ';' (e.g. \A1; \C256; \fArial|b0; \H2.5; \pi-15,l17;)
            if matches!(
                next,
                'A' | 'C' | 'F' | 'f' | 'H' | 'Q' | 'T' | 'W' | 'p' | 'L' | 'l' | 'O' | 'o' | 'S'
            ) {
                if let Some(rel_semi) = chars[i + 1..].iter().position(|&c| c == ';') {
                    if rel_semi < 64 {
                        i += 1 + rel_semi + 1;
                        continue;
                    }
                }
                if matches!(next, 'L' | 'l' | 'O' | 'o') {
                    i += 2;
                    continue;
                }
            }
        }
        out.push(ch);
        i += 1;
    }

    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn find_dwgread() -> Option<&'static str> {
    for cand in ["/opt/homebrew/bin/dwgread", "/usr/local/bin/dwgread", "dwgread"] {
        if cand == "dwgread" || Path::new(cand).exists() {
            return Some(cand);
        }
    }
    None
}

/// Extracts layers, named blocks, texts, MTEXT, ATTRIB, dimensions, and tables from .dwg via LibreDWG `dwgread -O JSON`.
pub fn extract_dwg(path: &Path) -> Result<String, ()> {
    let bin = find_dwgread().ok_or(())?;
    let output = Command::new(bin)
        .args(["-O", "JSON"])
        .arg(path)
        .output()
        .map_err(|_| ())?;

    if output.stdout.is_empty() {
        return Err(());
    }

    let root: Value = serde_json::from_slice(&output.stdout).map_err(|_| ())?;
    let objects = root.get("OBJECTS").and_then(Value::as_array).ok_or(())?;

    let mut layers: BTreeSet<String> = BTreeSet::new();
    let mut blocks: BTreeSet<String> = BTreeSet::new();
    let mut texts: Vec<String> = Vec::new();
    let mut seen_texts: BTreeSet<String> = BTreeSet::new();

    for o in objects {
        if let Some(obj_type) = o.get("object").and_then(Value::as_str) {
            if obj_type == "LAYER" {
                if let Some(name) = o.get("name").and_then(Value::as_str) {
                    let clean = name.trim();
                    if !clean.is_empty() && clean != "0" && clean != "Defpoints" {
                        layers.insert(clean.to_string());
                    }
                }
            } else if obj_type == "BLOCK_HEADER" {
                if let Some(name) = o.get("name").and_then(Value::as_str) {
                    let clean = name.trim();
                    if !clean.is_empty()
                        && !clean.starts_with('*')
                        && !clean.starts_with("A$C")
                        && !clean.starts_with('_')
                    {
                        blocks.insert(clean.to_string());
                    }
                }
            }
        }

        if let Some(ent) = o.get("entity").and_then(Value::as_str) {
            if matches!(
                ent,
                "TEXT"
                    | "MTEXT"
                    | "ATTRIB"
                    | "ATTDEF"
                    | "DIMENSION_LINEAR"
                    | "DIMENSION_ALIGNED"
                    | "DIMENSION_ANG2LN"
                    | "DIMENSION_RADIUS"
                    | "DIMENSION_DIAMETER"
                    | "MULTILEADER"
                    | "TABLE"
            ) {
                for key in ["text_value", "text", "user_text", "default_value", "tag"] {
                    if let Some(v) = o.get(key).and_then(Value::as_str) {
                        let cleaned = clean_cad_text(v);
                        if cleaned.chars().count() >= 2 && seen_texts.insert(cleaned.clone()) {
                            texts.push(cleaned);
                        }
                    }
                }
            }
        }
        if texts.len() >= 1500 {
            break;
        }
    }

    let mut out = String::new();
    if !texts.is_empty() {
        out.push_str("Надписи и штамп: ");
        out.push_str(&texts.join(" | "));
        out.push('\n');
    }
    if !layers.is_empty() {
        out.push_str("Слои DWG: ");
        let lvec: Vec<&str> = layers.iter().take(80).map(String::as_str).collect();
        out.push_str(&lvec.join(", "));
        out.push('\n');
    }
    if !blocks.is_empty() {
        out.push_str("Блоки DWG: ");
        let bvec: Vec<&str> = blocks.iter().take(60).map(String::as_str).collect();
        out.push_str(&bvec.join(", "));
        out.push('\n');
    }
    Ok(out)
}

/// Pure-Rust DXF text/layer/block extractor (reads ASCII DXF group codes 1, 3, 2, 8).
pub fn extract_dxf(path: &Path) -> Result<String, ()> {
    let mut file = File::open(path).map_err(|_| ())?;
    let mut buf = vec![0u8; 4 * 1024 * 1024];
    let n = file.read(&mut buf).map_err(|_| ())?;
    buf.truncate(n);
    let content = String::from_utf8_lossy(&buf);

    let mut lines = content.lines();
    let mut texts = BTreeSet::new();
    let mut layers = BTreeSet::new();
    let mut cur_entity = String::new();

    while let (Some(code_line), Some(val_line)) = (lines.next(), lines.next()) {
        let code = code_line.trim();
        let val = val_line.trim();
        match code {
            "0" => cur_entity = val.to_uppercase(),
            "1" | "3" if matches!(cur_entity.as_str(), "TEXT" | "MTEXT" | "ATTRIB" | "ATTDEF") => {
                let cleaned = clean_cad_text(val);
                if cleaned.chars().count() >= 2 {
                    texts.insert(cleaned);
                }
            }
            "2" if cur_entity == "LAYER" => {
                if !val.is_empty() && val != "0" && val != "Defpoints" {
                    layers.insert(val.to_string());
                }
            }
            _ => {}
        }
        if texts.len() >= 1200 {
            break;
        }
    }

    let mut out = String::new();
    if !texts.is_empty() {
        out.push_str("Надписи DXF: ");
        let t: Vec<&str> = texts.iter().map(String::as_str).collect();
        out.push_str(&t.join(" | "));
        out.push('\n');
    }
    if !layers.is_empty() {
        out.push_str("Слои DXF: ");
        let l: Vec<&str> = layers.iter().take(80).map(String::as_str).collect();
        out.push_str(&l.join(", "));
        out.push('\n');
    }
    Ok(out)
}

/// Decodes IFC STEP `\X2\041F0440...\X0\` UTF-16BE hex escape sequences (Cyrillic in BIM models).
fn decode_ifc_step_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("\\X2\\") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 4..];
        if let Some(end) = after.find("\\X0\\") {
            let hex = &after[..end];
            let mut u16s = Vec::new();
            let bytes = hex.as_bytes();
            let mut i = 0;
            while i + 4 <= bytes.len() {
                if let Ok(seg) = std::str::from_utf8(&bytes[i..i + 4]) {
                    if let Ok(code) = u16::from_str_radix(seg, 16) {
                        u16s.push(code);
                    }
                }
                i += 4;
            }
            out.push_str(&String::from_utf16_lossy(&u16s));
            rest = &after[end + 4..];
        } else {
            out.push_str(after);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out.replace("''", "'")
}

/// Pure-Rust IFC STEP parser: extracts project, building, storeys, spaces, elements & property values.
pub fn extract_ifc(path: &Path) -> Result<String, ()> {
    let mut file = File::open(path).map_err(|_| ())?;
    let mut buf = vec![0u8; 4 * 1024 * 1024];
    let n = file.read(&mut buf).map_err(|_| ())?;
    buf.truncate(n);
    let content = String::from_utf8_lossy(&buf);

    let mut items = BTreeSet::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('#') {
            continue;
        }
        let upper = trimmed.to_uppercase();
        if !(upper.contains("IFCPROJECT(")
            || upper.contains("IFCBUILDING(")
            || upper.contains("IFCBUILDINGSTOREY(")
            || upper.contains("IFCSPACE(")
            || upper.contains("IFCPROPERTYSINGLEVALUE(")
            || upper.contains("IFCWALL")
            || upper.contains("IFCDOOR")
            || upper.contains("IFCWINDOW")
            || upper.contains("IFCSLAB")
            || upper.contains("IFCBEAM")
            || upper.contains("IFCCOLUMN")
            || upper.contains("IFCSYSTEM("))
        {
            continue;
        }
        // Pull quoted STEP strings '...'
        let mut in_quote = false;
        let mut cur = String::new();
        for ch in trimmed.chars() {
            if ch == '\'' {
                if in_quote {
                    let dec = decode_ifc_step_string(&cur).trim().to_string();
                    if dec.chars().count() >= 2 && !dec.starts_with("0") && dec.len() < 160 {
                        items.insert(dec);
                    }
                    cur.clear();
                    in_quote = false;
                } else {
                    in_quote = true;
                }
            } else if in_quote {
                cur.push(ch);
            }
        }
        if items.len() >= 1200 {
            break;
        }
    }

    let joined: Vec<&str> = items.iter().map(String::as_str).collect();
    Ok(joined.join(" | "))
}

/// Pure-Rust RVT BasicFileInfo extractor: scans UTF-16LE header metadata inside Revit OLE2 container.
pub fn extract_rvt(path: &Path) -> Result<String, ()> {
    let mut file = File::open(path).map_err(|_| ())?;
    let mut buf = vec![0u8; 2 * 1024 * 1024];
    let n = file.read(&mut buf).map_err(|_| ())?;
    buf.truncate(n);

    // Scan for readable UTF-16LE runs (Revit BasicFileInfo stores key: value lines in UTF-16LE)
    let mut words = Vec::new();
    let mut cur_u16: Vec<u16> = Vec::new();
    let mut i = 0;
    while i + 1 < buf.len() {
        let code = u16::from_le_bytes([buf[i], buf[i + 1]]);
        let is_good = (0x0020..=0x007E).contains(&code)
            || (0x0400..=0x04FF).contains(&code)
            || code == 0x000A
            || code == 0x000D;
        if is_good {
            cur_u16.push(code);
        } else {
            if cur_u16.len() >= 8 {
                let s = String::from_utf16_lossy(&cur_u16);
                let clean = s.trim();
                if clean.contains("Revit")
                    || clean.contains("Format:")
                    || clean.contains("Build:")
                    || clean.contains("Central Model")
                    || clean.contains("Project")
                    || clean.contains("Проект")
                    || clean.contains(".rvt")
                {
                    words.push(clean.to_string());
                }
            }
            cur_u16.clear();
        }
        i += 2;
        if words.len() >= 40 {
            break;
        }
    }
    Ok(words.join("\n"))
}
