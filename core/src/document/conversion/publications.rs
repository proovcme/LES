//! Bounded text and source positions for EPUB, FB2, and OpenDocument.
use super::{archive, xml, Result, MAX_TEXT};
use quick_xml::{
    events::{BytesStart, Event},
    Reader, XmlVersion,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

const INVALID: &str = "PUBLICATION_XML_INVALID";
const MAX_SECTIONS: usize = 2048;

fn attribute(node: &BytesStart<'_>, name: &str) -> Result<Option<String>> {
    for attr in node.attributes() {
        let attr = attr.map_err(|_| INVALID)?;
        if attr.key.local_name().as_ref() == name {
            return attr
                .normalized_value(XmlVersion::Implicit1_0)
                .map(|value| Some(value.into_owned()))
                .map_err(|_| INVALID);
        }
    }
    Ok(None)
}

fn events(xml: &str, html: bool, mut visit: impl FnMut(Event<'_>) -> Result<()>) -> Result<()> {
    let mut reader = Reader::from_str(xml);
    let mut depth = 0usize;
    loop {
        match reader.read_event().map_err(|_| INVALID)? {
            Event::Eof => return if depth == 0 { Ok(()) } else { Err(INVALID) },
            Event::DocType(declaration) => {
                let declaration = declaration.as_ref().trim();
                // Old EPUB XHTML uses an external HTML declaration. It is only
                // a label here. External or internal entities are never loaded.
                if !html
                    || declaration.contains(['[', ']'])
                    || declaration.split_whitespace().next() != Some("html")
                {
                    return Err(INVALID);
                }
            }
            Event::Start(node) => {
                depth += 1;
                if depth > 256 {
                    return Err(INVALID);
                }
                visit(Event::Start(node))?;
            }
            Event::End(node) => {
                depth = depth.checked_sub(1).ok_or(INVALID)?;
                visit(Event::End(node))?;
            }
            Event::Empty(node) => {
                visit(Event::Start(node.borrow()))?;
                visit(Event::End(node.to_end()))?;
            }
            event => visit(event)?,
        }
    }
}

fn character_data(event: Event<'_>, html: bool) -> Result<Option<String>> {
    Ok(match event {
        Event::Text(text) => Some(text.xml_content(XmlVersion::Implicit1_0).into_owned()),
        Event::CData(text) => Some(text.xml_content(XmlVersion::Implicit1_0).into_owned()),
        Event::GeneralRef(reference) => {
            let char_ref = reference.resolve_char_ref().map_err(|_| INVALID)?;
            let value = char_ref
                .map(|ch| ch.to_string())
                .or_else(|| {
                    quick_xml::escape::resolve_predefined_entity(reference.as_ref())
                        .map(str::to_owned)
                })
                .or_else(|| {
                    html.then(|| match reference.as_ref() {
                        "nbsp" => " ".to_owned(),
                        "mdash" => "—".to_owned(),
                        "ndash" => "–".to_owned(),
                        "laquo" => "«".to_owned(),
                        "raquo" => "»".to_owned(),
                        name => format!("&{name};"),
                    })
                });
            Some(value.ok_or(INVALID)?)
        }
        _ => None,
    })
}

#[derive(Default)]
struct Inlines {
    text: String,
    pending_space: bool,
}

impl Inlines {
    fn write(&mut self, value: &str) {
        for ch in value.chars() {
            if ch.is_whitespace() {
                self.pending_space =
                    !self.text.is_empty() && !self.text.ends_with(['\n', '\t', ' ']);
            } else if !ch.is_control() {
                if self.pending_space {
                    self.text.push(' ');
                }
                self.text.push(ch);
                self.pending_space = false;
            }
        }
    }

    fn separator(&mut self, value: char) {
        self.pending_space = false;
        if !self.text.is_empty() && !self.text.ends_with(value) {
            self.text.push(value);
        }
    }
}

#[derive(Default)]
struct Sections {
    text: String,
    positions: Vec<Value>,
}

impl Sections {
    fn push(&mut self, label: String, address: String, body: &str) -> Result<()> {
        let body = body.trim();
        if body.is_empty() {
            return Ok(());
        }
        if self.positions.len() >= MAX_SECTIONS
            || self.text.len() + label.len() + body.len() + 8 > MAX_TEXT
        {
            return Err("DOCUMENT_TEXT_LIMIT");
        }
        if !self.text.is_empty() {
            self.text.push_str("\n\n");
        }
        self.positions
            .push(json!({"label":label,"address":address,"start":self.text.len()}));
        self.text.push_str("## ");
        self.text.push_str(&label);
        self.text.push_str("\n\n");
        self.text.push_str(body);
        Ok(())
    }

    fn finish(self, extractor: &str, skipped: usize) -> Result<Value> {
        if self.text.is_empty() {
            return Err("NO_SEARCHABLE_TEXT");
        }
        Ok(
            json!({"text":self.text,"sections":self.positions,"sections_skipped":skipped,
            "metadata":{"extractor":extractor,"sections_skipped":skipped}}),
        )
    }
}

fn percent_name(encoded: &str) -> Result<String> {
    let mut bytes = encoded.bytes();
    let mut out = Vec::with_capacity(encoded.len());
    fn hex(byte: u8) -> Option<u8> {
        (byte as char).to_digit(16).map(|digit| digit as u8)
    }
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = bytes.next().and_then(hex).ok_or(INVALID)?;
            let low = bytes.next().and_then(hex).ok_or(INVALID)?;
            out.push(high * 16 + low);
        } else {
            out.push(byte);
        }
    }
    String::from_utf8(out).map_err(|_| INVALID)
}

fn epub_path(package: &str, href: &str) -> Result<String> {
    let resource = href.split('#').next().unwrap_or_default();
    if resource.is_empty() || resource.starts_with('/') || resource.contains('?') {
        return Err("EPUB_RESOURCE_EXTERNAL");
    }
    let mut parts = package
        .rsplit_once('/')
        .map_or_else(Vec::new, |(parent, _)| {
            parent.split('/').map(str::to_owned).collect()
        });
    for part in resource.split('/') {
        let part = percent_name(part)?;
        if part.contains(['/', '\\', ':', '?', '#']) || part.chars().any(char::is_control) {
            return Err("EPUB_RESOURCE_EXTERNAL");
        }
        match part.as_str() {
            "" | "." => {}
            ".." => {
                parts.pop().ok_or("EPUB_RESOURCE_EXTERNAL")?;
            }
            _ => parts.push(part),
        }
    }
    if parts.is_empty() {
        return Err(INVALID);
    }
    Ok(parts.join("/"))
}

fn epub_chapter(source: &str) -> Result<(String, String)> {
    let mut text = Inlines::default();
    let mut title = Inlines::default();
    let mut body = false;
    let mut hidden = 0usize;
    let mut heading = false;
    events(source, true, |event| {
        match event {
            Event::Start(node) => match node.local_name().as_ref() {
                "body" => body = true,
                "script" | "style" | "svg" if body => hidden += 1,
                "h1" | "h2" if body && hidden == 0 && title.text.is_empty() => heading = true,
                "p" | "div" | "li" | "br" | "tr" if body && hidden == 0 => text.separator('\n'),
                _ => {}
            },
            Event::End(node) => match node.local_name().as_ref() {
                "body" => body = false,
                "script" | "style" | "svg" if body => hidden = hidden.saturating_sub(1),
                "h1" | "h2" => {
                    heading = false;
                    text.separator('\n');
                }
                "p" | "li" | "tr" if body && hidden == 0 => text.separator('\n'),
                "td" | "th" if body && hidden == 0 => text.separator('\t'),
                _ => {}
            },
            event if body && hidden == 0 => {
                if let Some(value) = character_data(event, true)? {
                    text.write(&value);
                    if heading && title.text.len() < 512 {
                        title.write(&value.chars().take(256).collect::<String>());
                    }
                }
            }
            _ => {}
        }
        Ok(())
    })?;
    Ok((title.text, text.text))
}

pub(super) fn epub(bytes: &[u8]) -> Result<Value> {
    let mut book = archive(bytes)?;
    if xml(&mut book, "mimetype")?.trim() != "application/epub+zip" {
        return Err("EPUB_TYPE_INVALID");
    }
    let container = xml(&mut book, "META-INF/container.xml")?;
    let mut package = None;
    events(&container, false, |event| {
        if let Event::Start(node) = event {
            if node.local_name().as_ref() == "rootfile" && package.is_none() {
                package = attribute(&node, "full-path")?;
            }
        }
        Ok(())
    })?;
    let package = epub_path("", &package.ok_or(INVALID)?)?;
    let source = xml(&mut book, &package)?;
    let mut manifest = HashMap::new();
    let mut spine = Vec::new();
    let mut in_manifest = false;
    let mut in_spine = false;
    events(&source, false, |event| {
        match event {
            Event::Start(node) => match node.local_name().as_ref() {
                "manifest" => in_manifest = true,
                "spine" => in_spine = true,
                "item" if in_manifest => {
                    let id = attribute(&node, "id")?.ok_or(INVALID)?;
                    let href = attribute(&node, "href")?.ok_or(INVALID)?;
                    let media = attribute(&node, "media-type")?.ok_or(INVALID)?;
                    if manifest.insert(id, (href, media)).is_some() {
                        return Err(INVALID);
                    }
                }
                "itemref" if in_spine => {
                    if spine.len() >= MAX_SECTIONS {
                        return Err("DOCUMENT_TEXT_LIMIT");
                    }
                    spine.push(attribute(&node, "idref")?.ok_or(INVALID)?);
                }
                _ => {}
            },
            Event::End(node) => match node.local_name().as_ref() {
                "manifest" => in_manifest = false,
                "spine" => in_spine = false,
                _ => {}
            },
            _ => {}
        }
        Ok(())
    })?;
    let mut result = Sections::default();
    let mut skipped = 0;
    for (index, id) in spine.iter().enumerate() {
        let (href, media) = manifest.get(id).ok_or(INVALID)?;
        if !matches!(media.as_str(), "application/xhtml+xml" | "text/html") {
            skipped += 1;
            continue;
        }
        let Ok(path) = epub_path(&package, href) else {
            skipped += 1;
            continue;
        };
        let chapter = match xml(&mut book, &path).and_then(|source| epub_chapter(&source)) {
            Ok(chapter) => chapter,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        let label = if chapter.0.is_empty() {
            format!("Раздел {}", index + 1)
        } else {
            chapter.0
        };
        result.push(label, path, &chapter.1)?;
    }
    result.finish("les.epub-spine.v1", skipped)
}

pub(super) fn odf(bytes: &[u8], suffix: &str) -> Result<Value> {
    let mut package = archive(bytes)?;
    let kind = if suffix == "odp" {
        "presentation"
    } else {
        "text"
    };
    if xml(&mut package, "mimetype")?.trim() != format!("application/vnd.oasis.opendocument.{kind}")
    {
        return Err("ODF_TYPE_INVALID");
    }
    let source = xml(&mut package, "content.xml")?;
    let mut sections = Sections::default();
    let mut current = Inlines::default();
    let mut inside = false;
    let mut paragraph_depth = 0;
    let mut hidden = 0usize;
    let mut title = String::new();
    let mut number = 0;
    events(&source, false, |event| {
        match event {
            Event::Start(node) => match node.local_name().as_ref() {
                "body" => inside = true,
                "page" if inside && suffix == "odp" => {
                    number += 1;
                    title = attribute(&node, "name")?
                        .filter(|title| !title.trim().is_empty())
                        .map_or_else(
                            || format!("Слайд {number}"),
                            |title| format!("Слайд {number} · {title}"),
                        );
                }
                "annotation" | "tracked-changes" if inside => hidden += 1,
                "p" | "h" if inside && hidden == 0 => {
                    paragraph_depth += 1;
                    current.separator('\n');
                }
                "s" if paragraph_depth > 0 && hidden == 0 => current.write(" "),
                "tab" if paragraph_depth > 0 && hidden == 0 => current.separator('\t'),
                "line-break" if paragraph_depth > 0 && hidden == 0 => current.separator('\n'),
                _ => {}
            },
            Event::End(node) => match node.local_name().as_ref() {
                "body" => inside = false,
                "annotation" | "tracked-changes" if inside => hidden = hidden.saturating_sub(1),
                "p" | "h" if inside && hidden == 0 => {
                    paragraph_depth -= 1;
                    current.separator('\n');
                }
                "page" if inside && suffix == "odp" => {
                    sections.push(
                        std::mem::take(&mut title),
                        format!("content.xml#slide={number}"),
                        &current.text,
                    )?;
                    current = Inlines::default();
                }
                _ => {}
            },
            event if inside && paragraph_depth > 0 && hidden == 0 => {
                if let Some(value) = character_data(event, false)? {
                    current.write(&value);
                }
            }
            _ => {}
        }
        Ok(())
    })?;
    if suffix == "odt" {
        sections.push(
            "Текст документа".into(),
            "content.xml".into(),
            &current.text,
        )?;
    }
    sections.finish("les.odf-text.v1", 0)
}

pub(super) fn fb2(bytes: &[u8]) -> Result<Value> {
    let source = crate::document::plain_text::decode(bytes)
        .map(Ok)
        .unwrap_or_else(|| {
            let prefix = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]);
            let mut reader = Reader::from_str(&prefix);
            let Event::Decl(declaration) = reader.read_event().map_err(|_| INVALID)? else {
                return Err("DOCUMENT_ENCODING_REQUIRED");
            };
            let charset = declaration
                .encoding()
                .transpose()
                .map_err(|_| INVALID)?
                .ok_or("DOCUMENT_ENCODING_REQUIRED")?;
            crate::web::decode(bytes, &format!("application/xml; charset={charset}"))
                .map_err(|_| "DOCUMENT_ENCODING_REQUIRED")
        })?;
    let mut sections = Sections::default();
    let mut current = Inlines::default();
    let mut body = false;
    let mut depth = 0usize;
    let mut number = 0;
    let mut address = String::new();
    let mut known = HashSet::new();
    events(&source, false, |event| {
        match event {
            Event::Start(node) => match node.local_name().as_ref() {
                "body" => body = true,
                "section" if body => {
                    if depth == 0 {
                        number += 1;
                        address = attribute(&node, "id")?
                            .filter(|id| id.len() <= 256 && known.insert(id.clone()))
                            .map_or_else(|| format!("section={number}"), |id| format!("#{id}"));
                    }
                    depth += 1;
                }
                "p" | "v" | "empty-line" if body => current.separator('\n'),
                _ => {}
            },
            Event::End(node) => match node.local_name().as_ref() {
                "body" => {
                    body = false;
                    if !current.text.trim().is_empty() && depth == 0 {
                        number += 1;
                        sections.push(
                            format!("Раздел {number}"),
                            format!("section={number}"),
                            &current.text,
                        )?;
                        current = Inlines::default();
                    }
                }
                "section" if body => {
                    depth = depth.checked_sub(1).ok_or(INVALID)?;
                    if depth == 0 {
                        sections.push(
                            format!("Раздел {number}"),
                            std::mem::take(&mut address),
                            &current.text,
                        )?;
                        current = Inlines::default();
                    }
                }
                "p" | "v" if body => current.separator('\n'),
                _ => {}
            },
            event if body => {
                if let Some(value) = character_data(event, false)? {
                    current.write(&value);
                }
            }
            _ => {}
        }
        Ok(())
    })?;
    sections.finish("les.fb2-sections.v1", 0)
}

pub(super) fn html(bytes: &[u8]) -> Result<Value> {
    let source =
        crate::web::decode(bytes, "text/html").map_err(|_| "DOCUMENT_ENCODING_REQUIRED")?;
    let page = crate::web::page(&source, MAX_TEXT).map_err(|_| INVALID)?;
    let mut sections = Sections::default();
    let title = page["title"]
        .as_str()
        .filter(|title| !title.is_empty())
        .unwrap_or("Текст HTML");
    sections.push(
        title.into(),
        "body".into(),
        page["text"].as_str().ok_or(INVALID)?,
    )?;
    sections.finish("les.html-text.v1", 0)
}
