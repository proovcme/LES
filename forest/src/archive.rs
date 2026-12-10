//! Read archive members in place. Entry names are labels, never extraction paths.
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use zip::ZipArchive;

mod system_tar;

pub(crate) const MAX_ARCHIVE: u64 = 512 * 1024 * 1024;
const MAX_MEMBER: u64 = 8 * 1024 * 1024;
const MAX_UNCOMPRESSED: u64 = 64 * 1024 * 1024;
const MAX_TEXT: usize = 4 * 1024 * 1024;
const MAX_ENTRIES: usize = 4096;
static NONCE: AtomicU64 = AtomicU64::new(0);
const SCRATCH_MARKER: &str = ".les-zip-scratch-v1";

#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
pub struct ArchiveRead {
    pub entries: usize,
    pub indexed_names: usize,
    pub indexed_texts: usize,
    pub skipped: usize,
    pub text_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<ArchiveMember>,
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub struct ArchiveMember {
    pub number: u32,
    pub name: String,
    pub start: usize,
}

#[derive(Debug)]
pub(crate) enum ReadError { Invalid, Changed, Limit, Missing }

pub(crate) fn supports_path(path: &Path) -> bool {
    let name = path.file_name().and_then(|part| part.to_str()).unwrap_or_default().to_ascii_lowercase();
    [".zip", ".7z", ".rar", ".tar", ".tar.gz", ".tgz"].iter().any(|suffix| name.ends_with(suffix))
}

fn is_zip(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
}

struct ReadBudget {
    deadline: Instant,
    remaining: u64,
}

fn member_extension(name: &str) -> String {
    if name.to_ascii_lowercase().ends_with(".tar.gz") {
        return "tar.gz".into();
    }
    Path::new(name).extension().and_then(|part| part.to_str()).unwrap_or_default().to_ascii_lowercase()
}

fn zip64_directory(file: &mut File, locator: &[u8], locator_offset: u64) -> Result<(u64, u64), ReadError> {
    if locator[4..8] != [0, 0, 0, 0] || locator[16..20] != [1, 0, 0, 0] {
        return Err(ReadError::Invalid);
    }
    let offset = u64::from_le_bytes(locator[8..16].try_into().unwrap());
    if offset.checked_add(56).is_none_or(|end| end > locator_offset) {
        return Err(ReadError::Invalid);
    }
    let mut record = [0; 56];
    file.seek(SeekFrom::Start(offset)).map_err(|_| ReadError::Invalid)?;
    file.read_exact(&mut record).map_err(|_| ReadError::Invalid)?;
    if record[..4] != *b"PK\x06\x06" || record[16..24] != [0; 8] || record[24..32] != record[32..40] {
        return Err(ReadError::Invalid);
    }
    let length = u64::from_le_bytes(record[4..12].try_into().unwrap());
    let count = u64::from_le_bytes(record[32..40].try_into().unwrap());
    let size = u64::from_le_bytes(record[40..48].try_into().unwrap());
    let start = u64::from_le_bytes(record[48..56].try_into().unwrap());
    if length < 44 || length.checked_add(offset + 12) != Some(locator_offset)
        || start.checked_add(size).is_none_or(|end| end > offset)
    {
        return Err(ReadError::Invalid);
    }
    Ok((count, size))
}

fn archive_file(path: &Path) -> Result<File, ReadError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(1);
    }
    let file = options.open(path).map_err(|_| ReadError::Missing)?;
    let metadata = file.metadata().map_err(|_| ReadError::Invalid)?;
    if !metadata.is_file() || metadata.len() > MAX_ARCHIVE { return Err(ReadError::Limit); }
    Ok(file)
}

fn open_zip(path: &Path) -> Result<(ZipArchive<File>, String), ReadError> {
    let mut file = archive_file(path)?;
    let metadata = file.metadata().map_err(|_| ReadError::Invalid)?;
    // Bound the central directory before letting the decoder allocate its entry table.
    let tail_len = metadata.len().min(65_535 + 22 + 20);
    if tail_len < 22 { return Err(ReadError::Invalid); }
    file.seek(SeekFrom::End(-(tail_len as i64))).map_err(|_| ReadError::Invalid)?;
    let mut tail = vec![0; tail_len as usize];
    file.read_exact(&mut tail).map_err(|_| ReadError::Invalid)?;
    let end = (0..=tail.len() - 22).rev().find(|&at| {
        tail[at..at + 4] == *b"PK\x05\x06"
            && at + 22 + usize::from(u16::from_le_bytes([tail[at+20], tail[at+21]])) == tail.len()
    }).ok_or(ReadError::Invalid)?;
    let (count, directory) = if end >= 20 && tail[end - 20..end - 16] == *b"PK\x06\x07" {
        let locator_offset = metadata.len() - tail_len + (end - 20) as u64;
        zip64_directory(&mut file, &tail[end - 20..end], locator_offset)?
    } else {
        let count = u16::from_le_bytes([tail[end+10], tail[end+11]]);
        let size = u32::from_le_bytes(tail[end+12..end+16].try_into().unwrap());
        (u64::from(count), u64::from(size))
    };
    if count > MAX_ENTRIES as u64 || directory > 8 * 1024 * 1024 { return Err(ReadError::Limit); }
    file.seek(SeekFrom::Start(0)).map_err(|_| ReadError::Invalid)?;
    let hash = crate::indexer::sha256_open_file(&mut file).ok_or(ReadError::Invalid)?;
    let archive = ZipArchive::new(file).map_err(|_| ReadError::Invalid)?;
    if archive.len() != count as usize || archive.has_duplicate_names() { return Err(ReadError::Invalid); }
    Ok((archive, hash))
}

fn unchanged(archive: ZipArchive<File>, expected: &str) -> Result<(), ReadError> {
    let mut file = archive.into_inner();
    file.seek(SeekFrom::Start(0)).map_err(|_| ReadError::Invalid)?;
    if crate::indexer::sha256_open_file(&mut file).as_deref() == Some(expected) { Ok(()) } else { Err(ReadError::Changed) }
}

fn member_name(file: &zip::read::ZipFile<'_, File>) -> Option<String> {
    let raw = file.name().ok()?;
    if file.is_dir() || file.is_symlink() {
        return None;
    }
    safe_member_name(&raw)
}

fn safe_member_name(raw: &str) -> Option<String> {
    if raw.len() > 1024 || raw.chars().any(char::is_control) { return None; }
    let name = raw.replace('\\', "/");
    if name.contains(':') || name.split('/').any(|part| matches!(part, "" | "." | "..")) {
        return None;
    }
    Some(name)
}

fn member_bytes(archive: &mut ZipArchive<File>, index: usize, size: u64) -> Result<Vec<u8>, ReadError> {
    if size > MAX_MEMBER { return Err(ReadError::Limit); }
    let mut input = archive.by_index(index).map_err(|_| ReadError::Invalid)?;
    let mut bytes = Vec::with_capacity(size as usize);
    (&mut input).take(size + 1).read_to_end(&mut bytes).map_err(|_| ReadError::Invalid)?;
    if bytes.len() as u64 != size { return Err(ReadError::Invalid); }
    Ok(bytes)
}

struct Scratch(PathBuf);

pub(crate) fn clear_scratch(root: &Path) {
    let Ok(meta) = std::fs::symlink_metadata(root) else { return; };
    if !meta.is_dir() { return; }
    let Ok(entries) = std::fs::read_dir(root) else { return; };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(suffix) = name.to_str().and_then(|name| name.strip_prefix("zip-")) else { continue; };
        let parts: Vec<_> = suffix.split('-').collect();
        if parts.len() == 3 && parts.iter().all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
            && entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            let path = entry.path();
            let marker = path.join(SCRATCH_MARKER);
            if std::fs::symlink_metadata(&marker).is_ok_and(|meta| meta.is_file() && meta.len() == suffix.len() as u64)
                && std::fs::read_to_string(marker).is_ok_and(|claim| claim == suffix)
            {
                let _ = std::fs::remove_dir_all(path);
            }
        }
    }
}

impl Scratch {
    fn new(root: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(root)?;
        if !std::fs::symlink_metadata(root)?.is_dir() {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let nonce = NONCE.fetch_add(1, Ordering::Relaxed);
        let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let suffix = format!("{}-{time}-{nonce}", std::process::id());
        let path = root.join(format!("zip-{suffix}"));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path)?;
        let scratch = Self(path);
        File::create_new(scratch.0.join(SCRATCH_MARKER))?.write_all(suffix.as_bytes())?;
        Ok(scratch)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

fn text_member(root: &Path, bytes: &[u8], ext: &str, readers: crate::DocumentReaders,
    budget: &mut ReadBudget, nested: bool) -> Result<(String, bool), ()> {
    let scratch = Scratch::new(root).map_err(|_| ())?;
    let path = scratch.0.join(format!("member.{ext}"));
    let mut file = File::create_new(&path).map_err(|_| ())?;
    file.write_all(bytes).map_err(|_| ())?;
    drop(file);
    if supports_path(&path) {
        if nested { return Err(()); }
        let extracted = read_level(&path, root, readers, None, budget, true).map_err(|_| ())?;
        let limited = extracted.archive.as_ref().is_some_and(|read| read.text_truncated || read.skipped > 0);
        return Ok((extracted.text, limited));
    }
    if matches!(ext, "docx" | "pptx" | "xlsx" | "xlsm" | "xlsb" | "ods" | "epub" | "odt" | "odp")
        || ext == "xls" && bytes.starts_with(b"PK")
    {
        validate_office_package(&path)?;
    }
    let file = crate::indexer::extract_archive_member(&path, ext, readers);
    if file.status == "error" { return Err(()); }
    let limited = file.pdf.as_ref().is_some_and(|pdf| pdf.deferred_pages > 0 || pdf.failed_pages > 0 || pdf.text_truncated)
        || file.publication.as_ref().is_some_and(|read| read.skipped > 0 || read.text_truncated)
        || file.engineering_coverage.as_ref().is_some_and(|read| read.text_truncated || read.reader_reported_gaps);
    Ok((file.content, limited))
}

fn validate_office_package(path: &Path) -> Result<(), ()> {
    let (mut package, _) = open_zip(path).map_err(|_| ())?;
    let mut remaining = MAX_UNCOMPRESSED;
    for index in 0..package.len() {
        let entry = package.by_index(index).map_err(|_| ())?;
        let size = entry.size();
        if size > remaining { return Err(()); }
        let actual = std::io::copy(&mut entry.take(size + 1), &mut std::io::sink()).map_err(|_| ())?;
        if actual != size { return Err(()); }
        remaining -= size;
    }
    Ok(())
}

fn supported(ext: &str, readers: crate::DocumentReaders) -> bool {
    (crate::model::is_text_extractable(ext) && ext != "zip"
        && (!matches!(ext, "dwg" | "rvt" | "ifc") || readers.engineering(ext).is_some()))
        || ext == "doc" && readers.legacy_word.is_some()
}

pub(crate) fn read(
    path: &Path, scratch: &Path, readers: crate::DocumentReaders, selection: Option<(&[u32], &str)>,
) -> Result<crate::FormatText, ReadError> {
    let mut budget = ReadBudget { deadline: Instant::now() + Duration::from_secs(30), remaining: MAX_UNCOMPRESSED };
    read_level(path, scratch, readers, selection, &mut budget, false)
}

fn read_level(path: &Path, scratch: &Path, readers: crate::DocumentReaders,
    selection: Option<(&[u32], &str)>, budget: &mut ReadBudget, nested: bool)
    -> Result<crate::FormatText, ReadError>
{
    if !is_zip(path) {
        return system_tar::read(path, scratch, readers, selection, budget, nested);
    }
    let (mut archive, hash) = open_zip(path)?;
    if selection.is_some_and(|(_, expected)| expected != hash) { return Err(ReadError::Changed); }
    let indexes: Vec<_> = match selection {
        Some((members, _)) => members.iter().map(|number| *number as usize).collect(),
        None => (0..archive.len()).collect(),
    };
    let mut read = ArchiveRead { entries: indexes.len(), source_sha256: Some(hash.clone()), ..Default::default() };
    let mut text = String::new();
    for (offset, index) in indexes.into_iter().enumerate() {
        if Instant::now() >= budget.deadline || text.len() >= MAX_TEXT - 1025 {
            read.skipped += read.entries - offset;
            read.text_truncated = true;
            break;
        }
        let Ok(raw) = archive.by_index_raw(index) else { read.skipped += 1; continue; };
        if raw.is_dir() { continue; }
        let Some(name) = member_name(&raw) else { read.skipped += 1; continue; };
        let ext = member_extension(&name);
        let size = raw.size();
        let allowed = !raw.encrypted() && size <= MAX_MEMBER && size <= budget.remaining
            && (supported(&ext, readers) || !nested && supports_path(Path::new(&name)));
        drop(raw);
        read.members.push(ArchiveMember { number: index as u32, name: name.clone(), start: text.len() });
        text.push_str(&name);
        text.push('\n');
        read.indexed_names += 1;
        if !allowed { read.skipped += 1; continue; }
        budget.remaining -= size;
        let content = member_bytes(&mut archive, index, size)
            .and_then(|bytes| text_member(scratch, &bytes, &ext, readers, budget, nested).map_err(|_| ReadError::Invalid));
        match content {
            Ok((content, limited)) if !content.trim().is_empty() => {
                let mut end = content.len().min(MAX_TEXT - text.len() - 1);
                while !content.is_char_boundary(end) { end -= 1; }
                text.push_str(&content[..end]);
                text.push('\n');
                read.indexed_texts += 1;
                read.text_truncated |= limited || end < content.len();
            }
            _ => read.skipped += 1,
        }
    }
    unchanged(archive, &hash)?;
    Ok(crate::FormatText {
        text, ocr: false, pdf: None, archive: Some(read), publication: None,
        engineering_coverage: None, engineering_excerpt: None, project_data: None,
    })
}

pub(crate) fn download(path: &Path, member: u32, expected: &str) -> Result<(String, Vec<u8>), ReadError> {
    if !is_zip(path) {
        return system_tar::download(path, member, expected);
    }
    let (mut archive, hash) = open_zip(path)?;
    if !hash.eq_ignore_ascii_case(expected) { return Err(ReadError::Changed); }
    let raw = archive.by_index_raw(member as usize).map_err(|_| ReadError::Missing)?;
    let name = member_name(&raw).filter(|_| !raw.encrypted()).ok_or(ReadError::Invalid)?;
    let size = raw.size();
    drop(raw);
    let bytes = member_bytes(&mut archive, member as usize, size)?;
    unchanged(archive, &hash)?;
    Ok((name, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_removes_only_claimed_archive_scratch() {
        let parent = Scratch::new(&std::env::temp_dir()).unwrap();
        let unclaimed = parent.0.join("zip-123-456-789");
        std::fs::create_dir(&unclaimed).unwrap();
        std::fs::write(unclaimed.join("original.txt"), b"Keep these bytes").unwrap();
        let claimed = Scratch::new(&parent.0).unwrap();
        std::fs::write(claimed.0.join("member.txt"), b"Temporary member").unwrap();
        clear_scratch(&parent.0);
        assert!(!claimed.0.exists());
        assert_eq!(std::fs::read(unclaimed.join("original.txt")).unwrap(), b"Keep these bytes");
    }
}
