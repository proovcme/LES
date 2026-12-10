use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

use rusqlite::{params, Connection, OptionalExtension, Result};

use crate::model::{
    species_label, EngineeringCoverage, FileDetail, FileRecord, FileSibling, ForestCompactTree,
    GroveInfo, SearchHit, SearchResponse, SpeciesCount,
};
use crate::neural::NeuralEmbedder;
use crate::semantic::{embed_query, NeuralIndex, VectorIndex};

pub fn init_db(db_path: &Path) -> Result<Connection> {
    if let Some(parent) = db_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let conn = Connection::open(db_path)?;
    conn.execute_batch(
        "
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = FULL;
        PRAGMA temp_store = MEMORY;
        PRAGMA cache_size = -32000;

        CREATE TABLE IF NOT EXISTS workspace_folder(singleton INTEGER PRIMARY KEY CHECK(singleton=1), path TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS workspace_roots(path TEXT PRIMARY KEY NOT NULL);
        CREATE TABLE IF NOT EXISTS workspace_scan(singleton INTEGER PRIMARY KEY CHECK(singleton=1), recipe TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS semantic_roots(path TEXT PRIMARY KEY);
        CREATE TABLE IF NOT EXISTS organize_log (
            sequence INTEGER PRIMARY KEY, id INTEGER UNIQUE NOT NULL, batch INTEGER NOT NULL, root TEXT NOT NULL,
            src TEXT NOT NULL, dst TEXT NOT NULL, digest TEXT NOT NULL,
            mode TEXT NOT NULL, phase TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS organize_epoch (epoch INTEGER NOT NULL);
        INSERT INTO organize_epoch SELECT 0 WHERE NOT EXISTS (SELECT 1 FROM organize_epoch);
        CREATE TABLE IF NOT EXISTS files (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            path TEXT NOT NULL UNIQUE,
            rel_path TEXT NOT NULL,
            name TEXT NOT NULL,
            dir_rel TEXT NOT NULL,
            grove TEXT NOT NULL,
            ext TEXT NOT NULL,
            species TEXT NOT NULL,
            size INTEGER NOT NULL,
            mtime INTEGER NOT NULL,
            hash TEXT,
            dup_group TEXT,
            dup_count INTEGER NOT NULL DEFAULT 1,
            version_group TEXT,
            version_count INTEGER NOT NULL DEFAULT 1,
            is_latest_version INTEGER NOT NULL DEFAULT 1,
            x REAL NOT NULL,
            z REAL NOT NULL,
            sx REAL NOT NULL DEFAULT 0,
            sz REAL NOT NULL DEFAULT 0,
            height REAL NOT NULL,
            freshness REAL NOT NULL,
            text_status TEXT NOT NULL DEFAULT 'pending',
            text_len INTEGER NOT NULL DEFAULT 0,
            snippet_preview TEXT NOT NULL DEFAULT '',
            engineering_coverage TEXT,
            pdf_read TEXT,
            archive_read TEXT,
            project_data TEXT,
            mtime_ns INTEGER NOT NULL DEFAULT 0
        );

        CREATE INDEX IF NOT EXISTS idx_files_species ON files(species);
        CREATE INDEX IF NOT EXISTS idx_files_grove ON files(grove);
        CREATE INDEX IF NOT EXISTS idx_files_dup ON files(dup_group);
        CREATE INDEX IF NOT EXISTS idx_files_size ON files(size DESC);

        CREATE VIRTUAL TABLE IF NOT EXISTS files_fts USING fts5(
            name,
            rel_path,
            grove,
            content,
            registry,
            tokenize = 'unicode61'
        );

        CREATE TABLE IF NOT EXISTS folder_file_topics (
            path TEXT NOT NULL, topic_key TEXT NOT NULL, label TEXT NOT NULL,
            PRIMARY KEY(path, topic_key)
        );
        CREATE INDEX IF NOT EXISTS idx_folder_file_topics_key ON folder_file_topics(topic_key);

        CREATE TABLE IF NOT EXISTS groves (
            id TEXT PRIMARY KEY,
            label TEXT NOT NULL,
            count INTEGER NOT NULL,
            total_size INTEGER NOT NULL,
            x REAL NOT NULL,
            z REAL NOT NULL,
            radius REAL NOT NULL
        );

        CREATE TABLE IF NOT EXISTS semantic_groves (
            id TEXT PRIMARY KEY,
            label TEXT NOT NULL,
            count INTEGER NOT NULL,
            total_size INTEGER NOT NULL,
            x REAL NOT NULL,
            z REAL NOT NULL,
            radius REAL NOT NULL
        );
        ",
    )?;
    // Safe migration if upgrading from v0.2.0 schema without sx/sz/vec
    let _ = conn.execute("ALTER TABLE files ADD COLUMN sx REAL NOT NULL DEFAULT 0", []);
    let _ = conn.execute("ALTER TABLE files ADD COLUMN sz REAL NOT NULL DEFAULT 0", []);
    let _ = conn.execute("ALTER TABLE files ADD COLUMN vec BLOB", []);
    let _ = conn.execute("ALTER TABLE files ADD COLUMN version_group TEXT", []);
    let _ = conn.execute("ALTER TABLE files ADD COLUMN version_count INTEGER NOT NULL DEFAULT 1", []);
    let _ = conn.execute("ALTER TABLE files ADD COLUMN is_latest_version INTEGER NOT NULL DEFAULT 1", []);
    let _ = conn.execute("ALTER TABLE files ADD COLUMN mtime_ns INTEGER NOT NULL DEFAULT 0", []);
    let has_coverage = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('files') WHERE name = 'engineering_coverage')",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if !has_coverage {
        conn.execute("ALTER TABLE files ADD COLUMN engineering_coverage TEXT", [])?;
    }
    let has_project_data = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('files') WHERE name = 'project_data')",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if !has_project_data {
        conn.execute("ALTER TABLE files ADD COLUMN project_data TEXT", [])?;
    }
    let has_pdf_read = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('files') WHERE name = 'pdf_read')",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if !has_pdf_read {
        conn.execute("ALTER TABLE files ADD COLUMN pdf_read TEXT", [])?;
    }
    let has_archive_read = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('files') WHERE name = 'archive_read')",
        [], |row| row.get::<_, bool>(0),
    )?;
    if !has_archive_read {
        conn.execute("ALTER TABLE files ADD COLUMN archive_read TEXT", [])?;
    }
    let has_registry_column = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('files_fts') WHERE name='registry')", [],
        |row| row.get::<_, bool>(0),
    )?;
    if !has_registry_column {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(
            "ALTER TABLE files_fts RENAME TO files_fts_before_registry;
             CREATE VIRTUAL TABLE files_fts USING fts5(name,rel_path,grove,content,registry,tokenize='unicode61');
             INSERT INTO files_fts(rowid,name,rel_path,grove,content,registry)
             SELECT old.rowid,old.name,old.rel_path,old.grove,old.content,NULL
             FROM files_fts_before_registry old JOIN files f ON f.id=old.rowid;
             DROP TABLE files_fts_before_registry;",
        )?;
        tx.commit()?;
    }
    let tx = conn.unchecked_transaction()?;
    {
        let mut load = tx.prepare(
            "SELECT f.id,f.project_data FROM files f JOIN files_fts on files_fts.rowid=f.id
             WHERE f.project_data IS NOT NULL AND files_fts.registry IS NULL AND f.id>?1
             ORDER BY f.id LIMIT 64",
        )?;
        let mut save = tx.prepare("UPDATE files_fts SET registry=?2 WHERE rowid=?1")?;
        let mut after = 0i64;
        loop {
            let batch = load.query_map([after], |row| Ok((row.get::<_, i64>(0)?,row.get::<_, String>(1)?)))?
                .collect::<Result<Vec<_>>>()?;
            if batch.is_empty() { break; }
            for (id, data) in batch {
                let projection = serde_json::from_str(&data).ok()
                    .map_or_else(String::new, |data| crate::registry::search_projection(&data));
                save.execute(params![id,projection])?;
                after = id;
            }
        }
    }
    tx.commit()?;
    Ok(conn)
}

pub fn workspace_roots(conn: &Connection) -> Result<Vec<std::path::PathBuf>> {
    let mut statement = conn.prepare("SELECT path FROM workspace_roots ORDER BY path")?;
    let paths = statement.query_map([], |row| row.get::<_, String>(0).map(std::path::PathBuf::from))?;
    paths.collect()
}

pub fn replace_scan(
    conn: &mut Connection,
    files: &[FileRecord],
    groves: &[GroveInfo],
    sem_groves: &[GroveInfo],
    recipe: &str,
) -> Result<Vec<(i64, bool)>> {
    let tx = conn.transaction()?;
    let previous: Option<String> = tx.query_row(
        "SELECT recipe FROM workspace_scan WHERE singleton=1", [], |row| row.get(0),
    ).optional()?;
    if previous.as_deref() != Some(recipe) {
        let mime_upgrade = recipe.strip_prefix("forest.readers.v4:").is_some_and(|current| {
            previous.as_deref().and_then(|value| value.strip_prefix("forest.readers.v3:")) == Some(current)
        });
        if mime_upgrade {
            // Archives may contain a saved message. Re-read them at the next scan too.
            tx.execute("UPDATE files SET text_status='pending'
                WHERE ext IN ('eml','zip','tar','tgz','gz','7z','rar')", [])?;
        } else {
            tx.execute("DELETE FROM files", [])?;
            tx.execute("DELETE FROM files_fts", [])?;
        }
        tx.execute(
            "INSERT INTO workspace_scan(singleton,recipe) VALUES(1,?1)
             ON CONFLICT(singleton) DO UPDATE SET recipe=excluded.recipe", [recipe],
        )?;
    }
    tx.execute_batch("CREATE TEMP TABLE IF NOT EXISTS scan_seen (id INTEGER PRIMARY KEY); DELETE FROM scan_seen;")?;
    tx.execute("DELETE FROM groves", [])?;
    tx.execute("DELETE FROM semantic_groves", [])?;
    let mut ids = Vec::with_capacity(files.len());
    {
        let mut stmt_file = tx.prepare(
            "INSERT INTO files (
                path, rel_path, name, dir_rel, grove, ext, species, size, mtime,
                hash, dup_group, dup_count, version_group, version_count, is_latest_version,
                x, z, sx, sz, height, freshness,
                text_status, text_len, snippet_preview, mtime_ns
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25)",
        )?;
        let mut stmt_fts = tx.prepare(
            "INSERT INTO files_fts (rowid, name, rel_path, grove, content)
             VALUES (?1, ?2, ?3, ?4, '')",
        )?;
        let mut existing = tx.prepare(
            "SELECT id, size=?2 AND mtime=?3 AND mtime_ns=?4 AND hash IS ?5 AND ext=?6
                AND (text_status IN ('indexed','ocr','archive_names','empty')
                     OR text_status=?7 AND ?7 NOT IN ('pending','ocr_pending'))
                AND EXISTS (SELECT 1 FROM files_fts WHERE rowid=files.id),
                rel_path=?8 AND grove=?9
             FROM files WHERE path=?1",
        )?;
        let mut update_metadata = tx.prepare(
            "UPDATE files SET dup_group=?2,dup_count=?3,version_group=?4,version_count=?5,
                is_latest_version=?6,x=?7,z=?8,sx=?9,sz=?10,height=?11,freshness=?12,
                rel_path=?13,dir_rel=?14,grove=?15 WHERE id=?1",
        )?;
        let mut update_labels = tx.prepare("UPDATE files_fts SET rel_path=?2, grove=?3 WHERE rowid=?1")?;
        let mut delete_file = tx.prepare("DELETE FROM files WHERE id=?1")?;
        let mut delete_fts = tx.prepare("DELETE FROM files_fts WHERE rowid=?1")?;
        let mut seen = tx.prepare("INSERT INTO scan_seen(id) VALUES(?1)")?;

        for f in files {
            if let Some((id, reusable, same_labels)) = existing.query_row(params![
                f.path, f.size as i64, f.mtime, f.mtime_ns, f.hash, f.ext, f.text_status, f.rel_path, f.grove
            ], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?, row.get::<_, bool>(2)?))).optional()? {
                if reusable {
                    update_metadata.execute(params![
                        id, f.dup_group, f.dup_count as i64, f.version_group, f.version_count as i64,
                        i64::from(f.is_latest_version), f.x, f.z, f.sx, f.sz, f.height, f.freshness,
                        f.rel_path, f.dir_rel, f.grove
                    ])?;
                    if !same_labels { update_labels.execute(params![id, f.rel_path, f.grove])?; }
                    seen.execute([id])?;
                    ids.push((id, true));
                    continue;
                }
                delete_fts.execute([id])?;
                delete_file.execute([id])?;
            }
            stmt_file.execute(params![
                f.path,
                f.rel_path,
                f.name,
                f.dir_rel,
                f.grove,
                f.ext,
                f.species,
                f.size as i64,
                f.mtime,
                f.hash,
                f.dup_group,
                f.dup_count as i64,
                f.version_group,
                f.version_count as i64,
                if f.is_latest_version { 1i64 } else { 0i64 },
                f.x,
                f.z,
                f.sx,
                f.sz,
                f.height,
                f.freshness,
                f.text_status,
                f.text_len as i64,
                f.snippet_preview,
                f.mtime_ns,
            ])?;
            let rowid = tx.last_insert_rowid();
            ids.push((rowid, false));
            seen.execute([rowid])?;
            stmt_fts.execute(params![rowid, f.name, f.rel_path, f.grove])?;
        }
    }
    tx.execute("DELETE FROM files_fts WHERE rowid IN (SELECT id FROM files WHERE id NOT IN (SELECT id FROM scan_seen))", [])?;
    tx.execute("DELETE FROM files WHERE id NOT IN (SELECT id FROM scan_seen)", [])?;
    {
        let mut stmt_grove = tx.prepare(
            "INSERT INTO groves (id, label, count, total_size, x, z, radius)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        for g in groves {
            stmt_grove.execute(params![
                g.id,
                g.label,
                g.count as i64,
                g.total_size as i64,
                g.x,
                g.z,
                g.radius
            ])?;
        }
    }
    {
        let mut stmt_sg = tx.prepare(
            "INSERT INTO semantic_groves (id, label, count, total_size, x, z, radius)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        for g in sem_groves {
            stmt_sg.execute(params![
                g.id,
                g.label,
                g.count as i64,
                g.total_size as i64,
                g.x,
                g.z,
                g.radius
            ])?;
        }
    }
    tx.commit()?;
    Ok(ids)
}

#[derive(Clone)]
pub struct TextBatchItem {
    pub id: i64,
    pub status: &'static str,
    pub content: String,
    pub preview: String,
    pub pdf: Option<crate::PdfRead>,
    pub archive: Option<crate::ArchiveRead>,
    pub publication: Option<crate::PublicationRead>,
    pub engineering_coverage: Option<EngineeringCoverage>,
    pub engineering_excerpt: Option<crate::model::EngineeringExcerpt>,
    pub project_data: Option<serde_json::Value>,
}

pub fn update_text_batch<'a>(
    conn: &mut Connection,
    items: impl IntoIterator<Item = &'a TextBatchItem>,
) -> Result<()> {
    let tx = conn.transaction()?;
    {
        let mut stmt_file = tx.prepare(
            "UPDATE files SET text_status = ?1, text_len = ?2, snippet_preview = ?3,
                engineering_coverage = ?4, project_data = ?5, pdf_read = ?6, archive_read = ?7 WHERE id = ?8",
        )?;
        let mut stmt_fts_del = tx.prepare("DELETE FROM files_fts WHERE rowid = ?1")?;
        let mut stmt_fts_ins = tx.prepare(
            "INSERT INTO files_fts (rowid, name, rel_path, grove, content, registry)
             SELECT id, name, rel_path, grove, ?2, ?3 FROM files WHERE id = ?1",
        )?;

        for item in items {
            let coverage = item.engineering_coverage.as_ref().map(serde_json::to_string)
                .transpose().map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            let project_data = item.project_data.as_ref().map(serde_json::to_string)
                .transpose().map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            let pdf = item.pdf.as_ref().map(serde_json::to_string)
                .transpose().map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            let archive = item.archive.as_ref().map(serde_json::to_string)
                .transpose().map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            stmt_file.execute(params![
                item.status,
                item.content.len() as i64,
                item.preview,
                coverage,
                project_data,
                pdf,
                archive,
                item.id
            ])?;
            stmt_fts_del.execute(params![item.id])?;
            let projection = item.project_data.as_ref().map(crate::registry::search_projection).unwrap_or_default();
            stmt_fts_ins.execute(params![item.id, item.content, projection])?;
        }
    }
    tx.commit()
}

pub fn update_semantic_layout(
    conn: &mut Connection,
    coords: &HashMap<i64, (f64, f64)>,
    sem_groves: &[GroveInfo],
) -> Result<()> {
    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare("UPDATE files SET sx = ?1, sz = ?2 WHERE id = ?3")?;
        for (&id, &(sx, sz)) in coords {
            stmt.execute(params![sx, sz, id])?;
        }
    }
    tx.execute("DELETE FROM semantic_groves", [])?;
    {
        let mut stmt_sg = tx.prepare(
            "INSERT INTO semantic_groves (id, label, count, total_size, x, z, radius)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        for g in sem_groves {
            stmt_sg.execute(params![
                g.id,
                g.label,
                g.count as i64,
                g.total_size as i64,
                g.x,
                g.z,
                g.radius
            ])?;
        }
    }
    tx.commit()
}

pub struct PendingFile {
    pub id: i64,
    pub path: String,
    pub name: String,
    pub rel_path: String,
    pub grove: String,
    pub species: String,
    pub ext: String,
    pub dwg_duplicate_hash: Option<String>,
    pub stamp: (u64, i64, u32),
}

pub fn load_pending_by_status(conn: &Connection, status: &str) -> Result<Vec<PendingFile>> {
    let mut stmt = conn.prepare(
        "SELECT id, path, name, rel_path, grove, species, ext,
                CASE WHEN ext = 'dwg' AND dup_count > 1 THEN hash END AS dwg_duplicate_hash,
                size, mtime, mtime_ns
         FROM files WHERE text_status = ?1 ORDER BY size, dwg_duplicate_hash, id",
    )?;
    let rows = stmt.query_map(params![status], |r| {
        Ok(PendingFile {
            id: r.get(0)?,
            path: r.get(1)?,
            name: r.get(2)?,
            rel_path: r.get(3)?,
            grove: r.get(4)?,
            species: r.get(5)?,
            ext: r.get(6)?,
            dwg_duplicate_hash: r.get(7)?,
            stamp: (r.get::<_, i64>(8)? as u64, r.get(9)?, r.get(10)?),
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub fn save_neural_vec_batch(conn: &mut Connection, items: &[(i64, Vec<i8>)]) -> Result<()> {
    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare("UPDATE files SET vec = ?1 WHERE id = ?2")?;
        for (id, v) in items {
            let bytes: Vec<u8> = v.iter().map(|&b| b as u8).collect();
            if stmt.execute(params![bytes, id])? != 1 {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
        }
    }
    tx.commit()
}

pub fn load_all_for_semantic_topics(conn: &Connection) -> Result<Vec<(i64, String, u64)>> {
    let mut stmt = conn.prepare(
        "SELECT f.id,
                f.name || ' ' || f.grove || ' ' || f.snippet_preview || ' ' || COALESCE(substr(fts.content, 1, 700), ''),
                f.size
         FROM files f
         LEFT JOIN files_fts fts ON fts.rowid = f.id
         ORDER BY f.id ASC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as u64))
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub fn load_long_doc_chunks(conn: &Connection) -> Result<Vec<(i64, String, String)>> {
    // Load mid/tail text for documents longer than 1,100 chars so semantic
    // search can hit passages anywhere in a long document, not only its start.
    let mut stmt = conn.prepare(
        "SELECT f.id, f.name, fts.content
         FROM files f
         JOIN files_fts fts ON fts.rowid = f.id
         WHERE length(fts.content) > 1100
         ORDER BY f.id ASC",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub fn load_forest_trees(conn: &Connection) -> Result<Vec<ForestCompactTree>> {
    let mut stmt = conn.prepare(
        "SELECT id, name, grove, species, ext, size, mtime, dup_count, version_count, x, z, sx, sz, height, freshness, text_status, dir_rel
         FROM files ORDER BY id ASC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(ForestCompactTree {
            id: r.get(0)?,
            n: r.get(1)?,
            g: r.get(2)?,
            s: r.get(3)?,
            e: r.get(4)?,
            sz: r.get::<_, i64>(5)? as u64,
            mt: r.get(6)?,
            dc: r.get::<_, i64>(7)? as u32,
            vc: r.get::<_, i64>(8)? as u32,
            x: r.get::<_, f64>(9)? as f32,
            z: r.get::<_, f64>(10)? as f32,
            sx: r.get::<_, f64>(11)? as f32,
            scz: r.get::<_, f64>(12)? as f32,
            h: r.get::<_, f64>(13)? as f32,
            f: r.get::<_, f64>(14)? as f32,
            ts: r.get(15)?,
            dir: r.get(16)?,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub fn load_groves(conn: &Connection) -> Result<Vec<GroveInfo>> {
    let mut stmt = conn.prepare(
        "SELECT id, label, count, total_size, x, z, radius FROM groves ORDER BY count DESC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(GroveInfo {
            id: r.get(0)?,
            label: r.get(1)?,
            count: r.get::<_, i64>(2)? as usize,
            total_size: r.get::<_, i64>(3)? as u64,
            x: r.get(4)?,
            z: r.get(5)?,
            radius: r.get(6)?,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub fn load_semantic_groves(conn: &Connection) -> Result<Vec<GroveInfo>> {
    let mut stmt = conn.prepare(
        "SELECT id, label, count, total_size, x, z, radius FROM semantic_groves ORDER BY count DESC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(GroveInfo {
            id: r.get(0)?,
            label: r.get(1)?,
            count: r.get::<_, i64>(2)? as usize,
            total_size: r.get::<_, i64>(3)? as u64,
            x: r.get(4)?,
            z: r.get(5)?,
            radius: r.get(6)?,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub fn load_species_counts(conn: &Connection) -> Result<Vec<SpeciesCount>> {
    let mut stmt = conn.prepare(
        "SELECT species, COUNT(*), COALESCE(SUM(size), 0) FROM files GROUP BY species ORDER BY COUNT(*) DESC",
    )?;
    let rows = stmt.query_map([], |r| {
        let sp: String = r.get(0)?;
        let label = species_label(&sp).to_string();
        Ok(SpeciesCount {
            species: sp,
            label,
            count: r.get::<_, i64>(1)? as usize,
            total_size: r.get::<_, i64>(2)? as u64,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

type SearchStem = fn(&str) -> Option<String>;

pub(crate) fn search_terms(raw: &str) -> impl Iterator<Item = &str> {
    raw
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .map(|word| word.trim_matches(['-', '_']))
        .filter(|word| !word.is_empty())
        .take(32)
}

fn fts_queries(raw: &str, search_stem: Option<SearchStem>) -> (String, Option<String>) {
    let tokens: Vec<_> = search_terms(raw).collect();
    // Keep numeric designations literal. A prefix match on В1 also finds В10.
    let is_identifier = |word: &str| word.chars().any(|c| c.is_numeric());
    let strict = tokens.iter().map(|word| {
        if is_identifier(word) { format!("\"{word}\"") } else { format!("\"{word}\"*") }
    }).collect::<Vec<_>>().join(" AND ");

    let mut words = Vec::new();
    let mut identifiers = Vec::new();
    for word in &tokens {
        if is_identifier(word) {
            identifiers.push(format!("\"{word}\""));
        } else if word.chars().count() >= 3 {
            let Some(stem) = search_stem.map_or_else(|| Some(word.to_lowercase()), |stem| stem(word)) else { continue; };
            words.push(format!("\"{word}\""));
            if stem.chars().count() >= 4 && stem.chars().all(char::is_alphabetic) && stem != word.to_lowercase() {
                words.push(format!("\"{stem}\"*"));
            }
        }
    }
    let relaxed = if tokens.len() <= 1 || (words.is_empty() && identifiers.is_empty()) {
        None
    } else {
        // For prose, use content matches. For references, require every
        // designation in the content even when ordinary words differ.
        let content = if identifiers.is_empty() { words.join(" OR ") } else { identifiers.join(" AND ") };
        Some(format!("{{content registry}} : ({content})"))
    };
    (strict, relaxed)
}

fn load_hits_by_ids(conn: &Connection, ids: &[i64]) -> Result<HashMap<i64, SearchHit>> {
    let mut map = HashMap::new();
    if ids.is_empty() {
        return Ok(map);
    }
    let placeholders: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
    let sql = format!(
        "SELECT id, name, rel_path, grove, ext, species, size, mtime, dup_count, version_count, is_latest_version,
                x, z, sx, sz, height, snippet_preview, text_status
         FROM files WHERE id IN ({})",
        placeholders.join(",")
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r| {
        Ok(SearchHit {
            id: r.get(0)?,
            name: r.get(1)?,
            rel_path: r.get(2)?,
            grove: r.get(3)?,
            ext: r.get(4)?,
            species: r.get(5)?,
            size: r.get::<_, i64>(6)? as u64,
            mtime: r.get(7)?,
            dup_count: r.get::<_, i64>(8)? as u32,
            version_count: r.get::<_, i64>(9)? as u32,
            is_latest_version: r.get::<_, i64>(10)? != 0,
            x: r.get(11)?,
            z: r.get(12)?,
            sx: r.get(13)?,
            scz: r.get(14)?,
            height: r.get(15)?,
            score: 0.0,
            match_kind: "semantic".to_string(),
            snippet: r.get(16)?,
            text_status: r.get(17)?,
        })
    })?;
    for r in rows {
        let h = r?;
        map.insert(h.id, h);
    }
    Ok(map)
}

// Match directory boundaries and require a connected root, including for
// callers supplying an explicit selection.
#[cfg(windows)]
pub(crate) const FOLDER_ROOT_SCOPE: &str = "EXISTS (SELECT 1 FROM workspace_roots r
    JOIN json_each(json_extract(?1,'$.roots')) selected ON selected.value=r.path
    WHERE instr(replace(f.path,char(92),'/'),rtrim(replace(r.path,char(92),'/'),'/') || '/')=1)";

#[cfg(not(windows))]
pub(crate) const FOLDER_ROOT_SCOPE: &str = "EXISTS (SELECT 1 FROM workspace_roots r
    JOIN json_each(json_extract(?1,'$.roots')) selected ON selected.value=r.path
    WHERE instr(f.path,rtrim(r.path,'/') || '/')=1)";

pub fn search_files(
    conn: &Connection,
    vectors: &VectorIndex,
    neural: &NeuralIndex,
    embedder: &NeuralEmbedder,
    options: &crate::model::SearchQuery,
    search_stem: Option<SearchStem>,
) -> Result<SearchResponse> {
    let start = Instant::now();
    let query = &options.q;
    let trimmed = query.trim();
    let only_dups = matches!(options.dups.as_deref(), Some("1" | "true"));
    let collapse = options.dups.as_deref() == Some("collapse");
    let limit = if options.all == Some(true) {
        conn.query_row("SELECT COUNT(*) FROM files", [], |row| row.get::<_, i64>(0))? as usize
    } else { options.limit.unwrap_or(250).clamp(1, 500) };
    // Use the same parameterized scope for browsing, FTS and vector candidates.
    let filters = serde_json::to_string(options).expect("serializable search options");
    let mut clauses = vec!["?1 IS NOT NULL"];
    if options.species.is_some() { clauses.push("f.species=json_extract(?1,'$.species')"); }
    if options.grove.is_some() { clauses.push("f.grove=json_extract(?1,'$.grove')"); }
    if options.folder.is_some() {
        clauses.push("instr(replace(f.dir_rel,char(92),'/') || '/', json_extract(?1,'$.folder') || '/')=1");
    }
    if options.topic.is_some() {
        clauses.push("EXISTS (SELECT 1 FROM semantic_groves g WHERE g.label=json_extract(?1,'$.topic')
            AND NOT EXISTS (SELECT 1 FROM semantic_groves n WHERE
            ((f.sx-n.x)*(f.sx-n.x)+(f.sz-n.z)*(f.sz-n.z)) < ((f.sx-g.x)*(f.sx-g.x)+(f.sz-g.z)*(f.sz-g.z))))");
    }
    if options.manual_topic.is_some() {
        clauses.push("EXISTS (SELECT 1 FROM folder_file_topics t WHERE t.path=f.path
                      AND t.topic_key=json_extract(?1,'$.manual_topic'))");
    }
    if options.roots.is_some() {
        clauses.push(FOLDER_ROOT_SCOPE);
    }
    if options.min_size.is_some() { clauses.push("f.size>=json_extract(?1,'$.min_size')"); }
    if options.after.is_some() { clauses.push("f.mtime>=json_extract(?1,'$.after')"); }
    if options.before.is_some() { clauses.push("f.mtime<json_extract(?1,'$.before')"); }
    if options.versions == Some(true) { clauses.push("f.version_count>1"); }
    if only_dups { clauses.push("f.dup_count>1"); }
    let has_filters = clauses.len() > 1;
    let scope = clauses.join(" AND ");
    if trimmed.is_empty() {
        let mut where_sql = scope.clone();
        if collapse {
            where_sql = format!("id IN (SELECT MIN(f.id) FROM files f WHERE {where_sql} GROUP BY COALESCE(hash, id))");
        }
        let count_sql = format!("SELECT COUNT(*) FROM files f WHERE {}", where_sql);
        let total = conn.query_row(&count_sql, [&filters], |r| r.get::<_, i64>(0))? as usize;

        let order_sql = if only_dups {
            "dup_count DESC, size DESC"
        } else {
            "mtime DESC, size DESC"
        };
        let sql = format!(
            "SELECT id, name, rel_path, grove, ext, species, size, mtime, dup_count, version_count, is_latest_version,
                    x, z, sx, sz, height, snippet_preview, text_status
             FROM files f WHERE {} ORDER BY {}, id LIMIT {}",
            where_sql, order_sql, limit
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut hits = Vec::new();
        let rows = stmt.query_map([&filters], |r| {
            Ok(SearchHit {
                id: r.get(0)?,
                name: r.get(1)?,
                rel_path: r.get(2)?,
                grove: r.get(3)?,
                ext: r.get(4)?,
                species: r.get(5)?,
                size: r.get::<_, i64>(6)? as u64,
                mtime: r.get(7)?,
                dup_count: r.get::<_, i64>(8)? as u32,
                version_count: r.get::<_, i64>(9)? as u32,
                is_latest_version: r.get::<_, i64>(10)? != 0,
                x: r.get(11)?,
                z: r.get(12)?,
                sx: r.get(13)?,
                scz: r.get(14)?,
                height: r.get(15)?,
                score: 1.0,
                match_kind: "browse".to_string(),
                snippet: r.get(16)?,
                text_status: r.get(17)?,
            })
        })?;
        for r in rows {
            hits.push(r?);
        }
        return Ok(SearchResponse {
            query: query.to_string(),
            total,
            elapsed_ms: (start.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0,
            hits,
        });
    }

    // 1. Build optional filter set for vector search if filters are active
    let extra_where = format!(" AND {scope}");
    let allowed_set: Option<HashSet<i64>> = if has_filters {
        let sql = format!("SELECT f.id FROM files f WHERE 1=1{}", extra_where);
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([&filters], |r| r.get::<_, i64>(0))?;
        let mut set = HashSet::new();
        for r in rows {
            set.insert(r?);
        }
        Some(set)
    } else {
        None
    };

    // 2. BM25 Exact / Prefix FTS5 search
    let mut bm25_hits: HashMap<i64, (usize, SearchHit)> = HashMap::new();
    // Extra copies cannot consume a result slot before the best matching name is chosen.
    let mut groups = HashMap::<i64, String>::new();
    if collapse {
        let mut rows = conn.prepare("SELECT id, hash FROM files WHERE dup_count > 1 AND hash IS NOT NULL")?;
        for entry in rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))? {
            let (id, hash) = entry?;
            groups.insert(id, hash);
        }
    }
    let candidate_limit = limit + groups.len();
    let (strict_query, relaxed_query) = fts_queries(trimmed, search_stem);
    let mut fts_total = 0usize;
    if !strict_query.is_empty() {
        let count_sql = format!(
            "SELECT COUNT({}) FROM files_fts JOIN files f ON f.id = files_fts.rowid WHERE files_fts MATCH ?2{}",
            if collapse { "DISTINCT COALESCE(f.hash, f.id)" } else { "*" }, extra_where
        );
        let rank_sql = format!(
            "SELECT files_fts.rowid FROM files_fts JOIN files f ON f.id = files_fts.rowid
             WHERE files_fts MATCH ?2{}
             ORDER BY bm25(files_fts, 10.0, 4.0, 2.0, 1.0, 0.6), files_fts.rowid
             LIMIT ?3", extra_where
        );
        let mut rank = conn.prepare(&rank_sql)?;
        let mut details = conn.prepare(
            "SELECT f.id, f.name, f.rel_path, f.grove, f.ext, f.species, f.size, f.mtime, f.dup_count,
                    f.version_count, f.is_latest_version,
                    f.x, f.z, f.sx, f.sz, f.height,
                    COALESCE(NULLIF(snippet(files_fts,3,'<mark>','</mark>','…',20),''), f.snippet_preview) AS snip,
                    f.text_status
             FROM files_fts
             JOIN files f ON f.id = files_fts.rowid
             WHERE files_fts MATCH ?1 AND files_fts.rowid IN (SELECT value FROM json_each(?2))"
        )?;
        let mut count_query = strict_query.clone();
        for (query, match_kind) in std::iter::once((strict_query.as_str(), "exact"))
            .chain(relaxed_query.as_deref().map(|query| (query, "partial")))
        {
            let remaining = candidate_limit - bm25_hits.len();
            if remaining == 0 { break; }
            let rank_limit = if match_kind == "partial" {
                count_query = format!("({strict_query}) OR ({query})");
                candidate_limit
            } else {
                remaining
            };
            let ids = rank.query_map(params![filters, query, rank_limit as i64], |r| r.get::<_, i64>(0))?
                .collect::<Result<Vec<_>>>()?;
            let ids: Vec<_> = ids.into_iter().filter(|id| !bm25_hits.contains_key(id)).take(remaining).collect();
            let ids_json = serde_json::to_string(&ids).expect("serializable file ids");
            let ranks: HashMap<_, _> = ids.into_iter().zip(bm25_hits.len() + 1..).collect();
            let rows = details.query_map(params![query, ids_json], |r| {
                Ok(SearchHit {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    rel_path: r.get(2)?,
                    grove: r.get(3)?,
                    ext: r.get(4)?,
                    species: r.get(5)?,
                    size: r.get::<_, i64>(6)? as u64,
                    mtime: r.get(7)?,
                    dup_count: r.get::<_, i64>(8)? as u32,
                    version_count: r.get::<_, i64>(9)? as u32,
                    is_latest_version: r.get::<_, i64>(10)? != 0,
                    x: r.get(11)?,
                    z: r.get(12)?,
                    sx: r.get(13)?,
                    scz: r.get(14)?,
                    height: r.get(15)?,
                    score: 0.0,
                    match_kind: match_kind.to_string(),
                    snippet: r.get(16)?,
                    text_status: r.get(17)?,
                })
            })?;
            for row in rows {
                let row = row?;
                bm25_hits.insert(row.id, (ranks[&row.id], row));
            }
        }
        fts_total = conn.query_row(&count_sql, params![filters, count_query], |r| r.get::<_, i64>(0))? as usize;
    }

    // 3. Semantic Vector Search: prefer real int8 neural embeddings when ready, else 192-dim fallback.
    // Threshold is calibrated by vector dimension/family:
    // - 1024-dim (BGE-M3): cosine ~0.30 unrelated, ~0.55..0.75 related -> 0.46
    // - 768-dim (e5-base): cosine ~0.72..0.85 -> 0.72
    // - 384-dim (e5-small): anisotropic cosine -> 0.78
    let vec_results: Vec<(i64, f32, Option<String>)> = if neural.len() > 0 {
        if let Some(q_i8) = embedder.embed_query(trimmed) {
            let min_sim = match q_i8.len() {
                d if d >= 1024 => 0.46,
                d if d >= 768 => 0.72,
                _ => 0.78,
            };
            neural.search(&q_i8, allowed_set.as_ref(), candidate_limit, min_sim)
        } else {
            let q_vec = embed_query(trimmed);
            vectors
                .search(&q_vec, allowed_set.as_ref(), candidate_limit, 0.24)
                .into_iter()
                .map(|(id, sim)| (id, sim, None))
                .collect()
        }
    } else {
        let q_vec = embed_query(trimmed);
        vectors
            .search(&q_vec, allowed_set.as_ref(), candidate_limit, 0.24)
            .into_iter()
            .map(|(id, sim)| (id, sim, None))
            .collect()
    };
    let mut vec_ranks: HashMap<i64, (usize, f32, Option<String>)> = HashMap::new();
    let mut missing_ids: Vec<i64> = Vec::new();
    for (rank, (id, sim, excerpt)) in vec_results.into_iter().enumerate() {
        vec_ranks.insert(id, (rank + 1, sim, excerpt));
        if !bm25_hits.contains_key(&id) {
            missing_ids.push(id);
        }
    }

    let semantic_only_records = load_hits_by_ids(conn, &missing_ids)?;

    // 4. Reciprocal Rank Fusion (RRF)
    let mut fused: Vec<SearchHit> = Vec::with_capacity(bm25_hits.len() + semantic_only_records.len());
    for (id, (bm_rank, mut hit)) in bm25_hits {
        let mut rrf = 1.35 / (50.0 + bm_rank as f64);
        if let Some((v_rank, _sim, _ex)) = vec_ranks.get(&id) {
            rrf += 1.0 / (50.0 + *v_rank as f64);
            if hit.match_kind == "exact" { hit.match_kind = "hybrid".to_string(); }
        }
        hit.score = rrf;
        fused.push(hit);
    }

    for (id, mut hit) in semantic_only_records {
        if let Some((v_rank, sim, excerpt)) = vec_ranks.get(&id) {
            hit.score = (0.85 / (50.0 + *v_rank as f64)) * (*sim as f64 + 0.35);
            hit.match_kind = "semantic".to_string();
            if let Some(ex) = excerpt {
                if !ex.is_empty() {
                    hit.snippet = ex.clone();
                }
            }
            fused.push(hit);
        }
    }

    let tier = |hit: &SearchHit| match hit.match_kind.as_str() {
        "exact" | "hybrid" => 0,
        "partial" => 1,
        _ => 2,
    };
    fused.sort_by(|a, b| tier(a).cmp(&tier(b))
        .then_with(|| b.score.total_cmp(&a.score)).then_with(|| a.id.cmp(&b.id)));
    if collapse {
        let mut seen = HashSet::new();
        fused.retain(|hit| groups.get(&hit.id).is_none_or(|hash| seen.insert(hash)));
    }
    let total = fts_total.max(fused.len());
    fused.truncate(limit);

    Ok(SearchResponse {
        query: query.to_string(),
        total,
        elapsed_ms: (start.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0,
        hits: fused,
    })
}

pub fn load_file_detail(conn: &Connection, id: i64) -> Result<Option<FileDetail>> {
    let mut stmt = conn.prepare(
        "SELECT id, path, rel_path, name, dir_rel, grove, ext, species, size, mtime,
                hash, dup_group, dup_count, version_group, version_count, is_latest_version,
                x, z, sx, sz, height, freshness, text_status, text_len, snippet_preview, mtime_ns
         FROM files WHERE id = ?1",
    )?;
    let mut rows = stmt.query_map(params![id], |r| {
        Ok(FileRecord {
            id: r.get(0)?,
            path: r.get(1)?,
            rel_path: r.get(2)?,
            name: r.get(3)?,
            dir_rel: r.get(4)?,
            grove: r.get(5)?,
            ext: r.get(6)?,
            species: r.get(7)?,
            size: r.get::<_, i64>(8)? as u64,
            mtime: r.get(9)?,
            hash: r.get(10)?,
            dup_group: r.get(11)?,
            dup_count: r.get::<_, i64>(12)? as u32,
            version_group: r.get(13)?,
            version_count: r.get::<_, i64>(14)? as u32,
            is_latest_version: r.get::<_, i64>(15)? != 0,
            x: r.get(16)?,
            z: r.get(17)?,
            sx: r.get(18)?,
            sz: r.get(19)?,
            height: r.get(20)?,
            freshness: r.get(21)?,
            text_status: r.get(22)?,
            text_len: r.get::<_, i64>(23)? as usize,
            snippet_preview: r.get(24)?,
            mtime_ns: r.get(25)?,
        })
    })?;

    let Some(file) = rows.next().transpose()? else {
        return Ok(None);
    };

    let (text_preview, coverage, project_data, pdf, archive): (String, Option<String>, Option<String>, Option<String>, Option<String>) = conn.query_row(
        "SELECT coalesce(substr(t.content, 1, 6000), ''), f.engineering_coverage, f.project_data, f.pdf_read, f.archive_read
         FROM files f LEFT JOIN files_fts t ON t.rowid = f.id WHERE f.id = ?1",
        params![id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    let engineering_coverage = coverage.and_then(|value| serde_json::from_str(&value).ok());

    let mut versions = Vec::new();
    if let Some(ref vg) = file.version_group {
        let mut vstmt = conn.prepare(
            "SELECT id, name, rel_path, grove, species, size, mtime, x, z
             FROM files WHERE version_group = ?1 ORDER BY mtime DESC, size DESC LIMIT 30",
        )?;
        let vrows = vstmt.query_map(params![vg], |r| {
            Ok(FileSibling {
                id: r.get(0)?,
                name: r.get(1)?,
                rel_path: r.get(2)?,
                grove: r.get(3)?,
                species: r.get(4)?,
                size: r.get::<_, i64>(5)? as u64,
                mtime: r.get(6)?,
                x: r.get(7)?,
                z: r.get(8)?,
            })
        })?;
        for r in vrows {
            versions.push(r?);
        }
    }

    let mut duplicates = Vec::new();
    if let Some(ref dg) = file.dup_group {
        let mut dstmt = conn.prepare(
            "SELECT id, name, rel_path, grove, species, size, mtime, x, z
             FROM files WHERE dup_group = ?1 AND id != ?2 ORDER BY mtime DESC LIMIT 30",
        )?;
        let drows = dstmt.query_map(params![dg, id], |r| {
            Ok(FileSibling {
                id: r.get(0)?,
                name: r.get(1)?,
                rel_path: r.get(2)?,
                grove: r.get(3)?,
                species: r.get(4)?,
                size: r.get::<_, i64>(5)? as u64,
                mtime: r.get(6)?,
                x: r.get(7)?,
                z: r.get(8)?,
            })
        })?;
        for r in drows {
            duplicates.push(r?);
        }
    }

    let mut neighbors = Vec::new();
    let mut nstmt = conn.prepare(
        "SELECT id, name, rel_path, grove, species, size, mtime, x, z
         FROM files
         WHERE grove = ?1 AND id != ?2
         ORDER BY ((x - ?3)*(x - ?3) + (z - ?4)*(z - ?4)) ASC
         LIMIT 8",
    )?;
    let nrows = nstmt.query_map(params![file.grove, id, file.x, file.z], |r| {
        Ok(FileSibling {
            id: r.get(0)?,
            name: r.get(1)?,
            rel_path: r.get(2)?,
            grove: r.get(3)?,
            species: r.get(4)?,
            size: r.get::<_, i64>(5)? as u64,
            mtime: r.get(6)?,
            x: r.get(7)?,
            z: r.get(8)?,
        })
    })?;
    for r in nrows {
        neighbors.push(r?);
    }

    Ok(Some(FileDetail {
        annotations: file_annotations(conn, id)?,
        file,
        text_preview,
        pdf_read: pdf.and_then(|value| serde_json::from_str(&value).ok()),
        archive_read: archive.and_then(|value| serde_json::from_str(&value).ok()),
        engineering_coverage,
        project_data: project_data.and_then(|data| serde_json::from_str(&data).ok()),
        versions,
        duplicates,
        neighbors,
    }))
}

pub fn file_annotations(conn: &Connection, id: i64) -> Result<crate::model::FileAnnotations> {
    let (path, summary, x, z): (String, String, f64, f64) = conn.query_row(
        "SELECT path,snippet_preview,sx,sz FROM files WHERE id=?1", [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let mut statement = conn.prepare(
        "SELECT label FROM folder_file_topics WHERE path=?1 ORDER BY topic_key",
    )?;
    let topics = statement.query_map([path], |row| row.get::<_, String>(0))?.collect::<Result<Vec<_>>>()?;
    let suggested_topic = conn.query_row(
        "SELECT label FROM semantic_groves ORDER BY ((x-?1)*(x-?1)+(z-?2)*(z-?2)),id LIMIT 1",
        params![x,z], |r| r.get(0),
    ).optional()?;
    Ok(crate::model::FileAnnotations { summary, topics, suggested_topic })
}

pub fn set_topics(conn: &Connection, id: i64, topics: &[(String,String)]) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    let path: String = tx.query_row("SELECT path FROM files WHERE id=?1", [id], |r| r.get(0))?;
    tx.execute("DELETE FROM folder_file_topics WHERE path=?1", [&path])?;
    for (key, label) in topics {
        tx.execute("INSERT INTO folder_file_topics(path,topic_key,label) VALUES(?1,?2,?3)",
            params![path,key,label])?;
    }
    tx.commit()
}

pub fn manual_topics(conn: &Connection) -> Result<Vec<crate::model::TopicGroup>> {
    let mut rows = conn.prepare(
        "SELECT t.topic_key,min(t.label),count(*) FROM folder_file_topics t
         JOIN files f ON f.path=t.path GROUP BY t.topic_key ORDER BY 3 DESC,t.topic_key",
    )?;
    let groups = rows.query_map([], |r| Ok(crate::model::TopicGroup {
        key:r.get(0)?, label:r.get(1)?, count:r.get::<_, i64>(2)? as usize,
    }))?.collect();
    groups
}

pub fn load_file_path(conn: &Connection, id: i64) -> Result<Option<(String, String, (u64, i64, u32))>> {
    let mut stmt = conn.prepare("SELECT path, ext, size, mtime, mtime_ns FROM files WHERE id = ?1")?;
    let mut rows = stmt.query_map(params![id], |r| {
        Ok((r.get(0)?, r.get(1)?, (r.get::<_, i64>(2)? as u64, r.get(3)?, r.get(4)?)))
    })?;
    rows.next().transpose()
}

pub fn load_indexed_text(conn: &Connection, id: i64) -> Result<String> {
    conn.query_row("SELECT content FROM files_fts WHERE rowid = ?1", [id], |row| row.get(0))
}

pub fn load_file_for_summary(
    conn: &Connection,
    id: i64,
) -> Result<Option<(String, String, String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT f.name, f.rel_path, f.ext,
                COALESCE(NULLIF(substr(fts.content, 1, 3500), ''), f.snippet_preview)
         FROM files f
         LEFT JOIN files_fts fts ON fts.rowid = f.id
         WHERE f.id = ?1",
    )?;
    let mut rows = stmt.query_map(params![id], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    })?;
    rows.next().transpose()
}

pub fn update_file_summary(conn: &Connection, id: i64, summary: &str) -> Result<()> {
    conn.execute(
        "UPDATE files SET snippet_preview = ?1 WHERE id = ?2",
        params![summary, id],
    )?;
    Ok(())
}
