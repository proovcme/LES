use serde::{Deserialize, Serialize};

#[derive(Default, Deserialize, Serialize)]
pub struct SearchQuery {
    #[serde(default)]
    pub q: String,
    pub species: Option<String>,
    pub grove: Option<String>,
    #[serde(default)]
    pub dups: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    pub folder: Option<String>,
    pub topic: Option<String>,
    pub manual_topic: Option<String>,
    pub roots: Option<String>,
    pub min_size: Option<i64>,
    pub after: Option<i64>,
    pub before: Option<i64>,
    pub versions: Option<bool>,
    pub all: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileRecord {
    pub id: i64,
    pub path: String,
    pub rel_path: String,
    pub name: String,
    pub dir_rel: String,
    pub grove: String,
    pub ext: String,
    pub species: String,
    pub size: u64,
    pub mtime: i64,
    #[serde(skip)]
    pub mtime_ns: u32,
    pub hash: Option<String>,
    pub dup_group: Option<String>,
    pub dup_count: u32,
    pub version_group: Option<String>,
    pub version_count: u32,
    pub is_latest_version: bool,
    pub x: f64,
    pub z: f64,
    pub sx: f64,
    pub sz: f64,
    pub height: f64,
    pub freshness: f64,
    pub text_status: String,
    pub text_len: usize,
    pub snippet_preview: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroveInfo {
    pub id: String,
    pub label: String,
    pub count: usize,
    pub total_size: u64,
    pub x: f64,
    pub z: f64,
    pub radius: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForestCompactTree {
    pub id: i64,
    pub n: String,  // name
    pub g: String,  // grove
    pub s: String,  // species
    pub e: String,  // ext
    pub sz: u64,    // size
    pub mt: i64,    // mtime
    pub dc: u32,    // dup_count
    pub vc: u32,    // version_count
    pub x: f32,     // folder layout x
    pub z: f32,     // folder layout z
    pub sx: f32,    // semantic layout x
    pub scz: f32,   // semantic layout z
    pub h: f32,     // tree height
    pub f: f32,     // freshness 0..1
    pub ts: String, // text_status
    pub dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForestPayload {
    pub root: String,
    pub groves: Vec<GroveInfo>,
    pub semantic_groves: Vec<GroveInfo>,
    pub manual_topics: Vec<TopicGroup>,
    pub trees: Vec<ForestCompactTree>,
    pub extent: f64,
    pub semantic_extent: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopicGroup {
    pub key: String,
    pub label: String,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileAnnotations {
    pub summary: String,
    pub topics: Vec<String>,
    pub suggested_topic: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub id: i64,
    pub name: String,
    pub rel_path: String,
    pub grove: String,
    pub ext: String,
    pub species: String,
    pub size: u64,
    pub mtime: i64,
    pub dup_count: u32,
    pub version_count: u32,
    pub is_latest_version: bool,
    pub x: f64,
    pub z: f64,
    pub sx: f64,
    pub scz: f64,
    pub height: f64,
    pub score: f64,
    pub match_kind: String, // "exact" | "hybrid" | "semantic" | "browse"
    pub snippet: String,
    pub text_status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResponse {
    pub query: String,
    pub total: usize,
    pub elapsed_ms: f64,
    pub hits: Vec<SearchHit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineeringStop {
    TimeLimit,
    RecordLimit,
    ReaderLimit,
    ReaderError,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineeringCoverage {
    pub records_read: usize,
    pub records_indexed: usize,
    pub records_omitted: Option<u64>,
    pub reader_reported_gaps: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reader_stop: Option<EngineeringStop>,
    pub text_truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineeringField {
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineeringExcerpt {
    pub title: Option<String>,
    pub fields: Vec<EngineeringField>,
    pub raw: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileDetail {
    pub file: FileRecord,
    pub text_preview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdf_read: Option<crate::PdfRead>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_read: Option<crate::archive::ArchiveRead>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engineering_coverage: Option<EngineeringCoverage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_data: Option<serde_json::Value>,
    pub annotations: FileAnnotations,
    pub versions: Vec<FileSibling>,
    pub duplicates: Vec<FileSibling>,
    pub neighbors: Vec<FileSibling>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileSibling {
    pub id: i64,
    pub name: String,
    pub rel_path: String,
    pub grove: String,
    pub species: String,
    pub size: u64,
    pub mtime: i64,
    pub x: f64,
    pub z: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeciesCount {
    pub species: String,
    pub label: String,
    pub count: usize,
    pub total_size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexProgress {
    #[serde(skip)]
    pub completed_generation: Option<u64>,
    #[serde(skip)]
    pub started_generation: Option<u64>,
    pub phase: String, // "scanning" | "extracting" | "ocr" | "embedding" | "ready"
    pub root: String,
    pub total_files: usize,
    pub total_size: u64,
    pub text_extracted: usize,
    pub text_total: usize,
    pub ocr_done: usize,
    pub ocr_total: usize,
    pub neural_done: usize,
    pub neural_total: usize,
    pub vec_bytes: u64,
    pub semantic_enabled: bool,
    pub db_bytes: u64,
    pub dup_files: usize,
    pub dup_groups: usize,
    pub dup_wasted_bytes: u64,
    pub scan_ms: u64,
    pub extract_ms: u64,
    pub ocr_ms: u64,
    pub neural_ms: u64,
    pub species: Vec<SpeciesCount>,
    pub groves: Vec<GroveInfo>,
}

pub fn classify_species(ext: &str) -> &'static str {
    match ext {
        "pdf" => "pdf",
        "doc" | "docx" | "odt" | "rtf" | "txt" | "md" | "markdown" | "html" | "htm" | "epub"
        | "eml" | "msg" | "log" | "tex" | "pages" | "fb2" => "text",
        "xls" | "xlsx" | "xlsm" | "xlsb" | "ods" | "csv" | "tsv" | "numbers" | "parquet" => "table",
        "ppt" | "pptx" | "odp" | "key" => "slides",
        "png" | "jpg" | "jpeg" | "bmp" | "gif" | "tif" | "tiff" | "webp" | "svg" | "heic"
        | "ico" | "psd" | "ai" => "image",
        "dwg" | "dxf" | "rvt" | "ifc" => "cad",
        "rs" | "py" | "js" | "ts" | "jsx" | "tsx" | "svelte"
        | "c" | "cpp" | "cc" | "h" | "hpp" | "go" | "java" | "kt" | "swift" | "cs" | "php"
        | "rb" | "sh" | "zsh" | "bash" | "ps1" | "sql" | "json" | "yaml" | "yml" | "toml"
        | "xml" | "ini" | "cfg" | "asm" | "s" | "n" | "css" | "scss" | "vue" | "cmake" => "code",
        "mp4" | "mov" | "avi" | "mkv" | "webm" | "mp3" | "wav" | "flac" | "m4a" | "ogg" | "aac"
        | "srt" => "media",
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "dmg" | "iso" | "pkg" | "exe"
        | "msi" | "torrent" => "archive",
        _ => "other",
    }
}

pub fn species_label(species: &str) -> &'static str {
    match species {
        "pdf" => "Ель · PDF",
        "text" => "Дуб · Документы",
        "table" => "Берёза · Таблицы",
        "slides" => "Клён · Презентации",
        "image" => "Кипарис · Изображения",
        "cad" => "Лиственница · CAD/BIM",
        "code" => "Сосна · Код",
        "media" => "Осина · Медиа",
        "archive" => "Пень · Архивы",
        _ => "Можжевельник · Прочее",
    }
}

pub(crate) fn is_publication(ext: &str) -> bool {
    matches!(ext, "pptx" | "epub" | "fb2" | "odt" | "odp" | "html" | "htm")
}

pub fn is_text_extractable(ext: &str) -> bool {
    matches!(
        ext,
        "pdf"
            | "zip"
            | "epub"
            | "fb2"
            | "odt"
            | "odp"
            | "dwg"
            | "dxf"
            | "ifc"
            | "rvt"
            | "docx"
            | "pptx"
            | "xlsx"
            | "xlsm"
            | "xls"
            | "xlsb"
            | "ods"
            | "txt"
            | "md"
            | "markdown"
            | "csv"
            | "tsv"
            | "json"
            | "yaml"
            | "yml"
            | "toml"
            | "xml"
            | "html"
            | "htm"
            | "ini"
            | "cfg"
            | "log"
            | "rs"
            | "py"
            | "js"
            | "ts"
            | "jsx"
            | "tsx"
            | "svelte"
            | "c"
            | "cpp"
            | "cc"
            | "h"
            | "hpp"
            | "go"
            | "java"
            | "kt"
            | "swift"
            | "cs"
            | "php"
            | "rb"
            | "sh"
            | "zsh"
            | "bash"
            | "ps1"
            | "sql"
            | "css"
            | "scss"
            | "asm"
            | "s"
            | "srt"
            | "eml"
            | "tex"
    )
}

pub fn is_ocr_image(ext: &str) -> bool {
    matches!(
        ext,
        "png" | "jpg" | "jpeg" | "webp" | "bmp" | "heic" | "tif" | "tiff"
    )
}
