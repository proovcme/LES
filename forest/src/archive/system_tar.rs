use super::*;
use std::collections::HashSet;
use std::process::{Command, Stdio};

struct Member {
    raw: String,
    name: String,
}

fn program() -> Result<PathBuf, ReadError> {
    #[cfg(windows)]
    let path = PathBuf::from(std::env::var_os("SystemRoot").ok_or(ReadError::Invalid)?)
        .join("System32").join("tar.exe");
    #[cfg(not(windows))]
    let path = PathBuf::from("/usr/bin/bsdtar");
    if path.is_absolute() && path.is_file() { Ok(path) } else { Err(ReadError::Invalid) }
}

fn output(path: &Path, args: &[&str], member: Option<&str>, limit: u64, deadline: Instant)
    -> Result<Vec<u8>, ReadError>
{
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() { return Err(ReadError::Limit); }
    let mut command = Command::new(program()?);
    command.args(args).arg(path).env_remove("TAR_OPTIONS")
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    if let Some(name) = member { command.arg("--").arg(name); }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command.spawn().map_err(|_| ReadError::Invalid)?;
    let stdout = child.stdout.take().ok_or(ReadError::Invalid)?;
    let drain = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.take(limit + 1).read_to_end(&mut bytes).map_err(|_| ReadError::Invalid)?;
        if bytes.len() as u64 > limit { Err(ReadError::Limit) } else { Ok(bytes) }
    });
    let stop = Instant::now() + remaining.min(Duration::from_secs(8));
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() < stop => std::thread::sleep(Duration::from_millis(8)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(ReadError::Limit);
            }
        }
    };
    let bytes = drain.join().map_err(|_| ReadError::Invalid)??;
    if status?.success() { Ok(bytes) } else { Err(ReadError::Invalid) }
}

fn listing(path: &Path, deadline: Instant) -> Result<Vec<Option<Member>>, ReadError> {
    let names = output(path, &["-tf"], None, 4 * 1024 * 1024, deadline)?;
    let details = output(path, &["-tvf"], None, 5 * 1024 * 1024, deadline)?;
    let names = std::str::from_utf8(&names).map_err(|_| ReadError::Invalid)?;
    let details = std::str::from_utf8(&details).map_err(|_| ReadError::Invalid)?;
    let mut used = HashSet::new();
    let mut result = Vec::new();
    let mut metadata = details.lines();
    for raw in names.lines() {
        if result.len() >= MAX_ENTRIES { return Err(ReadError::Limit); }
        let details = metadata.next().ok_or(ReadError::Invalid)?;
        // bsdtar uses patterns for extraction. Keep entries that can be used
        // as literal patterns and reject duplicate names and special entries.
        let literal = raw.strip_prefix("./").unwrap_or(raw);
        let safe = details.starts_with('-') && !literal.contains(['*', '?', '[', ']', '\\']);
        let member = if safe {
            safe_member_name(literal).map(|name| Member { raw:raw.into(), name })
        } else {
            None
        };
        if member.as_ref().is_some_and(|item| !used.insert(item.name.clone())) {
            return Err(ReadError::Invalid);
        }
        result.push(member);
    }
    if metadata.next().is_some() { return Err(ReadError::Invalid); }
    Ok(result)
}

fn digest(file: &mut File) -> Result<String, ReadError> {
    file.seek(SeekFrom::Start(0)).map_err(|_| ReadError::Invalid)?;
    crate::indexer::sha256_open_file(file).ok_or(ReadError::Invalid)
}

fn verify(path: &Path, original: &mut File, expected: &str) -> Result<(), ReadError> {
    let mut current = archive_file(path)?;
    if digest(original)? == expected && digest(&mut current)? == expected {
        Ok(())
    } else {
        Err(ReadError::Changed)
    }
}

pub(super) fn read(
    path: &Path, scratch: &Path, readers: crate::DocumentReaders, selection: Option<(&[u32], &str)>,
    budget: &mut ReadBudget, nested: bool,
) -> Result<crate::FormatText, ReadError> {
    let mut file = archive_file(path)?;
    let hash = digest(&mut file)?;
    if selection.is_some_and(|(_, expected)| expected != hash) { return Err(ReadError::Changed); }
    let deadline = budget.deadline;
    let members = listing(path, deadline)?;
    let indexes = selection.map_or_else(|| (0..members.len() as u32).collect(), |(ids, _)| ids.to_vec());
    let mut read = ArchiveRead { entries: indexes.len(), source_sha256: Some(hash.clone()), ..Default::default() };
    let mut text = String::new();
    for (offset, number) in indexes.into_iter().enumerate() {
        if Instant::now() >= deadline || text.len() >= MAX_TEXT - 1025 {
            read.skipped += read.entries - offset;
            read.text_truncated = true;
            break;
        }
        let Some(member) = members.get(number as usize).and_then(Option::as_ref) else {
            read.skipped += 1;
            continue;
        };
        read.members.push(ArchiveMember { number, name: member.name.clone(), start: text.len() });
        text.push_str(&member.name);
        text.push('\n');
        read.indexed_names += 1;
        let ext = member_extension(&member.name);
        if budget.remaining == 0 || !(supported(&ext, readers) || !nested && supports_path(Path::new(&member.name))) {
            read.skipped += 1;
            continue;
        }
        let bytes = output(path, &["-xOnf"], Some(&member.raw), budget.remaining.min(MAX_MEMBER), deadline);
        let content = bytes.and_then(|bytes| {
            budget.remaining -= bytes.len() as u64;
            text_member(scratch, &bytes, &ext, readers, budget, nested).map_err(|_| ReadError::Invalid)
        });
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
    verify(path, &mut file, &hash)?;
    Ok(crate::FormatText {
        text, ocr: false, pdf: None, archive: Some(read), publication: None,
        engineering_coverage: None, engineering_excerpt: None, project_data: None,
    })
}

pub(super) fn download(path: &Path, number: u32, expected: &str) -> Result<(String, Vec<u8>), ReadError> {
    let mut file = archive_file(path)?;
    let hash = digest(&mut file)?;
    if !hash.eq_ignore_ascii_case(expected) { return Err(ReadError::Changed); }
    let deadline = Instant::now() + Duration::from_secs(18);
    let members = listing(path, deadline)?;
    let member = members.get(number as usize).ok_or(ReadError::Missing)?.as_ref().ok_or(ReadError::Invalid)?;
    let bytes = output(path, &["-xOnf"], Some(&member.raw), MAX_MEMBER, deadline)?;
    verify(path, &mut file, &hash)?;
    Ok((member.name.clone(), bytes))
}
