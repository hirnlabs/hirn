//! Persistence of Loro documents in `<project>/.hirn/crdt.db` (SQLite WAL).

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};

use crate::error::{Error, Result};
use crate::types::{DocPath, ProjectLayout};

use super::doc::LoroDocument;

/// Auto-compact once this many incremental deltas accumulate for a document.
pub const AUTO_COMPACT_DELTA_COUNT: usize = 32;
/// Auto-compact once total delta payload reaches 64 KiB for a document.
pub const AUTO_COMPACT_DELTA_BYTES: usize = 64 * 1024;

#[derive(Debug, Default)]
pub(crate) struct StorageAudit {
    pub(crate) orphaned_crdt_docs: Vec<String>,
    pub(crate) orphaned_deltas: Vec<String>,
}

/// Loads, saves, and compacts per-document Loro state in `.hirn/crdt.db`.
#[derive(Clone)]
pub struct LoroStore {
    conn: Arc<Mutex<Connection>>,
}

impl LoroStore {
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let layout = ProjectLayout::new(root.as_ref().to_path_buf());
        let hirn_dir = layout.hirn_dir();
        std::fs::create_dir_all(&hirn_dir).map_err(|e| Error::io(&hirn_dir, e))?;
        let conn = Connection::open_with_flags(
            layout.crdt_db(),
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(Duration::from_secs(5))?;
        init_schema(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| Error::Sqlite("crdt.db connection lock poisoned".into()))
    }

    fn write_tx<T>(&self, f: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>) -> Result<T> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    pub fn load(&self, doc: &DocPath) -> Result<LoroDocument> {
        let conn = self.lock()?;
        load_with_conn(&conn, doc.as_str())
    }

    /// Persist a document, appending incremental deltas and auto-compacting in
    /// the same transaction when the delta threshold is reached.
    pub fn save(&self, doc: &DocPath, document: &LoroDocument) -> Result<()> {
        let key = doc.as_str();
        self.write_tx(|tx| {
            let existing_row: Option<Option<Vec<u8>>> = tx
                .query_row(
                    "SELECT pending_updates FROM crdt_docs WHERE doc_key = ?1",
                    params![key],
                    |row| row.get(0),
                )
                .optional()?;
            let (loaded_max_id, base) = document.journal_snapshot();
            if existing_row.is_none() {
                insert_snapshot(tx, key, document, false)?;
                if loaded_max_id > 0 {
                    tx.execute(
                        "DELETE FROM crdt_deltas WHERE doc_key = ?1 AND id <= ?2",
                        params![key, loaded_max_id],
                    )?;
                }
                document.set_journal(0, true);
                return Ok(());
            }
            let existing_pending = existing_row.flatten();

            let mut new_max_id = loaded_max_id;
            let mut version_changed = false;
            if document.version_vector() != base {
                let bytes = document.export_updates(&base)?;
                tx.execute(
                    "INSERT INTO crdt_deltas (doc_key, payload, created_at)
                     VALUES (?1, ?2, unixepoch())",
                    params![key, bytes],
                )?;
                new_max_id = loaded_max_id.max(tx.last_insert_rowid());
                version_changed = true;
            }

            let local_pending = document.export_pending_updates()?;
            match (existing_pending.is_some(), local_pending.as_deref()) {
                (false, None) => {}
                (false, Some(pending_bytes)) => {
                    tx.execute(
                        "UPDATE crdt_docs SET pending_updates = ?2, updated_at = unixepoch()
                         WHERE doc_key = ?1",
                        params![key, pending_bytes],
                    )?;
                }
                (true, local_opt) => {
                    let merged = load_with_conn(tx, key)?;
                    if let Some(bytes) = local_opt {
                        merged.apply_updates(bytes)?;
                    }
                    let resolved_pending = merged.export_pending_updates()?;
                    tx.execute(
                        "UPDATE crdt_docs SET pending_updates = ?2, updated_at = unixepoch()
                         WHERE doc_key = ?1",
                        params![key, resolved_pending.as_deref()],
                    )?;
                }
            }

            let (count, total_bytes): (i64, i64) = tx.query_row(
                "SELECT COUNT(*), COALESCE(SUM(LENGTH(payload)), 0)
                 FROM crdt_deltas WHERE doc_key = ?1",
                params![key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if (count as usize >= AUTO_COMPACT_DELTA_COUNT
                || total_bytes as usize >= AUTO_COMPACT_DELTA_BYTES)
                && compact_with_conn(tx, key)?
            {
                document.set_journal(0, true);
            } else if version_changed {
                document.set_journal(new_max_id, true);
            }
            Ok(())
        })
    }

    /// Create the first snapshot only if no process has created one yet.
    pub fn create_snapshot_if_absent(
        &self,
        doc: &DocPath,
        document: &LoroDocument,
    ) -> Result<bool> {
        let key = doc.as_str();
        let created = self.write_tx(|tx| insert_snapshot(tx, key, document, true))?;
        if created {
            document.set_journal(0, true);
        }
        Ok(created)
    }

    pub fn has_state(&self, doc: &DocPath) -> Result<bool> {
        let key = doc.as_str();
        let conn = self.lock()?;
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM crdt_docs WHERE doc_key = ?1)
                 OR EXISTS(SELECT 1 FROM crdt_deltas WHERE doc_key = ?1)",
            params![key],
            |row| row.get(0),
        )?)
    }

    /// Fold all visible deltas for `doc` into a fresh snapshot atomically.
    pub fn compact(&self, doc: &DocPath) -> Result<bool> {
        let key = doc.as_str();
        self.write_tx(|tx| compact_with_conn(tx, key))
    }

    pub fn compact_all(&self) -> Result<usize> {
        let keys = {
            let conn = self.lock()?;
            query_strings(&conn, "SELECT DISTINCT doc_key FROM crdt_deltas")?
        };
        let mut compacted = 0;
        for key in keys {
            if self.compact(&DocPath::new(key))? {
                compacted += 1;
            }
        }
        Ok(compacted)
    }

    pub fn remove(&self, doc: &DocPath) -> Result<()> {
        let key = doc.as_str();
        self.write_tx(|tx| {
            tx.execute("DELETE FROM crdt_deltas WHERE doc_key = ?1", params![key])?;
            tx.execute("DELETE FROM crdt_docs WHERE doc_key = ?1", params![key])?;
            Ok(())
        })
    }

    pub fn move_document(&self, from: &DocPath, to: &DocPath) -> Result<()> {
        let (from_key, to_key) = (from.as_str(), to.as_str());
        if from_key == to_key {
            return Ok(());
        }
        self.write_tx(|tx| {
            tx.execute("DELETE FROM crdt_deltas WHERE doc_key = ?1", params![to_key])?;
            tx.execute("DELETE FROM crdt_docs WHERE doc_key = ?1", params![to_key])?;
            tx.execute(
                "UPDATE crdt_docs SET doc_key = ?2 WHERE doc_key = ?1",
                params![from_key, to_key],
            )?;
            tx.execute(
                "UPDATE crdt_deltas SET doc_key = ?2 WHERE doc_key = ?1",
                params![from_key, to_key],
            )?;
            Ok(())
        })
    }

    pub fn checkpoint(&self) -> Result<()> {
        let conn = self.lock()?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(())
    }

    pub(crate) fn audit(&self, root: &Path) -> Result<StorageAudit> {
        let conn = self.lock()?;
        let mut out = StorageAudit::default();

        let doc_keys = query_strings(&conn, "SELECT doc_key FROM crdt_docs ORDER BY doc_key")?;
        let live_keys: HashSet<String> = doc_keys.iter().cloned().collect();
        for key in doc_keys {
            if !DocPath::new(&key).to_fs_path(root).exists() {
                out.orphaned_crdt_docs.push(key);
            }
        }

        for key in query_strings(
            &conn,
            "SELECT DISTINCT doc_key FROM crdt_deltas ORDER BY doc_key",
        )? {
            if !live_keys.contains(&key) {
                out.orphaned_deltas.push(key);
            }
        }
        Ok(out)
    }
}

fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;

         CREATE TABLE IF NOT EXISTS crdt_docs (
             doc_key         TEXT PRIMARY KEY,
             snapshot        BLOB NOT NULL,
             pending_updates BLOB,
             updated_at      INTEGER NOT NULL DEFAULT (unixepoch())
         );

         CREATE TABLE IF NOT EXISTS crdt_deltas (
             id              INTEGER PRIMARY KEY AUTOINCREMENT,
             doc_key         TEXT NOT NULL,
             payload         BLOB NOT NULL,
             created_at      INTEGER NOT NULL DEFAULT (unixepoch())
         );
         CREATE INDEX IF NOT EXISTS idx_crdt_deltas_doc ON crdt_deltas(doc_key, id);",
    )?;
    Ok(())
}

fn insert_snapshot(
    tx: &rusqlite::Transaction<'_>,
    key: &str,
    document: &LoroDocument,
    or_ignore: bool,
) -> Result<bool> {
    let snapshot = document.export_snapshot()?;
    let pending = document.export_pending_updates()?;
    let verb = if or_ignore {
        "INSERT OR IGNORE"
    } else {
        "INSERT"
    };
    let changed = tx.execute(
        &format!(
            "{verb} INTO crdt_docs (doc_key, snapshot, pending_updates, updated_at)
             VALUES (?1, ?2, ?3, unixepoch())"
        ),
        params![key, snapshot, pending],
    )?;
    Ok(changed == 1)
}

fn compact_with_conn(tx: &rusqlite::Transaction<'_>, key: &str) -> Result<bool> {
    let document = load_with_conn(tx, key)?;
    let (max_id, _) = document.journal_snapshot();
    if max_id == 0 {
        return Ok(false);
    }
    let snapshot = document.export_snapshot()?;
    let pending = document.export_pending_updates()?;
    tx.execute(
        "INSERT OR REPLACE INTO crdt_docs (doc_key, snapshot, pending_updates, updated_at)
         VALUES (?1, ?2, ?3, unixepoch())",
        params![key, snapshot, pending],
    )?;
    tx.execute(
        "DELETE FROM crdt_deltas WHERE doc_key = ?1 AND id <= ?2",
        params![key, max_id],
    )?;
    Ok(true)
}

fn query_strings(conn: &Connection, sql: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

fn load_with_conn(conn: &Connection, key: &str) -> Result<LoroDocument> {
    let row: Option<(Vec<u8>, Option<Vec<u8>>)> = conn
        .query_row(
            "SELECT snapshot, pending_updates FROM crdt_docs WHERE doc_key = ?1",
            params![key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;

    let document = match row {
        Some((snapshot, pending)) => {
            let doc = LoroDocument::import(&snapshot)?;
            if let Some(pending_bytes) = pending {
                doc.apply_updates(&pending_bytes)?;
            }
            doc
        }
        None => LoroDocument::new(),
    };

    let mut stmt =
        conn.prepare("SELECT id, payload FROM crdt_deltas WHERE doc_key = ?1 ORDER BY id ASC")?;
    let mut rows = stmt.query(params![key])?;
    let mut max_id = 0i64;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let payload: Vec<u8> = row.get(1)?;
        document.apply_updates(&payload)?;
        max_id = max_id.max(id);
    }
    document.set_journal(max_id, true);
    Ok(document)
}

#[cfg(test)]
mod tests {
    use super::LoroStore;
    use crate::tier2::LoroDocument;
    use crate::types::{BlockKind, DocPath, PropertyValue};

    #[test]
    fn concurrent_save_preserves_other_process_pending_updates() {
        let dir = tempfile::tempdir().unwrap();
        let store = LoroStore::open(dir.path()).unwrap();
        let doc = DocPath::new("note.md");

        let peer_a = LoroDocument::new();
        peer_a.append_block(BlockKind::Paragraph, "initial").unwrap();
        let base = peer_a.export_snapshot().unwrap();
        let vv0 = peer_a.version_vector();

        peer_a.set_block_text_at(0, "step 1").unwrap();
        let delta_1 = peer_a.export_updates(&vv0).unwrap();
        let vv1 = peer_a.version_vector();

        peer_a.set_block_text_at(0, "step 2").unwrap();
        let delta_2 = peer_a.export_updates(&vv1).unwrap();

        store.save(&doc, &LoroDocument::import(&base).unwrap()).unwrap();

        let handle_1 = store.load(&doc).unwrap();
        let handle_2 = store.load(&doc).unwrap();

        handle_1.apply_updates(&delta_2).unwrap();
        assert!(handle_1.export_pending_updates().unwrap().is_some());
        store.save(&doc, &handle_1).unwrap();

        handle_2
            .set_property("status", &PropertyValue::String("edited".into()))
            .unwrap();
        store.save(&doc, &handle_2).unwrap();

        let loaded = store.load(&doc).unwrap();
        assert!(loaded.export_pending_updates().unwrap().is_some());

        loaded.apply_updates(&delta_1).unwrap();
        assert!(loaded.export_pending_updates().unwrap().is_none());
        let snap = loaded.snapshot().unwrap();
        assert_eq!(snap.blocks[0].text, "step 2");
        assert_eq!(
            snap.property("status"),
            Some(&PropertyValue::String("edited".into()))
        );

        store.save(&doc, &loaded).unwrap();
        let resolved = store.load(&doc).unwrap();
        assert!(resolved.export_pending_updates().unwrap().is_none());
        let resolved_snap = resolved.snapshot().unwrap();
        assert_eq!(resolved_snap.blocks[0].text, "step 2");
        assert_eq!(
            resolved_snap.property("status"),
            Some(&PropertyValue::String("edited".into()))
        );
    }

    #[test]
    fn move_document_overwrites_orphaned_destination_row() {
        let dir = tempfile::tempdir().unwrap();
        let store = LoroStore::open(dir.path()).unwrap();
        let a = DocPath::new("a.md");
        let b = DocPath::new("b.md");

        let doc_a = LoroDocument::new();
        doc_a.append_block(BlockKind::Paragraph, "content a").unwrap();
        store.save(&a, &doc_a).unwrap();

        let doc_b = LoroDocument::new();
        doc_b.append_block(BlockKind::Paragraph, "content b").unwrap();
        store.save(&b, &doc_b).unwrap();
        doc_b.set_block_text_at(0, "content b delta").unwrap();
        store.save(&b, &doc_b).unwrap();

        store.move_document(&a, &b).unwrap();

        assert!(!store.has_state(&a).unwrap());
        let loaded_b = store.load(&b).unwrap();
        let snap_b = loaded_b.snapshot().unwrap();
        assert_eq!(snap_b.blocks.len(), 1);
        assert_eq!(snap_b.blocks[0].text, "content a");
    }
}
