//! Bounded PDFium reader. Confirmed geometric cells preserve row/column identity.
mod layout;
mod preview;
mod snapshot;
mod source;
use pdfium_render::prelude::*;
use serde_json::{json, Value};
use std::{
    ffi::{c_int, c_ulong, c_void},
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::Path,
    time::{Duration, Instant},
};

const MAX_PDF_BYTES: u64 = 512 * 1024 * 1024;
const MAX_TEXT_BYTES: usize = 12 * 1024 * 1024;

struct Library(Box<dyn PdfiumLibraryBindings>);

impl Library {
    fn open(asset: &Path) -> Result<Self, &'static str> {
        if !asset.is_absolute() {
            return Err("PDF_PATH_INVALID");
        }
        let bindings = Pdfium::bind_to_library(asset).map_err(|_| "PDFIUM_UNAVAILABLE")?;
        // A single-threaded worker owns the library for its whole lifetime.
        unsafe { bindings.FPDF_InitLibrary() };
        Ok(Self(bindings))
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        // The document and all pages have been closed before dropping the library.
        unsafe { self.0.FPDF_DestroyLibrary() }
    }
}

fn page_text(
    pdf: &dyn PdfiumLibraryBindings,
    page: FPDF_PAGE,
    native_layout: bool,
    rotated_tables: bool,
) -> Result<(String, Option<layout::PageLayout>), &'static str> {
    // The page belongs to a live document in this single-threaded worker.
    let text = unsafe { pdf.FPDFText_LoadPage(page) };
    if text.is_null() {
        return Err("PDF_TEXT_UNAVAILABLE");
    }
    let result = text_range(pdf, text).map(|raw| {
        (
            raw,
            native_layout
                .then(|| layout::read(pdf, page, text, rotated_tables))
                .flatten(),
        )
    });
    unsafe { pdf.FPDFText_ClosePage(text) };
    result
}

fn text_range(
    pdf: &dyn PdfiumLibraryBindings,
    text: FPDF_TEXTPAGE,
) -> Result<String, &'static str> {
    // A text-page handle is valid for the duration of this read.
    let count = unsafe { pdf.FPDFText_CountChars(text) };
    if !(0..=2_000_000).contains(&count) {
        return Err("PDF_TEXT_LIMIT");
    }
    let mut start = 0;
    let mut end = count - 1;
    while start <= end && unsafe { pdf.FPDFText_GetTextIndexFromCharIndex(text, start) } < 0 {
        start += 1;
    }
    while start <= end && unsafe { pdf.FPDFText_GetTextIndexFromCharIndex(text, end) } < 0 {
        end -= 1;
    }
    if start > end {
        return Ok(String::new());
    }
    let first = unsafe { pdf.FPDFText_GetTextIndexFromCharIndex(text, start) };
    let last = unsafe { pdf.FPDFText_GetTextIndexFromCharIndex(text, end) };
    let length = (last - first + 2).max(end - start + 2);
    if !(1..=4_000_000).contains(&length) {
        return Err("PDF_TEXT_LIMIT");
    }
    let mut buffer = vec![0_u16; length as usize];
    // Allocate for both the requested range and PDFium's mapped output, plus NUL.
    let written =
        unsafe { pdf.FPDFText_GetText(text, start, end - start + 1, buffer.as_mut_ptr()) };
    if !(1..=length).contains(&written) {
        return Err("PDF_TEXT_UNAVAILABLE");
    }
    let rendered = &buffer[..written as usize - 1];
    // PDFium emits U+FFFE for a discretionary hyphen. Resolve only positions
    // confirmed by its character flags, never rewrite mathematical minus signs.
    let mut normalized = Vec::with_capacity(rendered.len());
    for (offset, code) in rendered.iter().enumerate() {
        if *code == 0xfffe {
            let index =
                unsafe { pdf.FPDFText_GetCharIndexFromTextIndex(text, first + offset as i32) };
            if index < 0 || unsafe { pdf.FPDFText_IsHyphen(text, index) } != 1 {
                return Err("PDF_TEXT_UNAVAILABLE");
            }
            // GetText removed the original word-wrap break. Preserve its
            // confirmed source hyphen and boundary, never fabricate a word.
            normalized.extend_from_slice(&['-' as u16, '\n' as u16]);
        } else if *code == 0x0020 && is_generated_kerning_space(pdf, text, first, offset, rendered)
        {
            continue;
        } else {
            normalized.push(*code);
        }
    }
    let value: String = char::decode_utf16(normalized.iter().copied())
        .filter_map(Result::ok)
        .collect();
    Ok(value
        .trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
        .to_owned())
}

fn is_generated_kerning_space(
    pdf: &dyn PdfiumLibraryBindings,
    text: FPDF_TEXTPAGE,
    first: i32,
    offset: usize,
    rendered: &[u16],
) -> bool {
    if offset == 0 || offset + 1 >= rendered.len() {
        return false;
    }
    let prev_code = rendered[offset - 1];
    let next_code = rendered[offset + 1];
    if prev_code == 0xfffe || next_code == 0xfffe {
        return false;
    }
    let Some(prev_ch) = char::from_u32(prev_code as u32) else {
        return false;
    };
    let Some(next_ch) = char::from_u32(next_code as u32) else {
        return false;
    };
    if prev_ch.is_whitespace() || next_ch.is_whitespace() {
        return false;
    }
    let pos = first + offset as i32;
    let index = unsafe { pdf.FPDFText_GetCharIndexFromTextIndex(text, pos) };
    let prev = unsafe { pdf.FPDFText_GetCharIndexFromTextIndex(text, pos - 1) };
    let next = unsafe { pdf.FPDFText_GetCharIndexFromTextIndex(text, pos + 1) };
    if index < 0 || prev < 0 || index != prev + 1 || next != prev + 2 {
        return false;
    }
    if unsafe { pdf.FPDFText_IsGenerated(text, index) } != 1 {
        return false;
    }
    let obj = unsafe { pdf.FPDFText_GetTextObject(text, index) };
    let prev_obj = unsafe { pdf.FPDFText_GetTextObject(text, prev) };
    let next_obj = unsafe { pdf.FPDFText_GetTextObject(text, next) };
    if obj.is_null() || obj != prev_obj || obj != next_obj {
        return false;
    }
    let a1 = unsafe { pdf.FPDFText_GetCharAngle(text, prev) };
    let a2 = unsafe { pdf.FPDFText_GetCharAngle(text, next) };
    if !a1.is_finite() || !a2.is_finite() || a1.abs() > 0.05 || a2.abs() > 0.05 {
        return false;
    }
    let f1 = unsafe { pdf.FPDFText_GetFontSize(text, prev) } as f32;
    let f2 = unsafe { pdf.FPDFText_GetFontSize(text, next) } as f32;
    let fs = f1.max(f2);
    if !fs.is_finite() || fs <= 0.0 {
        return false;
    }
    let mut b1 = FS_RECTF {
        left: 0.0,
        top: 0.0,
        right: 0.0,
        bottom: 0.0,
    };
    let mut b2 = FS_RECTF {
        left: 0.0,
        top: 0.0,
        right: 0.0,
        bottom: 0.0,
    };
    if unsafe { pdf.FPDFText_GetLooseCharBox(text, prev, &mut b1) } == 0
        || unsafe { pdf.FPDFText_GetLooseCharBox(text, next, &mut b2) } == 0
    {
        return false;
    }
    if (b1.bottom - b2.bottom).abs() > 0.5 || b2.right <= b1.left {
        return false;
    }
    let gap = b2.left - b1.right;
    gap >= -0.05 * fs && gap <= 0.151 * fs
}

fn scan_objects(
    pdf: &dyn PdfiumLibraryBindings,
    page: FPDF_PAGE,
    form: Option<FPDF_PAGEOBJECT>,
    level: u8,
    empty: bool,
) -> Result<bool, &'static str> {
    // PDFium owns page objects and nested forms while the page is alive.
    let count = unsafe {
        match form {
            Some(form) => pdf.FPDFFormObj_CountObjects(form),
            None => pdf.FPDFPage_CountObjects(page),
        }
    };
    if count < 0 {
        return Err("PDF_OBJECTS_UNAVAILABLE");
    }
    for index in 0..count {
        let object = unsafe {
            match form {
                Some(form) => pdf.FPDFFormObj_GetObject(form, index as _),
                None => pdf.FPDFPage_GetObject(page, index),
            }
        };
        if object.is_null() {
            return Err("PDF_OBJECTS_UNAVAILABLE");
        }
        let kind = unsafe { pdf.FPDFPageObj_GetType(object) } as u32;
        if kind == FPDF_PAGEOBJ_IMAGE || empty && kind == FPDF_PAGEOBJ_PATH {
            return Ok(true);
        }
        if kind == FPDF_PAGEOBJ_FORM
            && level < 14
            && scan_objects(pdf, page, Some(object), level + 1, empty)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn read_pages(
    pdf: &dyn PdfiumLibraryBindings,
    document: FPDF_DOCUMENT,
    ocr: Option<&crate::pdf_ocr::Ocr<'_>>,
    tables: Option<&Value>,
    layout_warning: Option<&'static str>,
    allow_partial_ocr: bool,
) -> Result<Value, &'static str> {
    let count = unsafe { pdf.FPDF_GetPageCount(document) };
    if !(0..=10_000).contains(&count) {
        return Err("PDF_PAGE_LIMIT");
    }
    let mut parts = Vec::new();
    let mut bytes = 0;
    let mut needs_ocr = false;
    let mut page_views = Vec::new();
    let mut table_warnings = Vec::new();
    let mut ocr_warnings = Vec::new();
    let mut readable_pages = 0;
    let mut view_bytes = 0;
    for index in 0..count {
        let page = unsafe { pdf.FPDF_LoadPage(document, index) };
        if page.is_null() {
            return Err("PDF_PAGE_UNAVAILABLE");
        }
        let result = (|| {
            let (mut text, native_view) = page_text(
                pdf,
                page,
                tables.is_none() && layout_warning.is_none(),
                false,
            )?;
            let view = if let Some(code) = layout_warning {
                table_warnings.push(json!({"page":index+1,"code":code}));
                None
            } else if tables.is_some() {
                let projection =
                    crate::document_parser::page_projection(&text, (index + 1) as u64, tables)?;
                if let Some(code) = projection.warning {
                    table_warnings.push(json!({"page":index+1,"code":code}));
                }
                projection.text
            } else {
                native_view.map(layout::PageLayout::evidence_text)
            };
            if tables.is_some() {
                if let Some(view) = &view {
                    text = view.clone();
                }
            }
            if let Some(view) =
                view.filter(|v| v.chars().count() <= 16000 && view_bytes + v.len() <= 1024 * 1024)
            {
                view_bytes += view.len();
                page_views.push(json!({"page":index+1,"text":view}));
            }
            let scan = text.chars().take(20).count() < 20
                && scan_objects(pdf, page, None, 0, text.is_empty())?;
            needs_ocr |= scan;
            let mut unread = false;
            if let Some(ocr) = ocr.filter(|ocr| scan || ocr.reads_all_pages()) {
                let recognition = ocr.page(pdf, page).inspect_err(|code| {
                    eprintln!(
                        "{}",
                        json!({"event":"pdf_ocr_failed","page":index+1,"reason":code})
                    );
                });
                let recognition = match recognition {
                    Ok(value) => value,
                    Err("OCR_NO_TEXT") if allow_partial_ocr => {
                        unread = scan;
                        None
                    }
                    Err(code) => return Err(code),
                };
                if scan
                    && recognition.as_ref().is_some_and(|s| s.trim().is_empty())
                    && text.trim().is_empty()
                {
                    if !allow_partial_ocr {
                        return Err("OCR_READ_FAILED");
                    }
                    unread = true;
                }
                let recognized = recognition.unwrap_or_default();
                if allow_partial_ocr && scan && recognized.trim().is_empty() {
                    unread = true;
                }
                if text.trim().is_empty() {
                    text = recognized;
                } else if !recognized.trim().is_empty() && recognized.trim() != text.trim() {
                    text.push('\n');
                    text.push_str(&recognized);
                }
            }
            if unread {
                ocr_warnings.push(json!({"page":index+1,"code":"OCR_NO_TEXT"}));
            } else if !text.trim().is_empty() {
                readable_pages += 1;
            }
            if !text.is_empty() {
                bytes += text.len() + 32;
                if bytes > MAX_TEXT_BYTES {
                    return Err("PDF_TEXT_LIMIT");
                }
                parts.push(format!("## Стр. {}\n\n{text}", index + 1));
            }
            Ok(())
        })();
        unsafe { pdf.FPDF_ClosePage(page) };
        result?;
    }
    if ocr.is_some() && readable_pages == 0 && !ocr_warnings.is_empty() {
        return Err("OCR_NO_TEXT");
    }
    Ok(
        json!({"text":parts.join("\n\n"),"page_views":page_views,"table_projection_warnings":table_warnings,"ocr_warnings":ocr_warnings,"needs_ocr":needs_ocr,"pages":count,"ocr":ocr.is_some()}),
    )
}

struct Input {
    file: File,
    length: u64,
}

unsafe extern "C" fn read_at(
    context: *mut c_void,
    offset: c_ulong,
    buffer: *mut u8,
    size: c_ulong,
) -> c_int {
    if context.is_null() || buffer.is_null() || size == 0 {
        return 0;
    }
    // PDFium calls back synchronously with our live Input and its own output buffer.
    let input = unsafe { &mut *context.cast::<Input>() };
    let offset = offset as u64;
    let size = size as usize;
    if size > isize::MAX as usize
        || offset
            .checked_add(size as u64)
            .is_none_or(|end| end > input.length)
    {
        return 0;
    }
    let data = unsafe { std::slice::from_raw_parts_mut(buffer, size) };
    i32::from(
        input
            .file
            .seek(SeekFrom::Start(offset))
            .and_then(|_| input.file.read_exact(data))
            .is_ok(),
    )
}

fn read(library: &Library, path: &Path, options: &Value) -> Result<Value, &'static str> {
    if !path.is_absolute() {
        return Err("PDF_PATH_INVALID");
    }
    let pdf = library.0.as_ref();
    let ocr = (!options["ocr"].is_null())
        .then(|| crate::pdf_ocr::Ocr::new(&options["ocr"]))
        .transpose();
    let ocr = if options["kind"] == "folder_text" {
        ocr.unwrap_or_default()
    } else {
        ocr?
    };
    if options["kind"] == "image_ocr" {
        if let Some(ocr) = ocr {
            return Ok(json!({"ocr":true,"text":ocr.image(path)?}));
        }
        return Err("OCR_UNAVAILABLE");
    }
    let mut open = std::fs::OpenOptions::new();
    open.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Keep the same bytes alive while PDFium reads them. No write/delete sharing.
        open.share_mode(1);
    }
    let mut file = open.open(path).map_err(|_| "PDF_SOURCE_UNAVAILABLE")?;
    if let Some(hash) = options["source_sha256"].as_str() {
        les_core::pdf_source::verify(&mut file, hash)?;
    }
    let metadata = file.metadata().map_err(|_| "PDF_SOURCE_UNAVAILABLE")?;
    if !metadata.is_file() || metadata.len() > MAX_PDF_BYTES {
        return Err("PDF_SOURCE_LIMIT");
    }
    let mut input = Input {
        file,
        length: metadata.len(),
    };
    let light_read = matches!(
        options["kind"].as_str(),
        Some("source_preview" | "folder_text")
    );
    let parser_hash = if !light_read && crate::document_parser::enabled()? {
        Some(les_core::pdf_source::fingerprint(&mut input.file)?)
    } else {
        None
    };
    let mut access = FPDF_FILEACCESS {
        m_FileLen: input.length.try_into().map_err(|_| "PDF_SOURCE_LIMIT")?,
        m_GetBlock: Some(read_at),
        m_Param: (&mut input as *mut Input).cast(),
    };
    // Keep both access and input alive and stationary until the document is closed.
    let document = unsafe { pdf.FPDF_LoadCustomDocument(&mut access, None) };
    if document.is_null() {
        return Err("PDF_OPEN_FAILED");
    }
    let mut layout_warning = None;
    let mut layout_state = Value::Null;
    let tables = if let Some(hash) = parser_hash
        .as_ref()
        .filter(|_| options["kind"] != "source_page")
    {
        let count = unsafe { pdf.FPDF_GetPageCount(document) };
        if !(0..=10000).contains(&count) {
            unsafe { pdf.FPDF_CloseDocument(document) };
            return Err("PDF_PAGE_LIMIT");
        }
        let projection =
            (|| -> Result<(Option<Value>, Option<&'static str>, Value), &'static str> {
                let revision = crate::document_parser::revision()?;
                let previous = &options["pdf_table_projection_state"];
                if crate::document_parser::known_layout_timeout(previous, hash, &revision) {
                    // The OCR pass reuses this request's failed optional attempt,
                    // bound to the same original and parser. It must not repeat a
                    // whole-book timeout before it can recognize scanned pages.
                    return Ok((
                        None,
                        Some(crate::document_parser::TABLE_PROJECTION_TIMEOUT),
                        previous.clone(),
                    ));
                }
                let (tables, warning) = crate::document_parser::optional_tables(
                    crate::document_parser::pdf_tables(path, hash, count as u64),
                )?;
                let state = if warning.is_some() {
                    json!({"code":"WORKER_TIMEOUT","source_sha256":hash,"parser_revision":revision})
                } else {
                    Value::Null
                };
                Ok((tables, warning, state))
            })();
        match projection {
            Ok((value, warning, state)) => {
                layout_warning = warning;
                layout_state = state;
                value
            }
            Err(code) => {
                unsafe { pdf.FPDF_CloseDocument(document) };
                return Err(code);
            }
        }
    } else {
        None
    };
    let result = match options["kind"].as_str() {
        Some("source_page") => {
            read_page(pdf, document, options, parser_hash.as_deref(), ocr.as_ref())
        }
        Some("source_preview") => preview::render(pdf, document, options),
        Some("folder_text") => folder_text(pdf, document, options, ocr.as_ref()),
        _ => read_pages(
            pdf,
            document,
            ocr.as_ref(),
            tables.as_ref(),
            layout_warning,
            options["allow_partial_ocr"] == true,
        ),
    };
    unsafe { pdf.FPDF_CloseDocument(document) };
    if let Some(hash) = options["source_sha256"].as_str() {
        les_core::pdf_source::verify(&mut input.file, hash)?;
    }
    if let Some(hash) = parser_hash {
        les_core::pdf_source::verify(&mut input.file, &hash)?;
    }
    let mut value = result?;
    if options["kind"] == "folder_text" {
        let hash = options["pages"]
            .is_null()
            .then(|| les_core::pdf_source::fingerprint(&mut input.file))
            .transpose()?;
        let after = input
            .file
            .metadata()
            .map_err(|_| "PDF_SOURCE_UNAVAILABLE")?;
        if after.len() != metadata.len() || after.modified().ok() != metadata.modified().ok() {
            return Err("SOURCE_CHANGED_DURING_INDEXING");
        }
        if let Some(hash) = hash {
            if value["project_data"].is_object() {
                value["project_data"]["source_sha256"] = json!(&hash);
            }
            value["source_sha256"] = json!(hash);
        }
    }
    if !layout_state.is_null() {
        value["pdf_table_projection_state"] = layout_state;
    }
    Ok(value)
}

fn folder_text(
    pdf: &dyn PdfiumLibraryBindings,
    document: FPDF_DOCUMENT,
    options: &Value,
    ocr: Option<&crate::pdf_ocr::Ocr<'_>>,
) -> Result<Value, &'static str> {
    const TEXT_BYTES: usize = 4 * 1024 * 1024;
    let count = unsafe { pdf.FPDF_GetPageCount(document) };
    if !(0..=10_000).contains(&count) {
        return Err("PDF_PAGE_LIMIT");
    }

    let project_data = options["project_data"] == true;
    let followup = options["pages"].as_array();
    let page_numbers: Vec<i32> = match followup {
        None => (1..=count).collect(),
        Some(pages) if pages.len() <= 24 => pages
            .iter()
            .map(|value| {
                value
                    .as_i64()
                    .filter(|page| (1..=i64::from(count)).contains(page))
                    .map(|page| page as i32)
                    .ok_or("PDF_PAGE_OUT_OF_RANGE")
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err("PDF_PAGE_LIMIT"),
    };
    let mut pages = Vec::new();
    let mut deferred = Vec::new();
    let mut failed_pages = 0;
    let mut text_bytes = 0;
    let mut text_truncated = false;
    let mut recognized_pages = 0;
    let mut ocr_attempts = 0;
    let archived = options["archive_member"] == true;
    let max_ocr_attempts = if archived { 1 } else { 24 };
    let ocr_deadline = Instant::now() + Duration::from_secs(if archived { 5 } else { 52 });
    let mut project = project_data.then(les_core::project_data::ProjectData::default);
    for number in page_numbers {
        let page = unsafe { pdf.FPDF_LoadPage(document, number - 1) };
        if page.is_null() {
            failed_pages += 1;
            continue;
        }
        let result = page_text(pdf, page, project_data, project_data).map(|(mut value, layout)| {
            let scanned = value.chars().take(20).count() < 20
                && scan_objects(pdf, page, None, 0, value.is_empty()).unwrap_or(false);
            if scanned {
                match ocr {
                    Some(ocr)
                        if ocr_attempts < max_ocr_attempts && Instant::now() < ocr_deadline =>
                    {
                        ocr_attempts += 1;
                        match ocr.page(pdf, page) {
                            Ok(Some(recognized)) if !recognized.trim().is_empty() => {
                                if recognized.trim() != value.trim() {
                                    if !value.is_empty() {
                                        value.push('\n');
                                    }
                                    value.push_str(&recognized);
                                }
                                recognized_pages += 1;
                            }
                            _ => failed_pages += 1,
                        }
                    }
                    _ => deferred.push(number),
                }
            }
            (value, layout)
        });
        unsafe { pdf.FPDF_ClosePage(page) };
        let Ok((value, layout)) = result else {
            failed_pages += 1;
            continue;
        };
        if value.is_empty() {
            continue;
        }
        let available = (TEXT_BYTES - text_bytes).saturating_sub(1);
        let mut end = available.min(value.len());
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        text_truncated |= end < value.len();
        if end == 0 {
            continue;
        }
        if let Some(project) = &mut project {
            let rows = layout
                .as_ref()
                .filter(|_| end == value.len())
                .map_or(&[] as &[les_core::project_data::PdfGridRow], |layout| {
                    layout.rows.as_slice()
                });
            project.read_page(number as u64, &value[..end], rows);
        }
        text_bytes += end + 1;
        pages.push((number as u32, value[..end].to_owned()));
    }
    let mut result = json!({"pages":pages,"deferred":deferred,"failed_pages":failed_pages,
        "recognized_pages":recognized_pages,"text_truncated":text_truncated});
    if let Some(project) = project {
        let data = project.finish();
        if !les_core::project_data::is_empty(&data) {
            result["project_data"] = data;
        }
    }
    Ok(result)
}

pub(crate) fn read_folder_text(
    path: &Path,
    purpose: les_forest::FormatReadPurpose<'_>,
) -> Result<les_forest::FormatText, ()> {
    let index = matches!(purpose, les_forest::FormatReadPurpose::Index);
    let archived = matches!(purpose, les_forest::FormatReadPurpose::ArchiveMember);
    let request = |project, ocr: Option<&Value>| json!({"kind":"folder_text","path":path,"project_data":project,"ocr":ocr,"archive_member":archived});
    let ocr = crate::document_dispatch::configured_ocr(None)
        .ok()
        .map(|mut options| {
            options["timeout_ms"] = json!(if archived { 4_000 } else { 8_000 });
            options
        });
    let read_pages = |pages: &[u32], hash: &str| {
        let mut options = request(false, ocr.as_ref());
        options["pages"] = json!(pages);
        options["source_sha256"] = json!(hash);
        worker_source(options)
    };
    let first = match purpose {
        les_forest::FormatReadPurpose::PdfPages {
            pages,
            source_sha256,
        } => read_pages(pages, source_sha256).map(|mut value| {
            value["source_sha256"] = json!(source_sha256);
            value
        }),
        _ => worker_source(request(index, ocr.as_ref())),
    };
    let first = match first {
        Err(code) if index && matches!(code.as_str(), "WORKER_TIMEOUT" | "WORKER_EXITED") => {
            worker_source(request(false, None))
        }
        value => value,
    }
    .map_err(|_| ())?;
    merge_folder_pdf_windows(first, index, ocr.is_some(), read_pages)
}

struct FolderPdfWindow {
    pages: Vec<(u32, String)>,
    deferred: Vec<u32>,
    failed_pages: usize,
    recognized_pages: usize,
    text_truncated: bool,
    source_sha256: Option<String>,
    project_data: Option<Value>,
}

impl FolderPdfWindow {
    fn parse(mut value: Value) -> Result<Self, ()> {
        Ok(Self {
            pages: serde_json::from_value(value["pages"].take()).map_err(|_| ())?,
            deferred: serde_json::from_value(value["deferred"].take()).map_err(|_| ())?,
            failed_pages: value["failed_pages"].as_u64().ok_or(())? as usize,
            recognized_pages: value["recognized_pages"].as_u64().ok_or(())? as usize,
            text_truncated: value["text_truncated"].as_bool().ok_or(())?,
            source_sha256: value["source_sha256"].as_str().map(str::to_owned),
            project_data: value.get_mut("project_data").map(Value::take),
        })
    }
}

fn merge_folder_pdf_windows(
    first: Value,
    index: bool,
    ocr_available: bool,
    mut read_window: impl FnMut(&[u32], &str) -> Result<Value, String>,
) -> Result<les_forest::FormatText, ()> {
    const TEXT_BYTES: usize = 4 * 1024 * 1024;
    let first = FolderPdfWindow::parse(first)?;
    let mut coverage = les_forest::PdfRead {
        recognized_pages: first.recognized_pages,
        failed_pages: first.failed_pages,
        text_truncated: first.text_truncated,
        source_sha256: first.source_sha256.clone(),
        ..Default::default()
    };
    let mut pages: std::collections::BTreeMap<_, _> = first.pages.into_iter().collect();
    let mut remaining = first.deferred;
    let mut bytes: usize = pages.values().map(|text| text.len() + 1).sum();
    let mut project_data = first.project_data;
    if let Some(hash) = first.source_sha256.as_deref().filter(|_| ocr_available) {
        let mut project =
            index.then(|| les_core::project_data::ProjectData::resume_pdf(project_data.as_ref()));
        // Keep the first pass usable and extend it with at most three bounded OCR windows.
        for _ in 0..3 {
            if remaining.is_empty() {
                break;
            }
            let n = remaining.len().min(24);
            let result = match read_window(&remaining[..n], hash) {
                Ok(result) => result,
                Err(code)
                    if code == "PDF_REVISION_CHANGED"
                        || code == "SOURCE_CHANGED_DURING_INDEXING" =>
                {
                    return Err(())
                }
                Err(_) => break,
            };
            let window = FolderPdfWindow::parse(result)?;
            remaining.drain(..n);
            if !window.deferred.is_empty() {
                remaining.splice(..0, window.deferred);
            }
            coverage.recognized_pages += window.recognized_pages;
            coverage.failed_pages += window.failed_pages;
            coverage.text_truncated |= window.text_truncated;
            for (page, value) in window.pages {
                let old = pages.get(&page).map_or(0, |text| text.len() + 1);
                let next = bytes - old + value.len() + 1;
                if next > TEXT_BYTES {
                    coverage.text_truncated = true;
                    continue;
                }
                bytes = next;
                if let Some(project) = &mut project {
                    project.read_page(u64::from(page), &value, &[]);
                }
                pages.insert(page, value);
            }
        }
        if let Some(project) = project {
            let mut value = project.finish();
            if !les_core::project_data::is_empty(&value) {
                value["source_sha256"] = json!(hash);
                project_data = Some(value);
            }
        }
    }
    coverage.deferred_pages = remaining.len();
    let mut text = String::with_capacity(bytes);
    for (page, content) in pages {
        coverage.page_starts.push((page, text.len()));
        text.push_str(&content);
        text.push('\n');
    }
    Ok(les_forest::FormatText {
        text,
        ocr: coverage.recognized_pages > 0,
        pdf: Some(coverage),
        archive: None,
        publication: None,
        engineering_coverage: None,
        engineering_excerpt: None,
        project_data,
    })
}

fn read_page(
    pdf: &dyn PdfiumLibraryBindings,
    document: FPDF_DOCUMENT,
    options: &Value,
    parser_hash: Option<&str>,
    ocr: Option<&crate::pdf_ocr::Ocr>,
) -> Result<Value, &'static str> {
    let number = options["source"]["page"]
        .as_u64()
        .filter(|n| *n > 0)
        .ok_or("PDF_PAGE_REQUIRED")?;
    let count = unsafe { pdf.FPDF_GetPageCount(document) };
    if !(0..=10_000).contains(&count) {
        return Err("PDF_PAGE_LIMIT");
    }
    if number > count as u64 {
        return Err("PDF_PAGE_OUT_OF_RANGE");
    }
    let offset = options["source"]
        .get("offset")
        .map_or(Some(0), Value::as_u64)
        .ok_or("PDF_OFFSET_INVALID")?;
    let limit = options["source"]
        .get("max_chars")
        .map_or(Some(6000), Value::as_u64)
        .filter(|n| (1..=12000).contains(n))
        .ok_or("PDF_TEXT_LIMIT")?;
    let page = unsafe { pdf.FPDF_LoadPage(document, number as i32 - 1) };
    if page.is_null() {
        return Err("PDF_PAGE_UNAVAILABLE");
    }
    let result = (|| {
        let (raw, native_view) = page_text(pdf, page, parser_hash.is_none(), false)?;
        let scanned =
            raw.chars().take(20).count() < 20 && scan_objects(pdf, page, None, 0, raw.is_empty())?;
        let recognized = if scanned {
            Some(
                ocr.ok_or("PDF_OCR_REQUIRED")?
                    .page(pdf, page)?
                    .filter(|s| !s.trim().is_empty())
                    .ok_or("OCR_NO_TEXT")?,
            )
        } else {
            None
        };
        let (tables, mut table_warning) = crate::document_parser::optional_tables(
            parser_hash
                .filter(|_| !scanned)
                .map(|hash| {
                    crate::document_parser::pdf_page_tables(hash, count as u64, number, || {
                        snapshot::page(pdf, document, number)
                    })
                })
                .transpose(),
        )?;
        let view = if tables.is_some() {
            let projection =
                crate::document_parser::page_projection(&raw, number, tables.as_ref())?;
            table_warning = projection.warning;
            projection.text
        } else {
            native_view.map(layout::PageLayout::evidence_text)
        };
        let structured = view.is_some();
        let text = recognized.or(view).unwrap_or(raw);
        if !scanned
            && text.chars().take(20).count() < 20
            && scan_objects(pdf, page, None, 0, text.is_empty())?
        {
            return Err("PDF_OCR_REQUIRED");
        }
        if text.is_empty() {
            return Err("PDF_PAGE_EMPTY");
        }
        if text.len() > 1024 * 1024 {
            return Err("PDF_TEXT_LIMIT");
        }
        if options["snapshot"] == true {
            return Ok(json!({"text":text,"page":number,"page_count":count,
                "table_projection_warning":table_warning,
                "ocr":scanned,"ocr_engine":if scanned{options["ocr"]["engine"].clone()}else{Value::Null},
                "ocr_dpi":if scanned{options["ocr"]["dpi"].clone()}else{Value::Null},"ocr_numbers_verified":if scanned{json!(false)}else{Value::Null},
                "extractor":if scanned{"les.pdfium.ocr-page.v1"}else if structured && tables.is_some(){"les.pdfium.xberg-page.v1"}else if structured{"les.pdfium.page.layout.v2"}else{"les.pdfium.page.v1"},
                "source_sha256":options["source_sha256"]}));
        }
        let count_chars = text.chars().count() as u64;
        if offset >= count_chars {
            return Err("PDF_OFFSET_INVALID");
        }
        let query = options["source"]["q"].as_str().unwrap_or("").trim();
        let (offset, end, selection) = source_window(&text, query, offset, limit)?;
        let excerpt: String = text
            .chars()
            .skip(offset as usize)
            .take((end - offset) as usize)
            .collect();
        let next = offset + excerpt.chars().count() as u64;
        Ok(
            json!({"text":excerpt,"page":number,"page_count":count,"offset":offset,
            "next_offset":if next<count_chars {Some(next)} else {None},"complete":next==count_chars && offset==0,
            "selection":selection,"matched_query":query,
            "total_chars":count_chars,"table_projection_warning":table_warning,"extractor":if structured && tables.is_some(){"les.pdfium.xberg-page.v1"}else if structured{"les.pdfium.page.layout.v2"}else{"les.pdfium.page.v1"},"source_sha256":options["source_sha256"]}),
        )
    })();
    unsafe { pdf.FPDF_ClosePage(page) };
    result
}

fn source_window(
    text: &str,
    query: &str,
    offset: u64,
    limit: u64,
) -> Result<(u64, u64, &'static str), &'static str> {
    let total = text.chars().count() as u64;
    if offset >= total {
        return Err("PDF_OFFSET_INVALID");
    }
    // A literal only chooses the initial location. An explicit continuation is
    // a character position in that same pinned page, never another literal seek.
    if !query.is_empty() && offset == 0 {
        let (start, end) = les_core::pdf_source::literal_window(text, query, limit as usize)?;
        Ok((start as u64, end as u64, "literal_match"))
    } else {
        Ok((
            offset,
            offset.saturating_add(limit).min(total),
            "page_range",
        ))
    }
}

#[cfg(test)]
#[test]
fn literal_page_read_continues_with_the_same_query_without_reseeking_or_losing_unicode() {
    let text = format!(
        "{}нужный пункт{}",
        "Предисловие 🌲. ".repeat(10),
        " Продолжение таблицы 日本語. ".repeat(15)
    );
    let query = "нужный пункт";
    let (start, mut end, _) = source_window(&text, query, 0, 80).unwrap();
    let mut combined: String = text
        .chars()
        .skip(start as usize)
        .take((end - start) as usize)
        .collect();
    while end < text.chars().count() as u64 {
        let (next_start, next_end, kind) = source_window(&text, query, end, 80).unwrap();
        assert_eq!(next_start, end);
        assert_eq!(kind, "page_range");
        assert!(next_end > next_start);
        combined.extend(
            text.chars()
                .skip(next_start as usize)
                .take((next_end - next_start) as usize),
        );
        end = next_end;
    }
    assert_eq!(
        combined,
        text.chars().skip(start as usize).collect::<String>()
    );
}

fn source_page(library: &Library, options: &Value) -> Result<Value, &'static str> {
    let source = les_core::pdf_source::resolve(options)?;
    let mut input = options.clone();
    input["source_sha256"] = json!(source.sha256);
    let mut value = read(library, &source.path, &input)?;
    for (key, item) in source.identity.as_object().ok_or("PDF_IDENTITY_REQUIRED")? {
        value[key] = item.clone();
    }
    Ok(value)
}

/// Only server-resolved selectors are accepted by callers of this helper.
pub(crate) fn supervised_source(input: Value) -> Result<Value, String> {
    if input["kind"] == "source_page" {
        return source::read(input, None);
    }
    worker_source(input)
}
pub(crate) use source::ReadLease as SourceLease;
pub(crate) fn source_lease(input: &Value) -> Result<Option<SourceLease>, String> {
    source::lease(input)
}
pub(crate) fn supervised_source_leased(
    input: Value,
    lease: Option<&SourceLease>,
) -> Result<Value, String> {
    if input["kind"] == "source_page" {
        source::read(input, lease)
    } else {
        worker_source(input)
    }
}
fn worker_source(input: Value) -> Result<Value, String> {
    let program = std::env::current_exe().map_err(|_| "PDF_READER_UNAVAILABLE")?;
    let library = std::path::PathBuf::from(
        std::env::var_os("LES_NATIVE_PDFIUM").ok_or("PDFIUM_UNAVAILABLE")?,
    );
    if !library.is_absolute() {
        return Err("PDFIUM_UNAVAILABLE".into());
    }
    let value = les_core::run_native_pdf(
        &json!({"schema":"les.worker-host.v1","program":program,"directory":program.parent(),
        "args":["--serve-pdf-text",library],"context":"les.pdf-text.v1","timeout_ms":if input["ocr"].is_object(){90000}else{30000},"input":input}),
    )?;
    let result = &value["result"];
    if value["status"] == "completed" && result["status"] == "completed" {
        return Ok(result["value"].clone());
    }
    Err(result["code"]
        .as_str()
        .or_else(|| value["code"].as_str())
        .unwrap_or("PDF_SOURCE_WORKER_FAILED")
        .to_owned())
}

fn response(result: Result<Value, &'static str>) -> Value {
    match result {
        Ok(value) => json!({"status":"completed","value":value}),
        Err(code) if code.starts_with("OCR_") => json!({"status":"failed","code":code}),
        Err(code) => json!({"status":"compatibility","code":code}),
    }
}

pub fn extract(asset: &Path, path: &Path) -> Value {
    response(Library::open(asset).and_then(|library| read(&library, path, &Value::Null)))
}

pub(crate) fn convert(asset: &Path, path: &Path, options: &Value) -> Result<Value, &'static str> {
    Library::open(asset).and_then(|library| read(&library, path, options))
}

pub fn serve(asset: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let library = Library::open(asset).map_err(std::io::Error::other)?;
    let mut input = BufReader::new(std::io::stdin().lock());
    let mut output = std::io::stdout().lock();
    let mut frame = Vec::new();
    loop {
        frame.clear();
        if (&mut input).take(64 * 1024).read_until(b'\n', &mut frame)? == 0 {
            return Ok(());
        }
        if !frame.ends_with(b"\n") {
            return Err(std::io::Error::other("PDF_INPUT_LIMIT").into());
        }
        let envelope: Value = serde_json::from_slice(&frame)?;
        let path = envelope["input"]["path"]
            .as_str()
            .ok_or("PDF_PATH_INVALID")
            .map(Path::new);
        let result = if matches!(
            envelope["input"]["kind"].as_str(),
            Some("source_page" | "source_preview")
        ) {
            match source_page(&library, &envelope["input"]) {
                Ok(value) => json!({"status":"completed","value":value}),
                Err(code) => json!({"status":"failed","code":code}),
            }
        } else {
            response(path.and_then(|path| read(&library, path, &envelope["input"])))
        };
        serde_json::to_writer(
            &mut output,
            &json!({"request_id":envelope["request_id"],"result":result}),
        )?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
}
