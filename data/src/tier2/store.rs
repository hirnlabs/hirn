//! Persistence of Loro documents in `<project>/.hirn/crdt.db` (SQLite WAL).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};

use crate::error::{Error, Result};
use crate::types::{DocId, ProjectLayout};

use super::doc::LoroDocument;
use super::manifest::{ProjectManifest, is_markdown_deleted};

/// Auto-compact once this many incremental deltas accumulate for a document.
pub const AUTO_COMPACT_DELTA_COUNT: usize = 32;
/// Auto-compact once total delta payload reaches 64 KiB for a document.
pub const AUTO_COMPACT_DELTA_BYTES: usize = 64 * 1024;

#[derive(Debug, Default)]
pub(crate) struct StorageAudit {
    pub(crate) orphaned_crdt_docs: Vec<String>,
    pub(crate) orphaned_deltas: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct StoredDocState {
    pub(crate) has_pending: bool,
    pub(crate) version_vector: loro::VersionVector,
}

/// Loads, saves, and compacts per-document Loro state in `.hirn/crdt.db`.
#[derive(Clone)]
pub struct LoroStore {
    conn: Arc<Mutex<Connection>>,
    peer_id: Option<u64>,
}

impl LoroStore {
    #[cfg(test)]
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_peer_id(root, None)
    }

    pub fn open_with_peer_id(root: impl AsRef<Path>, peer_id: Option<u64>) -> Result<Self> {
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
            peer_id,
        })
    }

    pub fn peer_id(&self) -> Option<u64> {
        self.peer_id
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

    pub fn load(&self, id: &DocId) -> Result<LoroDocument> {
        let conn = self.lock()?;
        load_with_conn(&conn, id.as_str(), self.peer_id)
    }

    /// Persist a document, appending incremental deltas and auto-compacting in
    /// the same transaction when the delta threshold is reached.
    pub fn save(&self, id: &DocId, document: &LoroDocument) -> Result<()> {
        let key = id.as_str();
        let peer_id = self.peer_id;
        self.write_tx(|tx| {
            type ExistingDocMeta = (Option<Vec<u8>>, Option<Vec<u8>>);
            let existing_row: Option<ExistingDocMeta> = tx
                .query_row(
                    "SELECT pending_updates, version_vector FROM crdt_docs WHERE doc_uuid = ?1",
                    params![key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let (loaded_max_id, base) = document.journal_snapshot();
            let Some((existing_pending, existing_vv)) = existing_row else {
                insert_snapshot(tx, key, document, false)?;
                if loaded_max_id > 0 {
                    tx.execute(
                        "DELETE FROM crdt_deltas WHERE doc_uuid = ?1 AND id <= ?2",
                        params![key, loaded_max_id],
                    )?;
                }
                document.set_journal(0, true);
                return Ok(());
            };

            let mut new_max_id = loaded_max_id;
            let mut version_changed = false;
            if document.version_vector() != base {
                let bytes = document.export_updates(&base)?;
                tx.execute(
                    "INSERT INTO crdt_deltas (doc_uuid, payload, created_at)
                     VALUES (?1, ?2, unixepoch())",
                    params![key, bytes],
                )?;
                new_max_id = loaded_max_id.max(tx.last_insert_rowid());
                version_changed = true;
            }

            if version_changed || existing_vv.is_none() {
                let merged_vv = match existing_vv
                    .as_deref()
                    .and_then(|bytes| loro::VersionVector::decode(bytes).ok())
                {
                    Some(mut vv) => {
                        vv.merge(&document.version_vector());
                        vv
                    }
                    None => load_with_conn(tx, key, peer_id)?.version_vector(),
                };
                tx.execute(
                    "UPDATE crdt_docs SET version_vector = ?2, updated_at = unixepoch()
                     WHERE doc_uuid = ?1",
                    params![key, merged_vv.encode()],
                )?;
            }

            let local_pending = document.export_pending_updates()?;
            match (existing_pending.is_some(), local_pending.as_deref()) {
                (false, None) => {}
                (false, Some(pending_bytes)) => {
                    tx.execute(
                        "UPDATE crdt_docs SET pending_updates = ?2, updated_at = unixepoch()
                         WHERE doc_uuid = ?1",
                        params![key, pending_bytes],
                    )?;
                }
                (true, local_opt) => {
                    let merged = load_with_conn(tx, key, peer_id)?;
                    if let Some(bytes) = local_opt {
                        merged.apply_updates(bytes)?;
                    }
                    let resolved_pending = merged.export_pending_updates()?;
                    tx.execute(
                        "UPDATE crdt_docs SET pending_updates = ?2, updated_at = unixepoch()
                         WHERE doc_uuid = ?1",
                        params![key, resolved_pending.as_deref()],
                    )?;
                }
            }

            let (count, total_bytes): (i64, i64) = tx.query_row(
                "SELECT COUNT(*), COALESCE(SUM(LENGTH(payload)), 0)
                 FROM crdt_deltas WHERE doc_uuid = ?1",
                params![key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if (count as usize >= AUTO_COMPACT_DELTA_COUNT
                || total_bytes as usize >= AUTO_COMPACT_DELTA_BYTES)
                && compact_with_conn(tx, key, peer_id)?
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
        id: &DocId,
        document: &LoroDocument,
    ) -> Result<bool> {
        let key = id.as_str();
        let created = self.write_tx(|tx| insert_snapshot(tx, key, document, true))?;
        if created {
            document.set_journal(0, true);
        }
        Ok(created)
    }

    pub fn has_state(&self, id: &DocId) -> Result<bool> {
        let key = id.as_str();
        let conn = self.lock()?;
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM crdt_docs WHERE doc_uuid = ?1)
                 OR EXISTS(SELECT 1 FROM crdt_deltas WHERE doc_uuid = ?1)",
            params![key],
            |row| row.get(0),
        )?)
    }

    pub fn has_pending_updates(&self, id: &DocId) -> Result<bool> {
        let conn = self.lock()?;
        Ok(conn
            .query_row(
                "SELECT pending_updates IS NOT NULL FROM crdt_docs WHERE doc_uuid = ?1",
                params![id.as_str()],
                |row| row.get::<_, bool>(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    /// List all `doc_uuid` rows in `crdt_docs` excluding the reserved `__manifest__`.
    #[cfg(test)]
    pub fn list_doc_ids(&self) -> Result<Vec<DocId>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT doc_uuid FROM crdt_docs WHERE doc_uuid != ?1 ORDER BY doc_uuid",
        )?;
        let rows = stmt.query_map(params![DocId::MANIFEST], |row| row.get::<_, String>(0))?;
        Ok(rows
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .map(DocId::new)
            .collect())
    }

    pub fn version_vector(&self, id: &DocId) -> Result<Option<loro::VersionVector>> {
        let key = id.as_str();
        let conn = self.lock()?;
        let row: Option<Option<Vec<u8>>> = conn
            .query_row(
                "SELECT version_vector FROM crdt_docs WHERE doc_uuid = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;
        match row {
            Some(Some(bytes)) => Ok(Some(loro::VersionVector::decode(&bytes)?)),
            Some(None) => {
                let vv = load_with_conn(&conn, key, self.peer_id)?.version_vector();
                let _ = conn.execute(
                    "UPDATE crdt_docs SET version_vector = ?2 WHERE doc_uuid = ?1",
                    params![key, vv.encode()],
                );
                Ok(Some(vv))
            }
            None => {
                let has_deltas: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM crdt_deltas WHERE doc_uuid = ?1)",
                    params![key],
                    |row| row.get(0),
                )?;
                if !has_deltas {
                    return Ok(None);
                }
                Ok(Some(load_with_conn(&conn, key, self.peer_id)?.version_vector()))
            }
        }
    }

    /// Fetch pending-update flags and cached version vectors for all non-manifest documents in one query.
    pub(crate) fn all_doc_states(&self) -> Result<HashMap<DocId, StoredDocState>> {
        let conn = self.lock()?;
        let mut out = HashMap::new();
        let mut missing_vv = Vec::new();
        {
            let mut stmt = conn.prepare(
                "SELECT doc_uuid, pending_updates IS NOT NULL, version_vector
                 FROM crdt_docs WHERE doc_uuid != ?1",
            )?;
            let mut rows = stmt.query(params![DocId::MANIFEST])?;
            while let Some(row) = rows.next()? {
                let key: String = row.get(0)?;
                let has_pending: bool = row.get(1)?;
                let vv_bytes: Option<Vec<u8>> = row.get(2)?;
                match vv_bytes.and_then(|bytes| loro::VersionVector::decode(&bytes).ok()) {
                    Some(version_vector) => {
                        out.insert(
                            DocId::new(key),
                            StoredDocState {
                                has_pending,
                                version_vector,
                            },
                        );
                    }
                    None => missing_vv.push((key, has_pending)),
                }
            }
        }

        for (key, has_pending) in missing_vv {
            let version_vector = load_with_conn(&conn, &key, self.peer_id)?.version_vector();
            let _ = conn.execute(
                "UPDATE crdt_docs SET version_vector = ?2 WHERE doc_uuid = ?1",
                params![&key, version_vector.encode()],
            );
            out.insert(
                DocId::new(key),
                StoredDocState {
                    has_pending,
                    version_vector,
                },
            );
        }

        let delta_keys = {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT doc_uuid FROM crdt_deltas WHERE doc_uuid != ?1",
            )?;
            let rows = stmt.query_map(params![DocId::MANIFEST], |row| row.get::<_, String>(0))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        for key in delta_keys {
            let doc_id = DocId::new(key.clone());
            if out.contains_key(&doc_id) {
                continue;
            }
            let version_vector = load_with_conn(&conn, &key, self.peer_id)?.version_vector();
            out.insert(
                doc_id,
                StoredDocState {
                    has_pending: false,
                    version_vector,
                },
            );
        }

        Ok(out)
    }

    /// Fold all visible deltas for `id` into a fresh snapshot atomically.
    pub fn compact(&self, id: &DocId) -> Result<bool> {
        let key = id.as_str();
        let peer_id = self.peer_id;
        self.write_tx(|tx| compact_with_conn(tx, key, peer_id))
    }

    pub fn compact_all(&self) -> Result<usize> {
        let keys = {
            let conn = self.lock()?;
            query_strings(&conn, "SELECT DISTINCT doc_uuid FROM crdt_deltas")?
        };
        let mut compacted = 0;
        for key in keys {
            if self.compact(&DocId::new(key))? {
                compacted += 1;
            }
        }
        Ok(compacted)
    }

    /// Hard-remove a document's snapshot and deltas (normal deletes use manifest tombstones).
    #[allow(dead_code)]
    pub fn remove(&self, id: &DocId) -> Result<()> {
        let key = id.as_str();
        self.write_tx(|tx| {
            tx.execute("DELETE FROM crdt_deltas WHERE doc_uuid = ?1", params![key])?;
            tx.execute("DELETE FROM crdt_docs WHERE doc_uuid = ?1", params![key])?;
            Ok(())
        })
    }

    pub fn checkpoint(&self) -> Result<()> {
        let conn = self.lock()?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(())
    }

    pub(crate) fn audit(&self, manifest: &ProjectManifest, root: &Path) -> Result<StorageAudit> {
        let conn = self.lock()?;
        let mut out = StorageAudit::default();

        let doc_ids = query_strings(&conn, "SELECT doc_uuid FROM crdt_docs ORDER BY doc_uuid")?;
        let all_rows: HashSet<String> = doc_ids.iter().cloned().collect();

        let entries = manifest.markdown_entries();
        let manifest_ids: HashSet<String> = entries
            .iter()
            .map(|entry| entry.doc_id.as_str().to_string())
            .collect();

        for id in &doc_ids {
            if id == DocId::MANIFEST {
                continue;
            }
            if !manifest_ids.contains(id) {
                out.orphaned_crdt_docs.push(id.clone());
            }
        }

        let doc_states = {
            let mut stmt = conn.prepare(
                "SELECT doc_uuid, version_vector FROM crdt_docs WHERE doc_uuid != ?1",
            )?;
            let mut rows = stmt.query(params![DocId::MANIFEST])?;
            let mut map = HashMap::new();
            let mut missing = Vec::new();
            while let Some(row) = rows.next()? {
                let key: String = row.get(0)?;
                let vv_bytes: Option<Vec<u8>> = row.get(1)?;
                match vv_bytes.and_then(|bytes| loro::VersionVector::decode(&bytes).ok()) {
                    Some(vv) => {
                        map.insert(key, vv);
                    }
                    None => missing.push(key),
                }
            }
            drop(rows);
            drop(stmt);
            for key in missing {
                let vv = load_with_conn(&conn, &key, self.peer_id)?.version_vector();
                let _ = conn.execute(
                    "UPDATE crdt_docs SET version_vector = ?2 WHERE doc_uuid = ?1",
                    params![&key, vv.encode()],
                );
                map.insert(key, vv);
            }
            map
        };

        for entry in entries {
            let vv = match doc_states.get(entry.doc_id.as_str()) {
                Some(vv) => vv.clone(),
                None => load_with_conn(&conn, entry.doc_id.as_str(), self.peer_id)?.version_vector(),
            };
            if !is_markdown_deleted(&entry, &vv) && !entry.path.to_fs_path(root).exists() {
                out.orphaned_crdt_docs.push(entry.path.to_string());
            }
        }

        for id in query_strings(
            &conn,
            "SELECT DISTINCT doc_uuid FROM crdt_deltas ORDER BY doc_uuid",
        )? {
            if !all_rows.contains(&id) {
                out.orphaned_deltas.push(id);
            }
        }

        out.orphaned_crdt_docs.sort();
        out.orphaned_deltas.sort();
        Ok(out)
    }
}

fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;

         CREATE TABLE IF NOT EXISTS crdt_docs (
             doc_uuid        TEXT PRIMARY KEY,
             snapshot        BLOB NOT NULL,
             pending_updates BLOB,
             version_vector  BLOB,
             updated_at      INTEGER NOT NULL DEFAULT (unixepoch())
         );

         CREATE TABLE IF NOT EXISTS crdt_deltas (
             id              INTEGER PRIMARY KEY AUTOINCREMENT,
             doc_uuid        TEXT NOT NULL,
             payload         BLOB NOT NULL,
             created_at      INTEGER NOT NULL DEFAULT (unixepoch())
         );
         CREATE INDEX IF NOT EXISTS idx_crdt_deltas_doc ON crdt_deltas(doc_uuid, id);",
    )?;
    let has_vv_col: bool = {
        let mut stmt = conn.prepare("PRAGMA table_info(crdt_docs)")?;
        let cols = stmt.query_map([], |row| row.get::<_, String>(1))?;
        let mut found = false;
        for col in cols {
            if col? == "version_vector" {
                found = true;
                break;
            }
        }
        found
    };
    if !has_vv_col {
        conn.execute_batch("ALTER TABLE crdt_docs ADD COLUMN version_vector BLOB;")?;
    }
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
    let version_vector = document.version_vector().encode();
    let verb = if or_ignore {
        "INSERT OR IGNORE"
    } else {
        "INSERT"
    };
    let changed = tx.execute(
        &format!(
            "{verb} INTO crdt_docs (doc_uuid, snapshot, pending_updates, version_vector, updated_at)
             VALUES (?1, ?2, ?3, ?4, unixepoch())"
        ),
        params![key, snapshot, pending, version_vector],
    )?;
    Ok(changed == 1)
}

fn compact_with_conn(
    tx: &rusqlite::Transaction<'_>,
    key: &str,
    peer_id: Option<u64>,
) -> Result<bool> {
    let document = load_with_conn(tx, key, peer_id)?;
    let (max_id, _) = document.journal_snapshot();
    if max_id == 0 {
        return Ok(false);
    }
    let snapshot = document.export_snapshot()?;
    let pending = document.export_pending_updates()?;
    let version_vector = document.version_vector().encode();
    tx.execute(
        "INSERT OR REPLACE INTO crdt_docs (doc_uuid, snapshot, pending_updates, version_vector, updated_at)
         VALUES (?1, ?2, ?3, ?4, unixepoch())",
        params![key, snapshot, pending, version_vector],
    )?;
    tx.execute(
        "DELETE FROM crdt_deltas WHERE doc_uuid = ?1 AND id <= ?2",
        params![key, max_id],
    )?;
    Ok(true)
}

fn query_strings(conn: &Connection, sql: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

fn load_with_conn(conn: &Connection, key: &str, peer_id: Option<u64>) -> Result<LoroDocument> {
    let row: Option<(Vec<u8>, Option<Vec<u8>>)> = conn
        .query_row(
            "SELECT snapshot, pending_updates FROM crdt_docs WHERE doc_uuid = ?1",
            params![key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;

    let document = match row {
        Some((snapshot, pending)) => {
            let doc = LoroDocument::import_with_peer_id(&snapshot, peer_id)?;
            if let Some(pending_bytes) = pending {
                doc.apply_updates(&pending_bytes)?;
            }
            doc
        }
        None => LoroDocument::new_with_peer_id(peer_id),
    };

    let mut stmt =
        conn.prepare("SELECT id, payload FROM crdt_deltas WHERE doc_uuid = ?1 ORDER BY id ASC")?;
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
    use crate::types::{BlockKind, DocId, PropertyValue};

    #[test]
    fn concurrent_save_preserves_other_process_pending_updates() {
        let dir = tempfile::tempdir().unwrap();
        let store = LoroStore::open(dir.path()).unwrap();
        let doc = DocId::generate();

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
    fn has_pending_updates_and_list_doc_ids_excludes_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let store = LoroStore::open(dir.path()).unwrap();
        let id_b = DocId::new("bbbbbbbb12345678");
        let id_a = DocId::new("aaaaaaaa12345678");
        let manifest_id = DocId::manifest();

        assert!(!store.has_pending_updates(&id_a).unwrap());
        assert_eq!(store.version_vector(&id_a).unwrap(), None);
        assert!(store.list_doc_ids().unwrap().is_empty());

        let doc_a = LoroDocument::new();
        doc_a.append_block(BlockKind::Paragraph, "a").unwrap();
        store.save(&id_a, &doc_a).unwrap();

        let doc_b = LoroDocument::new();
        doc_b.append_block(BlockKind::Paragraph, "b").unwrap();
        store.save(&id_b, &doc_b).unwrap();

        store.save(&manifest_id, &LoroDocument::new()).unwrap();

        assert_eq!(store.list_doc_ids().unwrap(), vec![id_a.clone(), id_b.clone()]);
        assert!(!store.has_pending_updates(&id_a).unwrap());
        assert!(store.version_vector(&id_a).unwrap().is_some());

        // Add an out-of-order delta to id_a to populate pending_updates.
        let vv0 = doc_a.version_vector();
        doc_a.set_block_text_at(0, "step 1").unwrap();
        let vv1 = doc_a.version_vector();
        doc_a.set_block_text_at(0, "step 2").unwrap();
        let delta_2 = doc_a.export_updates(&vv1).unwrap();
        let _ = vv0;

        let receiver = store.load(&id_a).unwrap();
        receiver.apply_updates(&delta_2).unwrap();
        store.save(&id_a, &receiver).unwrap();

        assert!(store.has_pending_updates(&id_a).unwrap());
        assert!(!store.has_pending_updates(&id_b).unwrap());
    }

    #[test]
    fn legacy_crdt_docs_table_migrates_and_backfills_version_vector() {
        let dir = tempfile::tempdir().unwrap();
        let hirn_dir = dir.path().join(".hirn");
        std::fs::create_dir_all(&hirn_dir).unwrap();
        let db_path = hirn_dir.join("crdt.db");
        let doc_id = DocId::generate();
        let doc = LoroDocument::new();
        doc.append_block(BlockKind::Paragraph, "legacy content")
            .unwrap();
        let expected_vv = doc.version_vector();
        let snapshot = doc.export_snapshot().unwrap();

        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE crdt_docs (
                     doc_uuid        TEXT PRIMARY KEY,
                     snapshot        BLOB NOT NULL,
                     pending_updates BLOB,
                     updated_at      INTEGER NOT NULL DEFAULT (unixepoch())
                 );
                 CREATE TABLE crdt_deltas (
                     id              INTEGER PRIMARY KEY AUTOINCREMENT,
                     doc_uuid        TEXT NOT NULL,
                     payload         BLOB NOT NULL,
                     created_at      INTEGER NOT NULL DEFAULT (unixepoch())
                 );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO crdt_docs (doc_uuid, snapshot, pending_updates)
                 VALUES (?1, ?2, NULL)",
                rusqlite::params![doc_id.as_str(), snapshot],
            )
            .unwrap();
        }

        let store = LoroStore::open(dir.path()).unwrap();
        let vv = store.version_vector(&doc_id).unwrap().unwrap();
        assert_eq!(vv, expected_vv);

        // Verify backfill persisted in crdt_docs.version_vector.
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let cached: Option<Vec<u8>> = conn
            .query_row(
                "SELECT version_vector FROM crdt_docs WHERE doc_uuid = ?1",
                rusqlite::params![doc_id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cached.unwrap(), expected_vv.encode());
    }

    #[test]
    fn concurrent_saves_preserve_merged_version_vector() {
        let dir = tempfile::tempdir().unwrap();
        let store = LoroStore::open(dir.path()).unwrap();
        let doc_id = DocId::generate();

        let base = LoroDocument::new_with_peer_id(Some(1));
        base.append_block(BlockKind::Paragraph, "base").unwrap();
        store.save(&doc_id, &base).unwrap();

        let handle_a = store.load(&doc_id).unwrap();
        let handle_b = LoroDocument::import_with_peer_id(&base.export_snapshot().unwrap(), Some(2))
            .unwrap();
        handle_a
            .set_property("a", &PropertyValue::String("one".into()))
            .unwrap();
        handle_b
            .set_property("b", &PropertyValue::String("two".into()))
            .unwrap();

        store.save(&doc_id, &handle_a).unwrap();
        store.save(&doc_id, &handle_b).unwrap();

        let mut expected = handle_a.version_vector();
        expected.merge(&handle_b.version_vector());
        assert_eq!(store.version_vector(&doc_id).unwrap(), Some(expected));
    }
}
