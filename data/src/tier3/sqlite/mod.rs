//! The SQLite base tables, typed views, FTS5 index, `IndexDb` handle and SQL access.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use indexmap::IndexMap;
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};

use crate::error::{Error, Result};
use crate::projection::DocumentSnapshot;
use crate::tier1::schema::{TypeFolder, discover};
use crate::types::{Block, BlockId, DocPath, NodeHandle, PropertyType, PropertyValue, TypeName};

/// The single connection every Tier 3 index shares.
///
/// `sqlite-vec`, FTS5 and the typed views live in the same database (HIR-76
/// resolution), so there is exactly one handle: never open a second one.
/// `IndexDb` is cheap to clone and every clone shares the same connection,
/// which is what lets the vector tier and the backend write through one
/// handle.
#[derive(Clone)]
pub struct IndexDb {
    pub(crate) conn: Arc<Mutex<Connection>>,
}

/// One FTS5 hit.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct FullTextHit {
    /// Handle of the matching block.
    pub handle: NodeHandle,
    /// The block's text, as indexed.
    pub text: String,
    /// BM25 score; more negative is a better match in SQLite's `bm25()`.
    pub score: f64,
}

/// Install the extension once per process.
///
/// `sqlite-vec` registers as an auto-extension so every connection from this
/// process gets `vec0` without a second handle or an explicit load.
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
    /// Open or create `<project>/.hirn/index.db` and install the base tables.
    pub fn open(project_root: impl AsRef<Path>) -> Result<Self> {
        register_vec_extension();
        let root = project_root.as_ref();
        let hirn_dir = root.join(".hirn");
        if !hirn_dir.exists() {
            std::fs::create_dir_all(&hirn_dir).map_err(|e| Error::io(&hirn_dir, e))?;
        }
        let conn = Connection::open_with_flags(
            hirn_dir.join("index.db"),
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        // Two CLI processes may write the derived index at the same time. WAL
        // still serialises writers, so wait instead of failing immediately.
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        init(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Open a throwaway in-memory index, for tests.
    pub fn open_in_memory() -> Result<Self> {
        register_vec_extension();
        let conn = Connection::open_in_memory()?;
        init(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Lock the shared connection. Every entry point that touches SQL goes
    /// through here, so clones serialise on one handle rather than opening a
    /// second connection to the same file.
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

    /// Load `schema.toml` files for every type folder below `project_root` and
    /// regenerate the `type_<name>` views.
    pub fn refresh_schema(&mut self, project_root: impl AsRef<Path>) -> Result<Vec<TypeName>> {
        let folders = discover(project_root.as_ref())?;
        let names: Vec<TypeName> = folders.iter().map(|f| f.name.clone()).collect();
        self.regenerate_views(&folders)?;
        Ok(names)
    }

    /// Create or replace every `type_<name>` view and its per-property indexes.
    ///
    /// SQLite cannot index a view, so each declared property gets a partial index
    /// on the underlying `properties (key, value)` table. Views and indexes are
    /// dropped and recreated on `schema.toml` change, so a renamed or removed
    /// property never leaves a stale view or index behind.
    pub fn regenerate_views(&mut self, folders: &[TypeFolder]) -> Result<()> {
        self.write_tx(|tx| {
            for (kind, pattern) in [
                ("index", "idx\\_type\\_%"),
                ("view", "type\\_%"),
            ] {
                let existing: Vec<String> = {
                    let mut stmt = tx.prepare(&format!(
                        "SELECT name FROM sqlite_master WHERE type = '{kind}' AND name LIKE '{pattern}' ESCAPE '\\'"
                    ))?;
                    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
                    rows.collect::<std::result::Result<Vec<_>, _>>()?
                };
                let keyword = if kind == "index" { "INDEX" } else { "VIEW" };
                for name in existing {
                    tx.execute_batch(&format!("DROP {keyword} IF EXISTS \"{name}\""))?;
                }
            }

            for folder in folders {
                let props = folder.property_names();
                let view = folder.name.view_name();

                // `value` is stored as TEXT; a `number` or `boolean` property gets an
                // expression column so the view answers typed queries directly.
                let selected: Vec<String> = std::iter::once("d.doc_path AS doc_path".to_string())
                    .chain(props.iter().enumerate().map(|(idx, prop)| {
                        let column = format!("p{idx}.value");
                        match folder.property_sql_type(prop) {
                            "REAL" => format!("CAST({column} AS REAL) AS \"{prop}\""),
                            "INTEGER" => format!("CAST({column} AS INTEGER) AS \"{prop}\""),
                            _ => format!("{column} AS \"{prop}\""),
                        }
                    }))
                    .collect();
                let mut sql =
                    format!("SELECT {}\nFROM documents d", selected.join(",\n       "));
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

                tx.execute_batch(&format!("DROP VIEW IF EXISTS \"{view}\""))?;
                tx.execute_batch(&format!("CREATE VIEW \"{view}\" AS {sql}"))?;

                for prop in &props {
                    let idx_name = format!("idx_{}_{}", view, column_suffix(prop));
                    tx.execute_batch(&format!(
                        "CREATE INDEX \"{idx_name}\" ON properties (key, value) WHERE key = '{}'",
                        esc(prop)
                    ))?;
                }
            }
            Ok(())
        })
    }

    /// Upsert a document's `documents` row and its `properties` rows in one
    /// transaction. Leaves `blocks` and `blocks_fts` untouched, which is what a
    /// frontmatter-only edit needs.
    pub fn upsert_document(
        &mut self,
        doc: &DocPath,
        type_name: Option<&TypeName>,
        frontmatter: &[(String, PropertyValue)],
    ) -> Result<()> {
        self.write_tx(|tx| write_frontmatter(tx, doc, type_name, frontmatter))
    }

    /// Write frontmatter rows and the file freshness fingerprint together.
    pub(crate) fn update_frontmatter_with_file(
        &mut self,
        doc: &DocPath,
        type_name: Option<&TypeName>,
        frontmatter: &[(String, PropertyValue)],
        path: &Path,
    ) -> Result<()> {
        let fingerprint = FileFingerprint::of(path)?;
        self.write_tx(|tx| {
            write_frontmatter(tx, doc, type_name, frontmatter)?;
            write_fingerprint(tx, doc, &fingerprint)
        })
    }

    /// Write a document's frontmatter rows and block rows in one transaction.
    pub fn derive_document(
        &mut self,
        doc: &DocPath,
        type_name: Option<&TypeName>,
        snapshot: &DocumentSnapshot,
    ) -> Result<()> {
        self.write_tx(|tx| {
            write_frontmatter(tx, doc, type_name, &snapshot.frontmatter)?;
            write_blocks(tx, doc, &snapshot.blocks)
        })
    }

    /// Write derived rows and the freshness fingerprint together.
    pub fn derive_document_with_file(
        &mut self,
        doc: &DocPath,
        type_name: Option<&TypeName>,
        snapshot: &DocumentSnapshot,
        path: &Path,
    ) -> Result<()> {
        let fingerprint = FileFingerprint::of(path)?;
        self.write_tx(|tx| {
            write_frontmatter(tx, doc, type_name, &snapshot.frontmatter)?;
            write_blocks(tx, doc, &snapshot.blocks)?;
            write_fingerprint(tx, doc, &fingerprint)
        })
    }

    /// Replace a document's rows in `blocks` and `blocks_fts`.
    pub fn replace_blocks(&mut self, doc: &DocPath, blocks: &[Block]) -> Result<()> {
        self.write_tx(|tx| write_blocks(tx, doc, blocks))
    }

    /// Move a document's embeddings and chunk hashes to a new path.
    ///
    /// The block ids travel with the CRDT state during a rename, so the hashes
    /// still describe the same chunks. Moving the rows avoids losing semantic
    /// search for the moved document until the next embedding pass.
    pub fn move_vectors(&mut self, from: &DocPath, to: &DocPath) -> Result<()> {
        self.write_tx(|tx| {
            let vectors: Vec<(String, Vec<u8>)> = {
                let mut stmt =
                    tx.prepare("SELECT block_id, embedding FROM vec_blocks WHERE doc_path = ?1")?;
                let rows = stmt.query_map(params![from.as_str()], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
                })?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            };
            let hashes: Vec<(String, String)> = {
                let mut stmt =
                    tx.prepare("SELECT block_id, hash FROM chunk_hashes WHERE doc_path = ?1")?;
                let rows = stmt.query_map(params![from.as_str()], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            };
            for (block_id, embedding) in vectors {
                tx.execute(
                    "INSERT INTO vec_blocks (doc_path, block_id, embedding) VALUES (?1, ?2, ?3)",
                    params![to.as_str(), block_id, embedding],
                )?;
            }
            for (block_id, hash) in hashes {
                tx.execute(
                    "INSERT INTO chunk_hashes (doc_path, block_id, hash) VALUES (?1, ?2, ?3)
                     ON CONFLICT (doc_path, block_id) DO UPDATE SET hash = excluded.hash",
                    params![to.as_str(), block_id, hash],
                )?;
            }
            tx.execute(
                "DELETE FROM vec_blocks WHERE doc_path = ?1",
                params![from.as_str()],
            )?;
            tx.execute(
                "DELETE FROM chunk_hashes WHERE doc_path = ?1",
                params![from.as_str()],
            )?;
            Ok(())
        })
    }

    /// Remove a document from every derived table.
    pub fn delete_document(&mut self, doc: &DocPath) -> Result<()> {
        self.write_tx(|tx| {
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
                tx.execute(
                    &format!("DELETE FROM {table} WHERE doc_path = ?1"),
                    params![doc.as_str()],
                )?;
            }
            Ok(())
        })
    }

    /// Remove every derived row, for a full rebuild.
    pub fn clear(&mut self) -> Result<()> {
        self.write_tx(|tx| {
            tx.execute_batch(
                "DELETE FROM blocks_fts;
                 DELETE FROM blocks;
                 DELETE FROM properties;
                 DELETE FROM documents;
                 DELETE FROM vec_blocks;
                 DELETE FROM chunk_hashes;
                 DELETE FROM document_files;",
            )?;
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

    /// Number of stored chunk embeddings.
    pub fn vector_count(&self) -> Result<usize> {
        let conn = self.lock()?;
        let count: i64 = conn.query_row("SELECT count(*) FROM vec_blocks", [], |row| row.get(0))?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    /// Number of indexed non-empty blocks.
    pub fn embeddable_block_count(&self) -> Result<usize> {
        let conn = self.lock()?;
        let count: i64 = conn.query_row(
            "SELECT count(*) FROM blocks WHERE trim(text) <> ''",
            [],
            |row| row.get(0),
        )?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    /// Checkpoint the SQLite write-ahead log when possible.
    pub fn checkpoint(&self) -> Result<()> {
        let conn = self.lock()?;
        conn.pragma_update(None, "wal_checkpoint", "PASSIVE")?;
        Ok(())
    }

    /// Document paths with at least one embedding.
    pub fn vector_doc_paths(&self) -> Result<Vec<String>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare("SELECT DISTINCT doc_path FROM vec_blocks ORDER BY doc_path")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Record the Markdown file fingerprint behind a document's index rows.
    pub fn record_file(&mut self, doc: &DocPath, path: &Path) -> Result<()> {
        let fingerprint = FileFingerprint::of(path)?;
        let conn = self.lock()?;
        write_fingerprint(&conn, doc, &fingerprint)
    }

    /// Remove a document's recorded file fingerprint.
    pub fn forget_file(&mut self, doc: &DocPath) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "DELETE FROM document_files WHERE doc_path = ?1",
            params![doc.as_str()],
        )?;
        Ok(())
    }

    /// Read every file fingerprint.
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

    /// Read an index metadata value.
    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare("SELECT value FROM index_meta WHERE key = ?1")?;
        let mut rows = stmt.query(params![key])?;
        Ok(rows.next()?.map(|row| row.get(0)).transpose()?)
    }

    /// Write an index metadata value.
    pub fn set_meta(&mut self, key: &str, value: &str) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO index_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Run a read-only `SELECT` and return the rows as JSON objects.
    pub fn query_sql(&self, sql: &str) -> Result<Vec<serde_json::Value>> {
        self.query_sql_params(sql, &[])
    }

    /// Run a read-only `SELECT` with JSON bind parameters.
    pub fn query_sql_params(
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

    /// Run a read-only `SELECT` with named bind parameters.
    ///
    /// Keys are accepted as `name`, `:name`, `@name` or `$name`; numeric keys bind
    /// to positional `?N` parameters. Unknown names fail instead of silently
    /// binding the wrong column.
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

    /// BM25 full-text search over block text.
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
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Error::from)
    }

    /// Whether `doc` currently has an indexed row in `documents`.
    pub(crate) fn has_document(&self, doc: &DocPath) -> Result<bool> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare("SELECT 1 FROM documents WHERE doc_path = ?1 LIMIT 1")?;
        Ok(stmt.exists(params![doc.as_str()])?)
    }

    /// Every indexed document path.
    pub(crate) fn document_paths(&self) -> Result<Vec<String>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare("SELECT doc_path FROM documents")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Every indexed document as `(doc_path, title, type_name)` ordered by path.
    pub(crate) fn list_documents(&self) -> Result<Vec<DocumentRow>> {
        let conn = self.lock()?;
        let mut stmt =
            conn.prepare("SELECT doc_path, title, type_name FROM documents ORDER BY doc_path")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// All frontmatter properties grouped by document path, decoded for filter matching.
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

    /// Cached `blake3` chunk hashes for one document.
    pub(crate) fn chunk_hashes(&self, doc: &DocPath) -> Result<HashMap<String, String>> {
        read_chunk_hashes(self, doc)
    }

    /// Drift tuple: `(new_files, changed_files, missing_files, orphaned_documents)`.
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
    conn.pragma_update(None, "journal_mode", "WAL")
        .or_else(|_| Ok::<(), rusqlite::Error>(()))
        .ok();
    // Tier 3 is derived and recomputable: a torn commit is fixed by
    // `rebuild_index`, so full durability buys nothing but fsyncs per write.
    conn.pragma_update(None, "synchronous", "NORMAL")
        .or_else(|_| Ok::<(), rusqlite::Error>(()))
        .ok();
    migrate_legacy_blocks(conn)?;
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

        -- Contentless FTS: token data only. The original text lives once, in
        -- `blocks`, and is joined back by rowid.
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

        -- Fingerprint of the Tier 1 file a document row was derived from.
        -- Freshness compares this against the filesystem before serving a
        -- query, so a stale index is never presented as current.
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

        CREATE VIRTUAL TABLE IF NOT EXISTS vec_blocks USING vec0(
            doc_path TEXT partition key,
            block_id TEXT,
            embedding float[384] distance_metric=cosine
        );
        ",
    )?;
    Ok(())
}

/// Drop the pre-rowid `blocks` schema.
///
/// Block ids used to be the primary key, so the index stored a second copy of
/// the text in a normal FTS5 content table and a separate rowid map. The new
/// schema keys FTS by `blocks.id` and keeps the block id only as a unique
/// attribute. Vectors and hashes are dropped because their keys were the old
/// cold-parse ids; the next rebuild re-embeds them.
fn migrate_legacy_blocks(conn: &Connection) -> Result<()> {
    let has_blocks: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'blocks')",
        [],
        |row| row.get(0),
    )?;
    if !has_blocks {
        return Ok(());
    }
    let mut has_id = false;
    {
        let mut stmt = conn.prepare("PRAGMA table_info(blocks)")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(1)?;
            if name == "id" {
                has_id = true;
                break;
            }
        }
    }
    if has_id {
        return Ok(());
    }
    conn.execute_batch(
        "DROP TABLE IF EXISTS blocks_fts;
         DROP TABLE IF EXISTS blocks_fts_map;
         DROP TABLE IF EXISTS blocks;
         DROP TABLE IF EXISTS chunk_hashes;
         DROP TABLE IF EXISTS vec_blocks;
         DELETE FROM document_files;
         DELETE FROM documents;
         DELETE FROM properties;
         DELETE FROM index_meta;",
    )?;
    Ok(())
}

fn esc(value: &str) -> String {
    value.replace('\'', "''")
}

/// One Markdown file's fingerprint, as recorded when its index rows were
/// derived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFingerprint {
    /// Modification time in nanoseconds since the Unix epoch.
    pub mtime_ns: i64,
    /// File size in bytes.
    pub size: i64,
    /// `blake3` of the file's bytes.
    pub hash: String,
}

impl FileFingerprint {
    /// Read a file's metadata and bytes once and hash those exact bytes.
    pub fn of(path: &Path) -> Result<Self> {
        let metadata = std::fs::metadata(path).map_err(|e| Error::io(path, e))?;
        let mtime_ns = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX))
            .unwrap_or(0);
        let size = i64::try_from(metadata.len()).unwrap_or(i64::MAX);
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
    conn: &rusqlite::Connection,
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

/// Encode a vector the way `sqlite-vec` expects: little-endian `f32` bytes.
fn encode_vector(values: &[f32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

/// Insert one chunk embedding into `vec_blocks`, replacing any older row.
pub fn upsert_vector(
    db: &IndexDb,
    doc: &DocPath,
    block_id: &str,
    embedding: &[f32],
) -> Result<()> {
    db.write_tx(|tx| {
        tx.execute(
            "DELETE FROM vec_blocks WHERE doc_path = ?1 AND block_id = ?2",
            params![doc.as_str(), block_id],
        )?;
        tx.execute(
            "INSERT INTO vec_blocks (doc_path, block_id, embedding) VALUES (?1, ?2, ?3)",
            params![doc.as_str(), block_id, encode_vector(embedding)],
        )?;
        Ok(())
    })
}

/// Atomically upsert changed chunk embeddings/hashes and remove stale chunks
/// for a document in a single SQLite transaction.
pub(crate) fn replace_document_vectors(
    db: &IndexDb,
    doc: &DocPath,
    upserts: &[(&str, &[f32], &str)],
    deletes: &[&str],
) -> Result<()> {
    if upserts.is_empty() && deletes.is_empty() {
        return Ok(());
    }
    db.write_tx(|tx| {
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
            tx.execute(
                "DELETE FROM vec_blocks WHERE doc_path = ?1 AND block_id = ?2",
                params![doc.as_str(), block_id],
            )?;
            tx.execute(
                "DELETE FROM chunk_hashes WHERE doc_path = ?1 AND block_id = ?2",
                params![doc.as_str(), block_id],
            )?;
        }
        Ok(())
    })
}

/// Every `(block_id, embedding)` pair stored for one document.
pub fn read_vectors(db: &IndexDb, doc: &DocPath) -> Result<Vec<(String, Vec<f32>)>> {
    let conn = db.lock()?;
    let mut stmt =
        conn.prepare("SELECT block_id, embedding FROM vec_blocks WHERE doc_path = ?1")?;
    let rows = stmt.query_map(params![doc.as_str()], |row| {
        let block_id: String = row.get(0)?;
        let blob: Vec<u8> = row.get(1)?;
        let floats = blob
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| f32::from_le_bytes(*chunk))
            .collect();
        Ok((block_id, floats))
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// Nearest neighbours to `query` across every document.
pub fn search_vectors(db: &IndexDb, query: &[f32], k: usize) -> Result<Vec<(String, String, f32)>> {
    let conn = db.lock()?;
    let mut stmt = conn.prepare(
        "SELECT doc_path, block_id, distance
         FROM vec_blocks
         WHERE embedding MATCH ?1 AND k = ?2
         ORDER BY distance",
    )?;
    let rows = stmt.query_map(params![encode_vector(query), k as i64], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// Remember a chunk's content hash so unchanged text skips re-embedding.
pub fn write_chunk_hash(db: &IndexDb, doc: &DocPath, block_id: &str, hash: &str) -> Result<()> {
    let conn = db.lock()?;
    conn.execute(
        "INSERT INTO chunk_hashes (doc_path, block_id, hash) VALUES (?1, ?2, ?3)
         ON CONFLICT (doc_path, block_id) DO UPDATE SET hash = excluded.hash",
        params![doc.as_str(), block_id, hash],
    )?;
    Ok(())
}

/// Drop one block's embedding and content hash.
pub fn delete_chunk(db: &IndexDb, doc: &DocPath, block_id: &str) -> Result<()> {
    db.write_tx(|tx| {
        tx.execute(
            "DELETE FROM vec_blocks WHERE doc_path = ?1 AND block_id = ?2",
            params![doc.as_str(), block_id],
        )?;
        tx.execute(
            "DELETE FROM chunk_hashes WHERE doc_path = ?1 AND block_id = ?2",
            params![doc.as_str(), block_id],
        )?;
        Ok(())
    })
}

/// Drop the embeddings and hashes of one document.
pub fn delete_vectors(db: &IndexDb, doc: &DocPath) -> Result<()> {
    db.write_tx(|tx| {
        tx.execute(
            "DELETE FROM vec_blocks WHERE doc_path = ?1",
            params![doc.as_str()],
        )?;
        tx.execute(
            "DELETE FROM chunk_hashes WHERE doc_path = ?1",
            params![doc.as_str()],
        )?;
        Ok(())
    })
}

/// The hash-tagged chunk table used for `blake3` caching.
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
            let kind = format!("{:?}", value.type_name()).to_lowercase();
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
    // `blocks_fts` is contentless and keyed by the `blocks` rowid, so removing
    // one document is a real indexed delete rather than a table scan.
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
                let rowid = tx.last_insert_rowid();
                fts_stmt.execute(params![rowid, block.text])?;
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

fn prepare_readonly<'a>(
    conn: &'a rusqlite::Connection,
    sql: &str,
) -> Result<rusqlite::Statement<'a>> {
    let cleaned = validate_readonly_sql(sql)?;
    let stmt = conn.prepare(cleaned)?;
    if !stmt.readonly() {
        return Err(Error::Invalid(
            "Tier 3 SQL is read-only: statement modifies data or schema".into(),
        ));
    }
    Ok(stmt)
}

fn validate_readonly_sql(sql: &str) -> Result<&str> {
    let b = sql.as_bytes();
    let (mut i, mut kw_end) = (0usize, None::<(usize, usize)>);
    while i < b.len() {
        if b[i].is_ascii_whitespace() {
            i += 1;
        } else if b[i..].starts_with(b"--") {
            i += b[i..].iter().position(|&c| c == b'\n').map_or(b.len() - i, |n| n + 1);
        } else if b[i..].starts_with(b"/*") {
            let end = b[i + 2..].windows(2).position(|w| w == b"*/")
                .ok_or_else(|| Error::Invalid("unterminated SQL comment".into()))?;
            i += end + 4;
        } else {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            kw_end = Some((start, i));
            break;
        }
    }
    let Some((s, e)) = kw_end else {
        return Err(Error::Invalid("empty SQL query".into()));
    };
    let keyword = std::str::from_utf8(&b[s..e]).unwrap_or("").to_ascii_uppercase();
    if !matches!(keyword.as_str(), "SELECT" | "WITH" | "EXPLAIN" | "VALUES" | "PRAGMA") {
        return Err(Error::Invalid(
            "Tier 3 SQL is read-only: only SELECT, WITH, EXPLAIN, VALUES and PRAGMA are allowed"
                .into(),
        ));
    }

    // Reject multiple statements while allowing semicolons inside quotes/comments.
    let mut k = 0usize;
    while k < b.len() {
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
        } else if b[k..].starts_with(b"--") {
            k += b[k..].iter().position(|&c| c == b'\n').map_or(b.len() - k, |n| n + 1);
        } else if b[k..].starts_with(b"/*") {
            let end = b[k + 2..].windows(2).position(|w| w == b"*/")
                .ok_or_else(|| Error::Invalid("unterminated SQL comment".into()))?;
            k += end + 4;
        } else if b[k] == b';' {
            let tail = &sql[k + 1..];
            if has_non_comment_sql(tail) {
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

fn has_non_comment_sql(sql: &str) -> bool {
    let b = sql.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_whitespace() {
            i += 1;
        } else if b[i..].starts_with(b"--") {
            i += b[i..].iter().position(|&c| c == b'\n').map_or(b.len() - i, |n| n + 1);
        } else if b[i..].starts_with(b"/*") {
            match b[i + 2..].windows(2).position(|w| w == b"*/") {
                Some(end) => i += end + 4,
                None => return true,
            }
        } else {
            return true;
        }
    }
    false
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
    use super::IndexDb;

    #[test]
    fn readonly_sql_allows_semicolons_in_strings_and_blocks_transactions() {
        let mut db = IndexDb::open_in_memory().unwrap();
        let rows = db.query_sql("SELECT 'a;b' AS s;").unwrap();
        assert_eq!(rows[0]["s"], "a;b");

        for blocked in ["BEGIN", "SAVEPOINT sp", "ROLLBACK", "SELECT 1; DROP TABLE documents"] {
            assert!(db.query_sql(blocked).is_err(), "{blocked} should be blocked");
        }
        // `QueryOnlyGuard` must restore write capability after a read-only query.
        db.set_meta("after_query", "ok").unwrap();
        assert_eq!(db.meta("after_query").unwrap().as_deref(), Some("ok"));
    }
}
