//! Additive FTS projection migration shared by bootstrap, publication and retained readers.
use rusqlite::{params, Connection, OpenFlags, TransactionBehavior};
use serde_json::{json, Value};
use std::path::Path;
const ERROR: &str = "LEXICAL_SCHEMA_UNAVAILABLE";
pub fn initialize(database: &Path) -> Result<(), &'static str> {
    if !database.is_absolute() {
        return Err("LEXICAL_SCHEMA_PATH_INVALID");
    }
    let mut conn = Connection::open(database).map_err(|_| ERROR)?;
    conn.busy_timeout(std::time::Duration::from_secs(10))
        .map_err(|_| ERROR)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| ERROR)?;
    let existed: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='lexical_chunks_fts')",
            [],
            |r| r.get(0),
        )
        .map_err(|_| ERROR)?;
    tx.execute_batch("CREATE TABLE IF NOT EXISTS lexical_chunks(
        id INTEGER PRIMARY KEY AUTOINCREMENT,collection TEXT NOT NULL,point_id TEXT NOT NULL,
        dataset_id TEXT DEFAULT '',doc_id TEXT DEFAULT '',doc_name TEXT DEFAULT '',text TEXT NOT NULL,
        content_hash TEXT NOT NULL,chunk_ord INTEGER,section_heading TEXT DEFAULT '',
        parent_id TEXT DEFAULT '',parent_ord INTEGER,child_ord INTEGER,parent_heading TEXT DEFAULT '',
        context_before TEXT DEFAULT '',context_after TEXT DEFAULT '',context_kind TEXT DEFAULT '',
        updated_at REAL NOT NULL,UNIQUE(collection,point_id));
        CREATE TABLE IF NOT EXISTS lexical_index_meta(collection TEXT PRIMARY KEY,point_count INTEGER DEFAULT 0,
            indexed_count INTEGER DEFAULT 0,cursor_json TEXT DEFAULT '',updated_at REAL NOT NULL);").map_err(|_|ERROR)?;
    let columns = tx
        .prepare("PRAGMA table_info(lexical_chunks)")
        .map_err(|_| ERROR)?
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(|_| ERROR)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| ERROR)?;
    for (name, ddl) in [
        ("parent_id", "parent_id TEXT DEFAULT ''"),
        ("parent_ord", "parent_ord INTEGER"),
        ("child_ord", "child_ord INTEGER"),
        ("parent_heading", "parent_heading TEXT DEFAULT ''"),
        ("context_before", "context_before TEXT DEFAULT ''"),
        ("context_after", "context_after TEXT DEFAULT ''"),
        ("context_kind", "context_kind TEXT DEFAULT ''"),
    ] {
        if !columns.iter().any(|v| v == name) {
            tx.execute_batch(&format!("ALTER TABLE lexical_chunks ADD COLUMN {ddl}"))
                .map_err(|_| ERROR)?;
        }
    }
    tx.execute_batch("CREATE VIRTUAL TABLE IF NOT EXISTS lexical_chunks_fts USING fts5(text,doc_name,content='lexical_chunks',content_rowid='id',tokenize='unicode61');
        CREATE TRIGGER IF NOT EXISTS lexical_chunks_ai AFTER INSERT ON lexical_chunks BEGIN INSERT INTO lexical_chunks_fts(rowid,text,doc_name) VALUES(new.id,new.text,new.doc_name); END;
        CREATE TRIGGER IF NOT EXISTS lexical_chunks_ad AFTER DELETE ON lexical_chunks BEGIN INSERT INTO lexical_chunks_fts(lexical_chunks_fts,rowid,text,doc_name) VALUES('delete',old.id,old.text,old.doc_name); END;
        CREATE TRIGGER IF NOT EXISTS lexical_chunks_au AFTER UPDATE ON lexical_chunks BEGIN
            INSERT INTO lexical_chunks_fts(lexical_chunks_fts,rowid,text,doc_name) VALUES('delete',old.id,old.text,old.doc_name);
            INSERT INTO lexical_chunks_fts(rowid,text,doc_name) VALUES(new.id,new.text,new.doc_name); END;
        CREATE INDEX IF NOT EXISTS idx_lexical_neighbors ON lexical_chunks(collection,dataset_id,doc_name,chunk_ord);
        CREATE INDEX IF NOT EXISTS idx_lexical_parent ON lexical_chunks(collection,parent_id);").map_err(|_|ERROR)?;
    if !existed {
        tx.execute_batch("INSERT INTO lexical_chunks_fts(lexical_chunks_fts) VALUES('rebuild')")
            .map_err(|_| ERROR)?;
    }
    tx.commit().map_err(|_| ERROR)
}

/// One indexed passage per document that contains the complete search phrase.
pub fn phrase_candidates(
    database: &Path,
    collection: &str,
    datasets: &Value,
    query: &str,
    limit: usize,
) -> Result<Vec<Value>, &'static str> {
    let words: Vec<_> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .take(13)
        .collect();
    if !(3..=12).contains(&words.len()) || query.len() > 256 {
        return Ok(Vec::new());
    }

    let conn = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|_| ERROR)?;
    let ready: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='lexical_chunks_fts')",
            [],
            |row| row.get(0),
        )
        .map_err(|_| ERROR)?;
    if !ready {
        return Ok(Vec::new());
    }

    let phrase = format!("text : \"{}\"", words.join(" "));
    let mut statement = conn
        .prepare(
            "SELECT point_id FROM lexical_chunks WHERE id IN (
               SELECT MIN(c.id) FROM lexical_chunks_fts
               JOIN lexical_chunks c ON c.id=lexical_chunks_fts.rowid
               WHERE lexical_chunks_fts MATCH ?1 AND c.collection=?2
                 AND c.dataset_id IN (SELECT value FROM json_each(?3))
               GROUP BY c.dataset_id,c.doc_name
             ) ORDER BY id LIMIT ?4",
        )
        .map_err(|_| ERROR)?;
    let ids = statement
        .query_map(
            params![
                phrase,
                collection,
                datasets.to_string(),
                limit.min(64) as i64
            ],
            |row| row.get::<_, String>(0),
        )
        .map_err(|_| ERROR)?;
    ids.map(|id| {
        let id = id.map_err(|_| ERROR)?;
        // Server publication can store a bare UUID. Older projections also use
        // JSON string IDs or decimal numbers representing integer point IDs.
        let point = serde_json::from_str::<Value>(&id)
            .ok()
            .filter(|value| value.is_string() || value.as_u64().is_some())
            .unwrap_or_else(|| json!(id));
        Ok(point)
    })
    .collect()
}

pub(crate) fn execute(request: &Value) -> Result<Value, &'static str> {
    initialize(Path::new(
        request["database"]
            .as_str()
            .ok_or("LEXICAL_SCHEMA_PATH_INVALID")?,
    ))?;
    Ok(json!({"status":"ready"}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_candidates_require_the_phrase_and_keep_one_passage_per_scoped_document() {
        let mut random = [0; 8];
        getrandom::fill(&mut random).unwrap();
        let file =
            std::env::temp_dir().join(format!("les-literal-{}.sqlite", u64::from_ne_bytes(random)));
        initialize(&file).unwrap();
        let conn = Connection::open(&file).unwrap();
        for (collection, dataset, name, id, text) in [
            (
                "index",
                "a",
                "split",
                "1",
                "pressure auxiliary control valve",
            ),
            ("index", "b", "foreign", "2", "pressure control valve"),
            ("other", "a", "foreign", "3", "pressure control valve"),
            ("index", "a", "main", "4", "Pressure control valve opened."),
            ("index", "a", "main", "5", "pressure control valve closed"),
            (
                "index",
                "a",
                "backup",
                "9fb2a0a9-42c8-4407-9c2c-c01d66eae8d1",
                "pressure control valve measured",
            ),
        ] {
            conn.execute(
                "INSERT INTO lexical_chunks(collection,dataset_id,doc_name,point_id,text,content_hash,updated_at)
                 VALUES(?1,?2,?3,?4,?5,'',0)",
                params![collection, dataset, name, id, text],
            ).unwrap();
        }
        drop(conn);
        let matches = phrase_candidates(&file, "index", &json!(["a"]), "pressure control valve", 8);
        std::fs::remove_file(file).unwrap();
        assert_eq!(
            matches.unwrap(),
            vec![json!(4), json!("9fb2a0a9-42c8-4407-9c2c-c01d66eae8d1")]
        );
    }
}
