//! Durable per-file undo records in the same SQLite database as the catalog.
//! Staging links make the final publication exclusive, including on retry.
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection};

use crate::indexer::sha256_file;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub fn epoch(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("SELECT epoch FROM organize_epoch", [], |row| row.get(0))
}

pub fn advance(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("UPDATE organize_epoch SET epoch=epoch+1 RETURNING epoch", [], |row| row.get(0))
}

pub fn latest(conn: &Connection, root: &Path) -> rusqlite::Result<Option<i64>> {
    conn.query_row("SELECT max(batch) FROM organize_log WHERE root=?1", [root.to_string_lossy()], |r| r.get(0))
}

fn stage(path: &Path, id: i64, role: &str) -> PathBuf {
    path.with_file_name(format!(".les-{role}-{id:x}.tmp"))
}

fn present(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn regular_digest(path: &Path) -> Result<String> {
    if path.canonicalize()? != path || !fs::symlink_metadata(path)?.is_file() {
        return Err("Путь к файлу изменился".into());
    }
    sha256_file(path).ok_or_else(|| "Не удалось проверить содержимое файла".into())
}

fn verify(path: &Path, expected: &str) -> Result<()> {
    if regular_digest(path)? != expected {
        return Err("Содержимое файла изменилось".into());
    }
    Ok(())
}

fn make_stage(src: &Path, temp: &Path, link: bool) -> Result<()> {
    if link {
        match fs::hard_link(src, temp) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => return Err(e.into()),
            Err(_) => {}
        }
    }
    File::create_new(temp)?;
    fs::copy(src, temp)?;
    File::open(temp)?.sync_all()?;
    Ok(())
}

pub fn apply_file(conn: &Connection, batch: i64, root: &Path, src: &Path, dst: &Path, mode: &str) -> Result<()> {
    if !src.starts_with(root) {
        return Err("Файл вне выбранной папки".into());
    }
    let digest = regular_digest(src)?;
    let id: i64 = conn.query_row(
        "INSERT INTO organize_log(id, batch, root, src, dst, digest, mode, phase)
         VALUES((random() >> 1), ?1, ?2, ?3, ?4, ?5, ?6, 'intent') RETURNING id",
        params![batch, root.to_string_lossy(), src.to_string_lossy(), dst.to_string_lossy(), digest, mode],
        |r| r.get(0))?;
    let temp = stage(dst, id, "apply");
    make_stage(src, &temp, mode == "move")?;
    verify(&temp, &digest)?;
    fs::hard_link(&temp, dst)?;
    conn.execute("UPDATE organize_log SET phase='published' WHERE id=?1", [id])?;
    remove_if_present(&temp)?;
    if mode == "move" {
        verify(dst, &digest)?;
        verify(src, &digest)?;
        fs::remove_file(src)?;
    }
    conn.execute("UPDATE organize_log SET phase='done' WHERE id=?1", [id])?;
    Ok(())
}

struct Entry {
    id: i64,
    src: PathBuf,
    dst: PathBuf,
    digest: String,
    mode: String,
    phase: String,
}

fn undo_file(conn: &Connection, e: &Entry) -> Result<()> {
    let dst = &e.dst;
    let src = &e.src;
    // Refuse to follow a directory replaced by a symlink after the operation.
    let destination_parent = dst.parent().ok_or("Недопустимый путь назначения")?;
    if destination_parent.canonicalize()? != destination_parent {
        return Err("Каталог назначения изменился".into());
    }
    if e.mode == "move" {
        let parent = src.parent().ok_or("Недопустимый исходный путь")?;
        let existing = parent.ancestors().find(|ancestor| ancestor.exists())
            .ok_or("Исходный каталог недоступен")?;
        if existing.canonicalize()? != existing {
            return Err("Исходный каталог изменился".into());
        }
        if !parent.exists() && e.phase != "intent" {
            verify(dst, &e.digest)?;
            fs::create_dir_all(parent)?;
        }
    }
    let forward = stage(dst, e.id, "apply");
    let reverse = stage(src, e.id, "undo");
    if e.phase == "intent" {
        // A crash before publication or an exclusive-create collision: the
        // destination belongs to us only if it is our staging link.
        if present(dst)? && present(&forward)? && same_file::is_same_file(dst, &forward)? {
            verify(dst, &e.digest)?;
            fs::remove_file(dst)?;
        }
        remove_if_present(&forward)?;
        return Ok(());
    }

    if e.phase != "restored" {
        if present(dst)? {
            verify(dst, &e.digest)?;
        } else if e.mode == "move" {
            return Err("Перемещённый файл отсутствует".into());
        }

        if e.mode == "move" {
            if present(src)? {
                // In 'published' the forward unlink may not have happened.
                // In 'restoring' the exclusive reverse publication may have happened.
                if e.phase == "published" {
                    verify(src, &e.digest)?;
                } else if e.phase == "restoring" && present(&reverse)? && same_file::is_same_file(src, &reverse)? {
                    verify(src, &e.digest)?;
                } else {
                    return Err("Исходное имя уже занято".into());
                }
            } else {
                conn.execute("UPDATE organize_log SET phase='restoring' WHERE id=?1", [e.id])?;
                remove_if_present(&reverse)?;
                make_stage(dst, &reverse, true)?;
                verify(&reverse, &e.digest)?;
                fs::hard_link(&reverse, src)?;
            }
        }
        conn.execute("UPDATE organize_log SET phase='restored' WHERE id=?1", [e.id])?;
    }

    if present(dst)? {
        verify(dst, &e.digest)?;
        if e.mode == "move" {
            verify(src, &e.digest)?;
        }
        fs::remove_file(dst)?;
    }
    if e.mode == "move" {
        remove_if_present(&reverse)?;
    }
    remove_if_present(&forward)?;
    Ok(())
}

pub fn undo(conn: &Connection, root: &Path) -> Result<(usize, Vec<String>)> {
    let batch = latest(conn, root)?.ok_or("Нет операции для отмены")?;
    let mut stmt = conn.prepare("SELECT id,src,dst,digest,mode,phase FROM organize_log WHERE batch=?1 AND root=?2 ORDER BY sequence DESC")?;
    let entries = stmt.query_map(params![batch, root.to_string_lossy()], |r| Ok(Entry {
        id: r.get(0)?, src: PathBuf::from(r.get::<_, String>(1)?), dst: PathBuf::from(r.get::<_, String>(2)?),
        digest: r.get(3)?, mode: r.get(4)?, phase: r.get(5)?
    }))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let mut restored = 0;
    let mut conflicts = Vec::new();
    for entry in &entries {
        if let Err(error) = undo_file(conn, entry) {
            let name = entry.src.strip_prefix(root).unwrap_or(&entry.src);
            conflicts.push(format!("{} — {error}", name.display()));
        } else {
            conn.execute("DELETE FROM organize_log WHERE id=?1", [entry.id])?;
            restored += 1;
        }
    }
    Ok((restored, conflicts))
}
