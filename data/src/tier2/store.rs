//! Persistence of Loro documents at `<project>/.hirn/docs/<path>.loro`.
//!
//! Only documents that are opened, subscribed or changed have state here.
//! Bulk indexing parses Markdown without creating a snapshot.
//!
//! Deltas append as uniquely named files next to the snapshot. `watch`
//! periodically folds them into a fresh snapshot. Compaction is never implicit
//! in a mutation: two processes would otherwise race to overwrite snapshots.
//!
//! The journal is deliberately lock-free across processes. Every save appends
//! a uniquely named delta, and only the deltas a process actually folded into
//! its snapshot are removed during compaction. A delta written concurrently by
//! another process therefore survives, replays idempotently on the next load,
//! and merges through Loro.

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::types::{DocPath, ProjectLayout};

use super::doc::LoroDocument;

/// Loads and saves per-document Loro state.
pub struct LoroStore {
    layout: ProjectLayout,
}

impl LoroStore {
    /// Wrap a project root.
    pub fn new(root: impl AsRef<Path>) -> Self {
        Self {
            layout: ProjectLayout::new(root.as_ref().to_path_buf()),
        }
    }

    /// The project layout this store writes into.
    pub fn layout(&self) -> &ProjectLayout {
        &self.layout
    }

    /// Where a document's snapshot lives.
    pub fn path_for(&self, doc: &DocPath) -> PathBuf {
        self.layout.loro_path(doc)
    }

    /// Load a document, replaying any appended delta files.
    ///
    /// A missing snapshot yields an empty document; the caller decides whether
    /// that means "not yet projected" or "deleted".
    pub fn load(&self, doc: &DocPath) -> Result<LoroDocument> {
        let path = self.path_for(doc);
        let document = if path.exists() {
            let bytes = std::fs::read(&path).map_err(|e| Error::io(&path, e))?;
            LoroDocument::import(&bytes)?
        } else {
            LoroDocument::new()
        };
        let mut folded = Vec::new();
        for delta in self.delta_paths(doc)? {
            let bytes = std::fs::read(&delta).map_err(|e| Error::io(&delta, e))?;
            document.apply_updates(&bytes)?;
            folded.push(delta);
        }
        document.set_loaded_deltas(folded);
        // Everything just replayed is already on disk; a later save should not
        // append those operations again.
        document.mark_saved();
        Ok(document)
    }

    /// Persist a document.
    ///
    /// A document with no snapshot gets one; otherwise every save appends an
    /// incremental delta. Compaction is maintenance work (`watch`) rather than
    /// an implicit side effect of a mutation, so two processes never race to
    /// overwrite each other's snapshot.
    pub fn save(&self, doc: &DocPath, document: &LoroDocument) -> Result<()> {
        let path = self.path_for(doc);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }

        if !path.exists() {
            let bytes = document.export_snapshot()?;
            let folded = document.loaded_deltas();
            write_atomic(&path, &bytes)?;
            // Only remove deltas this process actually replayed into the
            // snapshot. A concurrent writer's delta was never in `folded`, so
            // it survives and merges on the next load.
            for delta in folded {
                match std::fs::remove_file(&delta) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(Error::io(&delta, error)),
                }
            }
            document.clear_loaded_deltas();
            document.mark_saved();
            return Ok(());
        }

        // Append only operations added since the snapshot or the last delta.
        // Re-exporting the snapshot history from a fresh process can create
        // duplicate list elements when two processes merge.
        let base = document.saved_version();
        if document.version_vector() == base {
            return Ok(());
        }
        let delta_path = self.new_delta_path(doc);
        let bytes = document.export_updates(&base)?;
        write_atomic(&delta_path, &bytes)?;
        document.remember_loaded_delta(delta_path);
        document.mark_saved();
        Ok(())
    }

    /// Create the first snapshot only if no process has created one yet.
    ///
    /// Two CLI processes can open the same cold document at the same time. A
    /// hard link publishes one fully written snapshot; the loser reloads it
    /// instead of writing an independent history.
    pub fn create_snapshot_if_absent(
        &self,
        doc: &DocPath,
        document: &LoroDocument,
    ) -> Result<bool> {
        use std::io::ErrorKind;

        let path = self.path_for(doc);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }
        // Publish a fully written file with a hard link, which fails atomically
        // if another process already created the snapshot. A direct `create_new`
        // would expose a partially written snapshot to a concurrent reader.
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "document.loro".to_string());
        let tmp = path.with_file_name(format!(".{name}.{}.tmp", nanoid::nanoid!(8)));
        let bytes = document.export_snapshot()?;
        write_atomic(&tmp, &bytes)?;
        let created = match std::fs::hard_link(&tmp, &path) {
            Ok(()) => true,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => false,
            Err(error) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(Error::io(&path, error));
            }
        };
        let _ = std::fs::remove_file(&tmp);
        if created {
            document.clear_loaded_deltas();
            document.mark_saved();
        }
        Ok(created)
    }

    /// True when a snapshot or delta journal exists for the document.
    ///
    /// Bulk indexing uses this to decide whether a file already has CRDT
    /// state. Untouched Markdown is derived directly and never gets a `.loro`.
    pub fn has_state(&self, doc: &DocPath) -> Result<bool> {
        Ok(self.path_for(doc).exists() || !self.delta_paths(doc)?.is_empty())
    }

    /// True when a document has delta files waiting to be folded.
    pub fn needs_compaction(&self, doc: &DocPath) -> Result<bool> {
        Ok(!self.delta_paths(doc)?.is_empty())
    }

    /// Fold all deltas this process can see into a fresh snapshot.
    ///
    /// Returns false when there was nothing to compact. Deltas appended by a
    /// concurrent writer after [`Self::load`] are not in `loaded_deltas`, so
    /// they survive and replay on the next load.
    pub fn compact(&self, doc: &DocPath) -> Result<bool> {
        let document = self.load(doc)?;
        let folded = document.loaded_deltas();
        if folded.is_empty() {
            return Ok(false);
        }
        let path = self.path_for(doc);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }
        let bytes = document.export_snapshot()?;
        write_atomic(&path, &bytes)?;
        for delta in folded {
            match std::fs::remove_file(&delta) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(Error::io(&delta, error)),
            }
        }
        document.clear_loaded_deltas();
        document.mark_saved();
        Ok(true)
    }

    /// Delete a document's snapshot and deltas.
    pub fn remove(&self, doc: &DocPath) -> Result<()> {
        let path = self.path_for(doc);
        if path.exists() {
            std::fs::remove_file(&path).map_err(|e| Error::io(&path, e))?;
        }
        for delta in self.delta_paths(doc)? {
            let _ = std::fs::remove_file(delta);
        }
        Ok(())
    }

    /// Move a document's snapshot and deltas to a new document path.
    pub fn move_document(&self, from: &DocPath, to: &DocPath) -> Result<()> {
        let from_base = self.path_for(from);
        let to_base = self.path_for(to);
        if let Some(parent) = to_base.parent() {
            std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }
        if from_base.exists() {
            std::fs::rename(&from_base, &to_base).map_err(|e| Error::io(&from_base, e))?;
        }
        let folded = self.delta_paths(from)?;
        for delta in folded {
            let suffix = delta
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| {
                    name.strip_prefix(
                        from_base
                            .file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or_default(),
                    )
                })
                .unwrap_or("");
            let target = PathBuf::from(format!("{}{}", to_base.to_string_lossy(), suffix));
            std::fs::rename(&delta, &target).map_err(|e| Error::io(&delta, e))?;
        }
        Ok(())
    }

    fn new_delta_path(&self, doc: &DocPath) -> PathBuf {
        let base = self.path_for(doc);
        let mut counter = 0usize;
        loop {
            let candidate =
                base.with_extension(format!("loro.{counter}.{}.delta", nanoid::nanoid!(8)));
            // `create_new` at write time is the real guard; this keeps the
            // common case from even attempting a collision.
            if !candidate.exists() {
                return candidate;
            }
            counter += 1;
        }
    }

    fn delta_paths(&self, doc: &DocPath) -> Result<Vec<PathBuf>> {
        let base = self.path_for(doc);
        let Some(parent) = base.parent() else {
            return Ok(Vec::new());
        };
        if !parent.exists() {
            return Ok(Vec::new());
        }
        let prefix = base
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let mut deltas = Vec::new();
        for entry in std::fs::read_dir(parent).map_err(|e| Error::io(parent, e))? {
            let entry = entry.map_err(|e| Error::io(parent, e))?;
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with(&prefix) && name.ends_with(".delta") {
                deltas.push(entry.path());
            }
        }
        deltas.sort_by_key(|path| delta_sequence(path));
        Ok(deltas)
    }
}

/// Sequence number embedded in a `*.loro.<n>.<id>.delta` filename.
fn delta_sequence(path: &Path) -> usize {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| {
            name.strip_suffix(".delta")?
                .rsplit('.')
                .nth(1)?
                .parse()
                .ok()
        })
        .unwrap_or(0)
}

/// Write bytes to `path` through a uniquely named temporary file, fsync and
/// rename. Unique names make concurrent writers safe: no two processes share a
/// temporary path.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "hirn".to_string());
    let tmp = parent.join(format!(".{name}.{}.tmp", nanoid::nanoid!(8)));
    {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)
            .map_err(|e| Error::io(&tmp, e))?;
        file.write_all(bytes).map_err(|e| Error::io(&tmp, e))?;
        file.sync_all().map_err(|e| Error::io(&tmp, e))?;
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        Error::io(path, e)
    })?;
    Ok(())
}
