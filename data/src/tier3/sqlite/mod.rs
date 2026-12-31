//! SQLite base tables, typed views, contentless FTS5 index, and read-only SQL access.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use indexmap::IndexMap;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};

use crate::error::{Error, Result};
use crate::tier1::schema::TypeFolder;
use crate::types::{
    Block, BlockId, DocPath, DocumentSnapshot, NodeHandle, PropertyType, PropertyValue, TypeName,
};
use crate::vector::EmbeddingSpec;

const META_EMBEDDING_MODEL: &str = "embedding_model";
const META_EMBEDDING_DIM: &str = "embedding_dim";

/// Shared handle to `<project>/.hirn/index.db` (base tables, FTS5, typed views, `sqlite-vec`).
#[derive(Clone)]
pub struct IndexDb {
    pub(crate) conn: Arc<Mutex<Connection>>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct FullTextHit {
    pub handle: NodeHandle,
    pub text: String,
    /// BM25 score; more negative is a better match in SQLite's `bm25()`.
    pub score: f64,
}

fn register_vec_extension() {
    static REGISTERED: OnceLock<()> = OnceLock::new();
    REGISTERED.get_or_init(|| unsafe {
        rusqlite::ffi::sqlite3_auto_extension(Some(std::mem::transmute::<
            *const (),
            unsafe extern "C" fn(
                *mut rusqlite::ffi::sqlite3,
                *mut *mut std::os::raw::c_char,
                *const rusqlite::ffi::sqlite3_api_routines,
            ) -> std::os::raw::c_int,
        >(
            sqlite_vec::sqlite3_vec_init as *const ()
        )));
    });
}

impl IndexDb {
    pub fn open(project_root: impl AsRef<Path>) -> Result<Self> {
        register_vec_extension();
        let hirn_dir = project_root.as_ref().join(".hirn");
        std::fs::create_dir_all(&hirn_dir).map_err(|e| Error::io(&hirn_dir, e))?;
        let conn = Connection::open_with_flags(
            hirn_dir.join("index.db"),
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        init(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    #[cfg(test)]
    pub(crate) fn open_in_memory() -> Result<Self> {
        register_vec_extension();
        let conn = Connection::open_in_memory()?;
        init(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub(crate) fn lock(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| Error::Sqlite("index connection lock poisoned".into()))
    }

    fn write_tx<T>(&self, f: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>) -> Result<T> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// Ensure typed views match `schema_hash`, regenerating them atomically when stale.
    pub fn ensure_views(&mut self, folders: &[TypeFolder], schema_hash: &str) -> Result<()> {
        if self.meta("views_schema_hash")?.as_deref() == Some(schema_hash) {
            return Ok(());
        }
        self.write_tx(|tx| regenerate_views_tx(tx, folders, Some(schema_hash)))
    }

    /// Recreate every `type_<name>` view and partial property index.
    pub fn regenerate_views(&mut self, folders: &[TypeFolder]) -> Result<()> {
        self.write_tx(|tx| regenerate_views_tx(tx, folders, None))
    }

    /// Upsert a document's `documents` and `properties` rows (leaving blocks/FTS untouched).
    pub fn upsert_document(
        &mut self,
        doc: &DocPath,
        type_name: Option<&TypeName>,
        frontmatter: &[(String, PropertyValue)],
        file: Option<&Path>,
    ) -> Result<()> {
        let fingerprint = file.map(FileFingerprint::of).transpose()?;
        self.write_tx(|tx| {
            write_frontmatter(tx, doc, type_name, frontmatter)?;
            if let Some(fp) = &fingerprint {
                write_fingerprint(tx, doc, fp)?;
            }
            Ok(())
        })
    }

    /// Write a document's frontmatter, blocks, FTS rows, and optional file fingerprint.
    pub fn derive_document(
        &mut self,
        doc: &DocPath,
        type_name: Option<&TypeName>,
        snapshot: &DocumentSnapshot,
        file: Option<&Path>,
    ) -> Result<()> {
        let fingerprint = file.map(FileFingerprint::of).transpose()?;
        self.derive_document_with_fingerprint(doc, type_name, snapshot, fingerprint.as_ref())
    }

    pub(crate) fn derive_document_with_fingerprint(
        &mut self,
        doc: &DocPath,
        type_name: Option<&TypeName>,
        snapshot: &DocumentSnapshot,
        fingerprint: Option<&FileFingerprint>,
    ) -> Result<()> {
        self.write_tx(|tx| {
            write_frontmatter(tx, doc, type_name, &snapshot.frontmatter)?;
            write_blocks(tx, doc, &snapshot.blocks)?;
            if let Some(fp) = fingerprint {
                write_fingerprint(tx, doc, fp)?;
            }
            Ok(())
        })
    }

    /// Batch-update `document_files` fingerprints in a single SQLite write transaction.
    pub fn update_file_fingerprints(&self, updates: &[(DocPath, FileFingerprint)]) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        self.write_tx(|tx| {
            for (doc, fp) in updates {
                write_fingerprint(tx, doc, fp)?;
            }
            Ok(())
        })
    }

    /// Return the active embedding spec when `vec_blocks` and its metadata exist.
    pub fn embedding_spec(&self) -> Result<Option<EmbeddingSpec>> {
        let conn = self.lock()?;
        embedding_spec_conn(&conn)
    }

    /// Ensure `vec_blocks` matches `spec`, recreating it and clearing hashes on mismatch.
    /// Returns `Ok(true)` if the table was created or rebuilt, `Ok(false)` if unchanged.
    pub fn configure_embeddings(&self, spec: &EmbeddingSpec) -> Result<bool> {
        self.write_tx(|tx| ensure_vector_table_tx(tx, spec))
    }

    /// Drop `vec_blocks`, clear `chunk_hashes`, and remove stored embedding metadata.
    pub fn clear_embeddings(&self) -> Result<()> {
        self.write_tx(|tx| {
            tx.execute_batch(
                "DROP TABLE IF EXISTS vec_blocks;
                 DELETE FROM chunk_hashes;
                 DELETE FROM index_meta WHERE key IN ('embedding_model', 'embedding_dim');",
            )?;
            Ok(())
        })
    }

    /// Move a document's embeddings and chunk hashes to a new path.
    pub fn move_vectors(&mut self, from: &DocPath, to: &DocPath) -> Result<()> {
        if from == to {
            return Ok(());
        }
        self.write_tx(|tx| {
            delete_doc_vectors(tx, to)?;
            if has_vec_blocks(tx)? {
                // `vec0` virtual tables do not support `UPDATE` or `INSERT ... SELECT` reliably.
                let vectors: Vec<(String, Vec<u8>)> = {
                    let mut stmt = tx.prepare(
                        "SELECT block_id, embedding FROM vec_blocks WHERE doc_path = ?1",
                    )?;
                    let rows = stmt.query_map(params![from.as_str()], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
                    })?;
                    rows.collect::<std::result::Result<Vec<_>, _>>()?
                };
                for (block_id, embedding) in vectors {
                    tx.execute(
                        "INSERT INTO vec_blocks (doc_path, block_id, embedding) VALUES (?1, ?2, ?3)",
                        params![to.as_str(), block_id, embedding],
                    )?;
                }
            }
            tx.execute(
                "INSERT INTO chunk_hashes (doc_path, block_id, hash)
                 SELECT ?2, block_id, hash FROM chunk_hashes WHERE doc_path = ?1
                 ON CONFLICT (doc_path, block_id) DO UPDATE SET hash = excluded.hash",
                params![from.as_str(), to.as_str()],
            )?;
            delete_doc_vectors(tx, from)
        })
    }

    pub fn delete_document(&mut self, doc: &DocPath) -> Result<()> {
        self.write_tx(|tx| {
            let has_vec = has_vec_blocks(tx)?;
            tx.execute(
                "DELETE FROM blocks_fts
                 WHERE rowid IN (SELECT id FROM blocks WHERE doc_path = ?1)",
                params![doc.as_str()],
            )?;
            for table in [
                "documents",
                "properties",
                "blocks",
                "vec_blocks",
                "chunk_hashes",
                "document_files",
            ] {
                if table == "vec_blocks" && !has_vec {
                    continue;
                }
                tx.execute(
                    &format!("DELETE FROM {table} WHERE doc_path = ?1"),
                    params![doc.as_str()],
                )?;
            }
            Ok(())
        })
    }

    /// Remove text-derived rows while preserving vector rows and hashes.
    pub fn clear_derived(&mut self) -> Result<()> {
        self.write_tx(|tx| {
            tx.execute_batch(
                "DELETE FROM blocks_fts;
                 DELETE FROM blocks;
                 DELETE FROM properties;
                 DELETE FROM documents;
                 DELETE FROM document_files;",
            )?;
            Ok(())
        })
    }

    pub fn vector_count(&self) -> Result<usize> {
        let conn = self.lock()?;
        if !has_vec_blocks(&conn)? {
            return Ok(0);
        }
        let count: i64 = conn.query_row("SELECT count(*) FROM vec_blocks", [], |row| row.get(0))?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    pub fn embeddable_block_count(&self) -> Result<usize> {
        let conn = self.lock()?;
        let count: i64 = conn.query_row(
            "SELECT count(*) FROM blocks WHERE trim(text) <> ''",
            [],
            |row| row.get(0),
        )?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    pub fn checkpoint(&self) -> Result<()> {
        let conn = self.lock()?;
        conn.pragma_update(None, "wal_checkpoint", "PASSIVE")?;
        Ok(())
    }

    pub fn vector_doc_paths(&self) -> Result<Vec<String>> {
        let conn = self.lock()?;
        if !has_vec_blocks(&conn)? {
            return Ok(Vec::new());
        }
        let mut stmt = conn.prepare("SELECT DISTINCT doc_path FROM vec_blocks ORDER BY doc_path")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn document_blocks(&self, doc: &DocPath) -> Result<Vec<(String, String)>> {
        let conn = self.lock()?;
        let mut stmt =
            conn.prepare("SELECT block_id, text FROM blocks WHERE doc_path = ?1 ORDER BY position")?;
        let rows = stmt.query_map(params![doc.as_str()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn block_text(&self, doc: &DocPath, block_id: &str) -> Result<Option<String>> {
        let conn = self.lock()?;
        Ok(conn
            .query_row(
                "SELECT text FROM blocks WHERE doc_path = ?1 AND block_id = ?2",
                params![doc.as_str(), block_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn block_context(
        &self,
        doc: &DocPath,
        block_id: &str,
        window: usize,
    ) -> Result<Option<String>> {
        let conn = self.lock()?;
        let Some(pos) = conn
            .query_row(
                "SELECT position FROM blocks WHERE doc_path = ?1 AND block_id = ?2",
                params![doc.as_str(), block_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let span = i64::try_from(window).unwrap_or(i64::MAX);
        let lo = pos.saturating_sub(span);
        let hi = pos.saturating_add(span);
        let mut stmt = conn.prepare(
            "SELECT text FROM blocks
             WHERE doc_path = ?1 AND position BETWEEN ?2 AND ?3
             ORDER BY position",
        )?;
        let rows = stmt.query_map(params![doc.as_str(), lo, hi], |row| {
            row.get::<_, String>(0)
        })?;
        let parts: Vec<String> = rows.collect::<std::result::Result<_, _>>()?;
        Ok(Some(parts.join("\n\n")))
    }

    pub fn file_fingerprints(&self) -> Result<HashMap<String, FileFingerprint>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare("SELECT doc_path, mtime_ns, size, hash FROM document_files")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                FileFingerprint {
                    mtime_ns: row.get(1)?,
                    size: row.get(2)?,
                    hash: row.get(3)?,
                },
            ))
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        let conn = self.lock()?;
        Ok(conn
            .query_row(
                "SELECT value FROM index_meta WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn set_meta(&mut self, key: &str, value: &str) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO index_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Run a read-only `SELECT` with optional positional JSON bind parameters.
    pub fn query_sql(
        &self,
        sql: &str,
        values: &[serde_json::Value],
    ) -> Result<Vec<serde_json::Value>> {
        let conn = self.lock()?;
        let _guard = QueryOnlyGuard::enter(&conn)?;
        let stmt = prepare_readonly(&conn, sql)?;
        let bound: Vec<rusqlite::types::Value> = values.iter().map(json_to_sql_value).collect();
        collect_rows(stmt, rusqlite::params_from_iter(bound))
    }

    /// Run a read-only `SELECT` with named (`name`, `:name`, `@name`, `$name`) or positional (`N`) parameters.
    pub fn query_sql_named(
        &self,
        sql: &str,
        params: &[(String, serde_json::Value)],
    ) -> Result<Vec<serde_json::Value>> {
        let conn = self.lock()?;
        let _guard = QueryOnlyGuard::enter(&conn)?;
        let stmt = prepare_readonly(&conn, sql)?;
        let count = stmt.parameter_count();
        let mut bound = vec![rusqlite::types::Value::Null; count];
        for (name, value) in params {
            let index = parameter_index(&stmt, name)?
                .ok_or_else(|| Error::Invalid(format!("unknown SQL parameter `{name}`")))?;
            if index == 0 || index > count {
                return Err(Error::Invalid(format!(
                    "SQL parameter `{name}` is out of range"
                )));
            }
            bound[index - 1] = json_to_sql_value(value);
        }
        collect_rows(stmt, rusqlite::params_from_iter(bound))
    }

    pub fn search_full_text(&self, query: &str, limit: usize) -> Result<Vec<FullTextHit>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT b.doc_path, b.block_id, b.text, bm25(blocks_fts) AS score
             FROM blocks_fts
             JOIN blocks b ON b.id = blocks_fts.rowid
             WHERE blocks_fts MATCH ?1
             ORDER BY score
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![query, limit as i64], |row| {
            Ok(FullTextHit {
                handle: NodeHandle::block(
                    DocPath::from(row.get::<_, String>(0)?),
                    BlockId::from(row.get::<_, String>(1)?),
                ),
                text: row.get(2)?,
                score: row.get(3)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub(crate) fn has_document(&self, doc: &DocPath) -> Result<bool> {
        let conn = self.lock()?;
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM documents WHERE doc_path = ?1)",
            params![doc.as_str()],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn document_paths(&self) -> Result<Vec<String>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare("SELECT doc_path FROM documents")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub(crate) fn list_documents(&self) -> Result<Vec<DocumentRow>> {
        let conn = self.lock()?;
        let mut stmt =
            conn.prepare("SELECT doc_path, title, type_name FROM documents ORDER BY doc_path")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub(crate) fn all_document_properties(
        &self,
    ) -> Result<HashMap<String, IndexMap<String, serde_json::Value>>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare("SELECT doc_path, key, value, type FROM properties")?;
        let mut rows = stmt.query([])?;
        let mut out: HashMap<String, IndexMap<String, serde_json::Value>> = HashMap::new();
        while let Some(row) = rows.next()? {
            let doc_path: String = row.get(0)?;
            let key: String = row.get(1)?;
            let raw: Option<String> = row.get(2)?;
            let kind_str: String = row.get(3)?;
            let kind = PropertyType::from_schema_kind(&kind_str);
            out.entry(doc_path)
                .or_default()
                .insert(key, decode_property_value(kind, raw));
        }
        Ok(out)
    }

    /// `(new_files, changed_files, missing_files, orphaned_documents)`.
    pub(crate) fn file_drift(&self, root: &Path, live_docs: &[DocPath]) -> Result<FileDrift> {
        let marked = self.file_fingerprints()?;
        let mut new_files = Vec::new();
        let mut changed_files = Vec::new();
        let mut live = HashSet::new();
        for doc in live_docs {
            live.insert(doc.as_str().to_string());
            match marked.get(doc.as_str()) {
                None => new_files.push(doc.to_string()),
                Some(expected) => {
                    let path = doc.to_fs_path(root);
                    if FileFingerprint::of(&path)? != *expected {
                        changed_files.push(doc.to_string());
                    }
                }
            }
        }
        let mut missing_files: Vec<String> = marked
            .keys()
            .filter(|tracked| !live.contains(*tracked))
            .cloned()
            .collect();
        let mut orphaned_documents: Vec<String> = self
            .document_paths()?
            .into_iter()
            .filter(|doc| !live.contains(doc))
            .collect();
        new_files.sort();
        changed_files.sort();
        missing_files.sort();
        orphaned_documents.sort();
        Ok((new_files, changed_files, missing_files, orphaned_documents))
    }
}

pub(crate) type DocumentRow = (String, Option<String>, Option<String>);
pub(crate) type FileDrift = (Vec<String>, Vec<String>, Vec<String>, Vec<String>);

fn decode_property_value(kind: Option<PropertyType>, raw: Option<String>) -> serde_json::Value {
    let Some(raw_str) = raw else {
        return serde_json::Value::Null;
    };
    match kind {
        Some(PropertyType::List | PropertyType::Map) => {
            serde_json::from_str(&raw_str).unwrap_or(serde_json::Value::String(raw_str))
        }
        Some(PropertyType::Boolean) => match raw_str.as_str() {
            "1" | "true" => serde_json::Value::Bool(true),
            "0" | "false" => serde_json::Value::Bool(false),
            _ => serde_json::Value::String(raw_str),
        },
        Some(PropertyType::Number) => raw_str
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::String(raw_str)),
        _ => serde_json::Value::String(raw_str),
    }
}

fn init(conn: &Connection) -> Result<()> {
    let _ = conn.pragma_update(None, "journal_mode", "WAL");
    let _ = conn.pragma_update(None, "synchronous", "NORMAL");
    conn.execute_batch(
        r"
        CREATE TABLE IF NOT EXISTS documents (
            doc_path   TEXT PRIMARY KEY,
            type_name  TEXT,
            title      TEXT,
            updated_at INTEGER NOT NULL DEFAULT (unixepoch())
        );

        CREATE TABLE IF NOT EXISTS properties (
            doc_path TEXT NOT NULL,
            key      TEXT NOT NULL,
            value    TEXT,
            type     TEXT NOT NULL,
            PRIMARY KEY (doc_path, key)
        ) WITHOUT ROWID;

        CREATE INDEX IF NOT EXISTS properties_key_value ON properties (key, value);

        CREATE TABLE IF NOT EXISTS blocks (
            id       INTEGER PRIMARY KEY,
            doc_path TEXT NOT NULL,
            block_id TEXT NOT NULL,
            kind     TEXT NOT NULL,
            position INTEGER NOT NULL,
            text     TEXT NOT NULL,
            UNIQUE (doc_path, block_id)
        );

        CREATE VIRTUAL TABLE IF NOT EXISTS blocks_fts USING fts5(
            text,
            content = '',
            contentless_delete = 1,
            tokenize = 'unicode61'
        );

        CREATE TABLE IF NOT EXISTS chunk_hashes (
            doc_path TEXT NOT NULL,
            block_id TEXT NOT NULL,
            hash     TEXT NOT NULL,
            PRIMARY KEY (doc_path, block_id)
        ) WITHOUT ROWID;

        CREATE TABLE IF NOT EXISTS document_files (
            doc_path TEXT PRIMARY KEY,
            mtime_ns INTEGER NOT NULL,
            size     INTEGER NOT NULL,
            hash     TEXT NOT NULL
        ) WITHOUT ROWID;

        CREATE TABLE IF NOT EXISTS index_meta (
            key   TEXT PRIMARY KEY,
            value TEXT NOT NULL
        ) WITHOUT ROWID;
        ",
    )?;
    Ok(())
}

fn esc(value: &str) -> String {
    value.replace('\'', "''")
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn regenerate_views_tx(
    tx: &rusqlite::Transaction<'_>,
    folders: &[TypeFolder],
    schema_hash: Option<&str>,
) -> Result<()> {
    for (kind, pattern, keyword) in [
        ("index", "idx\\_type\\_%", "INDEX"),
        ("view", "type\\_%", "VIEW"),
    ] {
        let existing: Vec<String> = {
            let mut stmt = tx.prepare(&format!(
                "SELECT name FROM sqlite_master WHERE type = '{kind}' AND name LIKE '{pattern}' ESCAPE '\\'"
            ))?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        for name in existing {
            tx.execute_batch(&format!("DROP {keyword} IF EXISTS {}", quote_ident(&name)))?;
        }
    }

    let mut used_indexes = HashSet::new();
    for folder in folders {
        let props = folder.property_names();
        let view = folder.name.view_name();
        let quoted_view = quote_ident(&view);

        let selected: Vec<String> = std::iter::once("d.doc_path AS doc_path".to_string())
            .chain(props.iter().enumerate().map(|(idx, prop)| {
                let column = format!("p{idx}.value");
                let alias = quote_ident(prop);
                match folder.property_sql_type(prop) {
                    "REAL" => format!("CAST({column} AS REAL) AS {alias}"),
                    "INTEGER" => format!("CAST({column} AS INTEGER) AS {alias}"),
                    _ => format!("{column} AS {alias}"),
                }
            }))
            .collect();
        let mut sql = format!("SELECT {}\nFROM documents d", selected.join(",\n       "));
        for (idx, prop) in props.iter().enumerate() {
            sql.push_str(&format!(
                "\n  LEFT JOIN properties p{idx} ON p{idx}.doc_path = d.doc_path AND p{idx}.key = '{}'",
                esc(prop)
            ));
        }
        sql.push_str(&format!(
            "\nWHERE d.type_name = '{}'",
            esc(folder.name.as_str())
        ));

        tx.execute_batch(&format!("DROP VIEW IF EXISTS {quoted_view}"))?;
        tx.execute_batch(&format!("CREATE VIEW {quoted_view} AS {sql}"))?;

        for prop in &props {
            let base = format!("idx_{}_{}", view, column_suffix(prop));
            let idx_name = if used_indexes.insert(base.clone()) {
                base
            } else {
                let disambiguated =
                    format!("{base}_{}", &blake3::hash(prop.as_bytes()).to_hex()[..6]);
                used_indexes.insert(disambiguated.clone());
                disambiguated
            };
            tx.execute_batch(&format!(
                "CREATE INDEX IF NOT EXISTS {} ON properties (key, value) WHERE key = '{}'",
                quote_ident(&idx_name),
                esc(prop)
            ))?;
        }
    }

    if let Some(hash) = schema_hash {
        tx.execute(
            "INSERT INTO index_meta (key, value) VALUES ('views_schema_hash', ?1)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![hash],
        )?;
    }

    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFingerprint {
    pub mtime_ns: i64,
    pub size: i64,
    pub hash: String,
}

pub(crate) fn metadata_mtime_size(metadata: &std::fs::Metadata) -> (i64, i64) {
    let mtime_ns = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX))
        .unwrap_or(0);
    let size = i64::try_from(metadata.len()).unwrap_or(i64::MAX);
    (mtime_ns, size)
}

impl FileFingerprint {
    pub fn of(path: &Path) -> Result<Self> {
        let metadata = std::fs::metadata(path).map_err(|e| Error::io(path, e))?;
        let (mtime_ns, size) = metadata_mtime_size(&metadata);
        let bytes = std::fs::read(path).map_err(|e| Error::io(path, e))?;
        let hash = blake3::hash(&bytes).to_hex().to_string();
        Ok(Self {
            mtime_ns,
            size,
            hash,
        })
    }
}

fn write_fingerprint(
    conn: &Connection,
    doc: &DocPath,
    fingerprint: &FileFingerprint,
) -> Result<()> {
    conn.execute(
        "INSERT INTO document_files (doc_path, mtime_ns, size, hash)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (doc_path) DO UPDATE SET
             mtime_ns = excluded.mtime_ns,
             size = excluded.size,
             hash = excluded.hash",
        params![
            doc.as_str(),
            fingerprint.mtime_ns,
            fingerprint.size,
            fingerprint.hash
        ],
    )?;
    Ok(())
}

fn column_suffix(prop: &str) -> String {
    prop.chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect()
}

fn encode_vector(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn has_vec_blocks(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'vec_blocks')",
        [],
        |row| row.get(0),
    )?)
}

fn read_meta_conn(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT value FROM index_meta WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()?)
}

fn write_meta_conn(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO index_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

fn validate_embedding_spec(spec: &EmbeddingSpec) -> Result<String> {
    let model = spec.model.trim();
    if model.is_empty() {
        return Err(Error::Invalid(
            "embedding model name must not be empty".into(),
        ));
    }
    if spec.dim == 0 {
        return Err(Error::Invalid("embedding dimension must be > 0".into()));
    }
    Ok(model.to_string())
}

fn embedding_spec_conn(conn: &Connection) -> Result<Option<EmbeddingSpec>> {
    if !has_vec_blocks(conn)? {
        return Ok(None);
    }
    let Some(model) = read_meta_conn(conn, META_EMBEDDING_MODEL)? else {
        return Ok(None);
    };
    let Some(dim_raw) = read_meta_conn(conn, META_EMBEDDING_DIM)? else {
        return Ok(None);
    };
    let dim = dim_raw
        .parse::<usize>()
        .map_err(|e| Error::Embedding(format!("invalid stored embedding_dim `{dim_raw}`: {e}")))?;
    Ok(Some(EmbeddingSpec::new(model, dim)?))
}

fn ensure_vector_table_tx(tx: &rusqlite::Transaction<'_>, spec: &EmbeddingSpec) -> Result<bool> {
    let model = validate_embedding_spec(spec)?;
    if let Some(current) = embedding_spec_conn(tx)?
        && current.model == model
        && current.dim == spec.dim
    {
        return Ok(false);
    }
    tx.execute_batch(
        "DROP TABLE IF EXISTS vec_blocks;
         DELETE FROM chunk_hashes;",
    )?;
    tx.execute_batch(&format!(
        "CREATE VIRTUAL TABLE vec_blocks USING vec0(
             doc_path TEXT partition key,
             block_id TEXT,
             embedding float[{}] distance_metric=cosine
         );",
        spec.dim
    ))?;
    write_meta_conn(tx, META_EMBEDDING_MODEL, &model)?;
    write_meta_conn(tx, META_EMBEDDING_DIM, &spec.dim.to_string())?;
    Ok(true)
}

fn delete_doc_vectors(tx: &rusqlite::Transaction<'_>, doc: &DocPath) -> Result<()> {
    if has_vec_blocks(tx)? {
        tx.execute(
            "DELETE FROM vec_blocks WHERE doc_path = ?1",
            params![doc.as_str()],
        )?;
    }
    tx.execute(
        "DELETE FROM chunk_hashes WHERE doc_path = ?1",
        params![doc.as_str()],
    )?;
    Ok(())
}

fn delete_chunk_rows(tx: &rusqlite::Transaction<'_>, doc: &DocPath, block_id: &str) -> Result<()> {
    if has_vec_blocks(tx)? {
        tx.execute(
            "DELETE FROM vec_blocks WHERE doc_path = ?1 AND block_id = ?2",
            params![doc.as_str(), block_id],
        )?;
    }
    tx.execute(
        "DELETE FROM chunk_hashes WHERE doc_path = ?1 AND block_id = ?2",
        params![doc.as_str(), block_id],
    )?;
    Ok(())
}

/// Atomically ensure `vec_blocks` matches `spec`, upsert changed embeddings/hashes,
/// and remove stale chunks for a document.
pub fn replace_document_vectors(
    db: &IndexDb,
    spec: &EmbeddingSpec,
    doc: &DocPath,
    upserts: &[(&str, &[f32], &str)],
    deletes: &[&str],
) -> Result<()> {
    validate_embedding_spec(spec)?;
    for (block_id, embedding, _) in upserts {
        if embedding.len() != spec.dim {
            return Err(Error::Embedding(format!(
                "embedding for block `{block_id}` has {} dimensions, expected {}",
                embedding.len(),
                spec.dim
            )));
        }
    }
    if upserts.is_empty() && deletes.is_empty() {
        return Ok(());
    }
    db.write_tx(|tx| {
        ensure_vector_table_tx(tx, spec)?;
        for (block_id, embedding, hash) in upserts {
            tx.execute(
                "DELETE FROM vec_blocks WHERE doc_path = ?1 AND block_id = ?2",
                params![doc.as_str(), block_id],
            )?;
            tx.execute(
                "INSERT INTO vec_blocks (doc_path, block_id, embedding) VALUES (?1, ?2, ?3)",
                params![doc.as_str(), block_id, encode_vector(embedding)],
            )?;
            tx.execute(
                "INSERT INTO chunk_hashes (doc_path, block_id, hash) VALUES (?1, ?2, ?3)
                 ON CONFLICT (doc_path, block_id) DO UPDATE SET hash = excluded.hash",
                params![doc.as_str(), block_id, hash],
            )?;
        }
        for block_id in deletes {
            delete_chunk_rows(tx, doc, block_id)?;
        }
        Ok(())
    })
}

pub fn search_vectors(
    db: &IndexDb,
    query: &[f32],
    k: usize,
    allowed_docs: Option<&HashSet<String>>,
) -> Result<Vec<(String, String, f32)>> {
    if k == 0 {
        return Ok(Vec::new());
    }
    if let Some(set) = allowed_docs
        && set.is_empty()
    {
        return Ok(Vec::new());
    }
    let conn = db.lock()?;
    let Some(spec) = embedding_spec_conn(&conn)? else {
        return Ok(Vec::new());
    };
    if query.len() != spec.dim {
        return Err(Error::Embedding(format!(
            "query embedding has {} dimensions, expected {}",
            query.len(),
            spec.dim
        )));
    }
    let total: i64 = conn.query_row("SELECT count(*) FROM vec_blocks", [], |row| row.get(0))?;
    if total == 0 {
        return Ok(Vec::new());
    }
    let total_usize = usize::try_from(total).unwrap_or(0);
    let fetch_k = match allowed_docs {
        Some(_) => k.saturating_mul(5).max(k).min(total_usize),
        None => k.min(total_usize),
    };
    let mut stmt = conn.prepare(
        "SELECT doc_path, block_id, distance
         FROM vec_blocks
         WHERE embedding MATCH ?1 AND k = ?2
         ORDER BY distance",
    )?;
    let rows = stmt.query_map(params![encode_vector(query), fetch_k as i64], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, f32>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let hit = row?;
        if let Some(set) = allowed_docs
            && !set.contains(&hit.0)
        {
            continue;
        }
        out.push(hit);
        if out.len() >= k {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
pub fn delete_vectors(db: &IndexDb, doc: &DocPath) -> Result<()> {
    db.write_tx(|tx| delete_doc_vectors(tx, doc))
}

pub fn read_chunk_hashes(db: &IndexDb, doc: &DocPath) -> Result<HashMap<String, String>> {
    let conn = db.lock()?;
    let mut stmt = conn.prepare("SELECT block_id, hash FROM chunk_hashes WHERE doc_path = ?1")?;
    let rows = stmt.query_map(params![doc.as_str()], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

fn write_frontmatter(
    tx: &rusqlite::Transaction<'_>,
    doc: &DocPath,
    type_name: Option<&TypeName>,
    frontmatter: &[(String, PropertyValue)],
) -> Result<()> {
    let title = frontmatter
        .iter()
        .find(|(k, _)| k == "title")
        .and_then(|(_, v)| match v {
            PropertyValue::String(s) => Some(s.clone()),
            _ => None,
        });
    tx.execute(
        "INSERT INTO documents (doc_path, type_name, title, updated_at)
         VALUES (?1, ?2, ?3, unixepoch())
         ON CONFLICT (doc_path) DO UPDATE SET
             type_name = excluded.type_name,
             title = excluded.title,
             updated_at = excluded.updated_at",
        params![doc.as_str(), type_name.map(TypeName::as_str), title],
    )?;
    tx.execute(
        "DELETE FROM properties WHERE doc_path = ?1",
        params![doc.as_str()],
    )?;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO properties (doc_path, key, value, type) VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (key, value) in frontmatter {
            let kind = value.type_name().as_str();
            let stored = match value {
                PropertyValue::Null => None,
                PropertyValue::Bool(v) => Some(i64::from(*v).to_string()),
                PropertyValue::Number(v) => Some(v.to_string()),
                PropertyValue::String(v) => Some(v.clone()),
                other => Some(serde_json::to_string(&other.to_sql()).unwrap_or_default()),
            };
            stmt.execute(params![doc.as_str(), key, stored, kind])?;
        }
    }
    Ok(())
}

fn write_blocks(tx: &rusqlite::Transaction<'_>, doc: &DocPath, blocks: &[Block]) -> Result<()> {
    let mut seen = HashSet::new();
    for block in blocks {
        if !seen.insert(block.id.as_str()) {
            return Err(Error::Invalid(format!(
                "duplicate block id `{}` in `{doc}`",
                block.id
            )));
        }
    }
    tx.execute(
        "DELETE FROM blocks_fts
         WHERE rowid IN (SELECT id FROM blocks WHERE doc_path = ?1)",
        params![doc.as_str()],
    )?;
    tx.execute(
        "DELETE FROM blocks WHERE doc_path = ?1",
        params![doc.as_str()],
    )?;
    {
        let mut block_stmt = tx.prepare(
            "INSERT INTO blocks (doc_path, block_id, kind, position, text)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        let mut fts_stmt = tx.prepare("INSERT INTO blocks_fts (rowid, text) VALUES (?1, ?2)")?;
        for (position, block) in blocks.iter().enumerate() {
            block_stmt.execute(params![
                doc.as_str(),
                block.id.as_str(),
                block.kind.as_str(),
                position as i64,
                block.text
            ])?;
            if !block.text.trim().is_empty() {
                fts_stmt.execute(params![tx.last_insert_rowid(), block.text])?;
            }
        }
    }
    Ok(())
}

struct QueryOnlyGuard<'a>(&'a Connection);

impl<'a> QueryOnlyGuard<'a> {
    fn enter(conn: &'a Connection) -> Result<Self> {
        conn.pragma_update(None, "query_only", true)?;
        Ok(Self(conn))
    }
}

impl Drop for QueryOnlyGuard<'_> {
    fn drop(&mut self) {
        let _ = self.0.pragma_update(None, "query_only", false);
    }
}

fn prepare_readonly<'a>(conn: &'a Connection, sql: &str) -> Result<rusqlite::Statement<'a>> {
    let cleaned = validate_readonly_sql(sql)?;
    let stmt = conn.prepare(cleaned)?;
    if !stmt.readonly() {
        return Err(Error::Invalid(
            "Tier 3 SQL is read-only: statement modifies data or schema".into(),
        ));
    }
    Ok(stmt)
}

fn skip_ws_and_comments(b: &[u8], mut i: usize) -> Result<usize> {
    while i < b.len() {
        if b[i].is_ascii_whitespace() {
            i += 1;
        } else if b[i..].starts_with(b"--") {
            i += b[i..]
                .iter()
                .position(|&c| c == b'\n')
                .map_or(b.len() - i, |n| n + 1);
        } else if b[i..].starts_with(b"/*") {
            let end = b[i + 2..]
                .windows(2)
                .position(|w| w == b"*/")
                .ok_or_else(|| Error::Invalid("unterminated SQL comment".into()))?;
            i += end + 4;
        } else {
            break;
        }
    }
    Ok(i)
}

fn validate_readonly_sql(sql: &str) -> Result<&str> {
    let b = sql.as_bytes();
    let start = skip_ws_and_comments(b, 0)?;
    if start >= b.len() {
        return Err(Error::Invalid("empty SQL query".into()));
    }
    let mut end = start;
    while end < b.len() && (b[end].is_ascii_alphanumeric() || b[end] == b'_') {
        end += 1;
    }
    let keyword = std::str::from_utf8(&b[start..end])
        .unwrap_or("")
        .to_ascii_uppercase();
    if !matches!(
        keyword.as_str(),
        "SELECT" | "WITH" | "EXPLAIN" | "VALUES" | "PRAGMA"
    ) {
        return Err(Error::Invalid(
            "Tier 3 SQL is read-only: only SELECT, WITH, EXPLAIN, VALUES and PRAGMA are allowed"
                .into(),
        ));
    }

    let mut k = start;
    while k < b.len() {
        let next = skip_ws_and_comments(b, k)?;
        if next != k {
            k = next;
            continue;
        }
        if b[k] == b'\'' || b[k] == b'"' {
            let q = b[k];
            k += 1;
            while k < b.len() {
                if b[k] == q {
                    k += 1;
                    if k < b.len() && b[k] == q {
                        k += 1;
                        continue;
                    }
                    break;
                }
                k += 1;
            }
        } else if b[k] == b';' {
            if skip_ws_and_comments(b, k + 1).map_or(true, |pos| pos < b.len()) {
                return Err(Error::Invalid(
                    "Tier 3 SQL is read-only: multiple statements are not permitted".into(),
                ));
            }
            return Ok(sql[..k].trim());
        } else {
            k += 1;
        }
    }
    Ok(sql.trim())
}

fn parameter_index(stmt: &rusqlite::Statement<'_>, name: &str) -> Result<Option<usize>> {
    if let Ok(index) = name.parse::<usize>() {
        return Ok((index > 0).then_some(index));
    }
    for candidate in [
        name.to_string(),
        format!(":{name}"),
        format!("@{name}"),
        format!("${name}"),
    ] {
        if let Some(index) = stmt.parameter_index(&candidate)? {
            return Ok(Some(index));
        }
    }
    Ok(None)
}

fn collect_rows(
    mut stmt: rusqlite::Statement<'_>,
    bound: impl rusqlite::Params,
) -> Result<Vec<serde_json::Value>> {
    let names: Vec<String> = stmt.column_names().map(str::to_string).collect();
    let mut rows = stmt.query(bound)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let mut object = serde_json::Map::new();
        for (idx, name) in names.iter().enumerate() {
            let value = match row.get_ref(idx)? {
                rusqlite::types::ValueRef::Null => serde_json::Value::Null,
                rusqlite::types::ValueRef::Integer(v) => serde_json::Value::from(v),
                rusqlite::types::ValueRef::Real(v) => serde_json::Value::from(v),
                rusqlite::types::ValueRef::Text(v) => {
                    serde_json::Value::from(String::from_utf8_lossy(v).to_string())
                }
                rusqlite::types::ValueRef::Blob(v) => serde_json::Value::from(
                    v.iter().map(|b| format!("{b:02x}")).collect::<String>(),
                ),
            };
            object.insert(name.clone(), value);
        }
        out.push(serde_json::Value::Object(object));
    }
    Ok(out)
}

fn json_to_sql_value(value: &serde_json::Value) -> rusqlite::types::Value {
    match value {
        serde_json::Value::Null => rusqlite::types::Value::Null,
        serde_json::Value::Bool(v) => rusqlite::types::Value::Integer(i64::from(*v)),
        serde_json::Value::Number(v) => v
            .as_i64()
            .map(rusqlite::types::Value::Integer)
            .or_else(|| v.as_f64().map(rusqlite::types::Value::Real))
            .unwrap_or(rusqlite::types::Value::Null),
        serde_json::Value::String(v) => rusqlite::types::Value::Text(v.clone()),
        other => rusqlite::types::Value::Text(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{IndexDb, read_chunk_hashes, replace_document_vectors, search_vectors};
    use crate::tier1::schema::{RawProperty, RawTypeSchema, TypeFolder};
    use crate::types::{DocPath, PropertyValue, TypeName};

    fn test_folder(properties: &[&str]) -> TypeFolder {
        let mut prop_map = BTreeMap::new();
        for &name in properties {
            prop_map.insert(
                name.to_string(),
                RawProperty {
                    kind: Some("string".into()),
                    ..RawProperty::default()
                },
            );
        }
        TypeFolder {
            name: TypeName::new("notes"),
            dir: "notes".into(),
            schema: RawTypeSchema {
                properties: prop_map,
                ..RawTypeSchema::default()
            },
        }
    }

    #[test]
    fn readonly_sql_allows_semicolons_in_strings_and_blocks_transactions() {
        let mut db = IndexDb::open_in_memory().unwrap();
        let rows = db.query_sql("SELECT 'a;b' AS s;", &[]).unwrap();
        assert_eq!(rows[0]["s"], "a;b");

        for blocked in ["BEGIN", "SAVEPOINT sp", "ROLLBACK", "SELECT 1; DROP TABLE documents"] {
            assert!(db.query_sql(blocked, &[]).is_err(), "{blocked} should be blocked");
        }
        db.set_meta("after_query", "ok").unwrap();
        assert_eq!(db.meta("after_query").unwrap().as_deref(), Some("ok"));
    }

    #[test]
    fn regenerate_views_handles_colliding_and_quoted_property_names() {
        let mut db = IndexDb::open_in_memory().unwrap();
        let folder = test_folder(&["a-b", "a_b", "quo\"ted"]);
        db.regenerate_views(&[folder]).unwrap();

        let indexes = db
            .query_sql(
                "SELECT name FROM sqlite_master WHERE type = 'index' AND name LIKE 'idx_type_notes%'",
                &[],
            )
            .unwrap();
        assert_eq!(indexes.len(), 3);

        let doc = DocPath::new("notes/item.md");
        let props = vec![
            ("a-b".into(), PropertyValue::String("dash".into())),
            ("a_b".into(), PropertyValue::String("under".into())),
            ("quo\"ted".into(), PropertyValue::String("quote".into())),
        ];
        db.upsert_document(&doc, Some(&TypeName::new("notes")), &props, None)
            .unwrap();

        let rows = db
            .query_sql(
                "SELECT doc_path, \"a-b\", \"a_b\", \"quo\"\"ted\" FROM type_notes",
                &[],
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["doc_path"], "notes/item.md");
        assert_eq!(rows[0]["a-b"], "dash");
        assert_eq!(rows[0]["a_b"], "under");
        assert_eq!(rows[0]["quo\"ted"], "quote");
    }

    #[test]
    fn ensure_views_records_hash_and_skips_when_unchanged() {
        let mut db = IndexDb::open_in_memory().unwrap();
        let folders = vec![test_folder(&["title"])];

        db.ensure_views(&folders, "h1").unwrap();
        assert_eq!(db.meta("views_schema_hash").unwrap().as_deref(), Some("h1"));

        let doc = DocPath::new("notes/hello.md");
        db.upsert_document(
            &doc,
            Some(&TypeName::new("notes")),
            &[("title".into(), PropertyValue::String("Hello".into()))],
            None,
        )
        .unwrap();
        let rows = db
            .query_sql("SELECT doc_path, title FROM type_notes", &[])
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["title"], "Hello");

        // Passing the same hash must skip regeneration without touching views.
        db.ensure_views(&[], "h1").unwrap();
        assert_eq!(db.meta("views_schema_hash").unwrap().as_deref(), Some("h1"));
        let rows_after = db
            .query_sql("SELECT doc_path, title FROM type_notes", &[])
            .unwrap();
        assert_eq!(rows_after.len(), 1);
        assert_eq!(rows_after[0]["title"], "Hello");
    }

    #[test]
    fn move_vectors_replaces_stale_destination_vectors() {
        let mut db = IndexDb::open_in_memory().unwrap();
        let spec = crate::vector::EmbeddingSpec::new("test-model", 384).unwrap();
        let a = DocPath::new("a.md");
        let b = DocPath::new("b.md");

        let mut emb_a = vec![0.0_f32; 384];
        emb_a[0] = 1.0;
        let mut emb_b = vec![0.0_f32; 384];
        emb_b[1] = 1.0;

        replace_document_vectors(&db, &spec, &a, &[("blk_a", emb_a.as_slice(), "ha")], &[]).unwrap();
        replace_document_vectors(&db, &spec, &b, &[("blk_b_stale", emb_b.as_slice(), "hb")], &[])
            .unwrap();

        db.move_vectors(&a, &b).unwrap();

        assert_eq!(db.vector_count().unwrap(), 1);
        let hits = search_vectors(&db, &emb_a, 10, None).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "b.md");
        assert_eq!(hits[0].1, "blk_a");
        assert!(read_chunk_hashes(&db, &a).unwrap().is_empty());
        assert_eq!(
            read_chunk_hashes(&db, &b)
                .unwrap()
                .get("blk_a")
                .map(String::as_str),
            Some("ha")
        );
    }
}
