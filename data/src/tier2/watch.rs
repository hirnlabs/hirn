//! Filesystem watcher: debounced external Markdown and schema edits with echo suppression.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use notify::event::{ModifyKind, RenameMode};
use notify::{Event, EventKind, RecursiveMode, Watcher as NotifyWatcher};

use crate::error::{Error, Result};
use crate::types::DocPath;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEvent {
    pub path: DocPath,
    pub kind: FileEventKind,
    /// Set to the source path when `kind == FileEventKind::Renamed`.
    pub from: Option<DocPath>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileEventKind {
    Created,
    Modified,
    Removed,
    Renamed,
}

pub const DEBOUNCE: Duration = Duration::from_millis(300);

/// Tracks writes, removals, and renames issued by this process so its own
/// filesystem changes are ignored when echoed by the watcher.
#[derive(Debug, Clone, Default)]
pub struct EchoGuard {
    state: Arc<Mutex<EchoGuardState>>,
}

#[derive(Debug, Default)]
struct EchoGuardState {
    expected: HashMap<DocPath, blake3::Hash>,
    expected_removals: HashSet<DocPath>,
}

impl EchoGuard {
    pub fn expect(&self, doc: &DocPath, bytes: &[u8]) {
        if let Ok(mut guard) = self.state.lock() {
            guard.expected_removals.remove(doc);
            guard.expected.insert(doc.clone(), blake3::hash(bytes));
        }
    }

    pub fn clear(&self, doc: &DocPath) {
        if let Ok(mut guard) = self.state.lock() {
            guard.expected.remove(doc);
        }
    }

    pub fn expect_remove(&self, doc: &DocPath) {
        if let Ok(mut guard) = self.state.lock() {
            guard.expected.remove(doc);
            guard.expected_removals.insert(doc.clone());
        }
    }

    pub fn clear_remove(&self, doc: &DocPath) {
        if let Ok(mut guard) = self.state.lock() {
            guard.expected_removals.remove(doc);
        }
    }

    pub fn consume_echo(&self, doc: &DocPath, bytes: &[u8]) -> bool {
        let hash = blake3::hash(bytes);
        let Ok(mut guard) = self.state.lock() else {
            return false;
        };
        if guard.expected.get(doc) == Some(&hash) {
            guard.expected.remove(doc);
            true
        } else {
            false
        }
    }

    pub fn consume_removal(&self, doc: &DocPath) -> bool {
        let Ok(mut guard) = self.state.lock() else {
            return false;
        };
        guard.expected_removals.remove(doc)
    }

    pub fn consume_rename(&self, from: &DocPath, to: &DocPath, to_bytes: Option<&[u8]>) -> bool {
        let Ok(mut guard) = self.state.lock() else {
            return false;
        };
        if let Some(bytes) = to_bytes {
            let hash = blake3::hash(bytes);
            if guard.expected_removals.contains(from) && guard.expected.get(to) == Some(&hash) {
                guard.expected_removals.remove(from);
                guard.expected.remove(to);
                return true;
            }
        }
        false
    }
}

enum RawWatchMsg {
    Event(PathBuf, FileEventKind),
    RenamePair { from: PathBuf, to: PathBuf },
}

pub struct Watcher {
    root: PathBuf,
    inner: notify::RecommendedWatcher,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Watcher {
    pub fn start(
        root: impl AsRef<Path>,
        on_event: impl Fn(FileEvent) + Send + 'static,
    ) -> Result<Self> {
        Self::start_with_debounce(root, DEBOUNCE, on_event)
    }

    pub fn start_with_debounce(
        root: impl AsRef<Path>,
        debounce: Duration,
        on_event: impl Fn(FileEvent) + Send + 'static,
    ) -> Result<Self> {
        // `notify` emits absolute paths on Windows even for relative roots.
        let root = std::path::absolute(root.as_ref()).map_err(|e| {
            Error::Invalid(format!(
                "cannot resolve watcher root {}: {e}",
                root.as_ref().display()
            ))
        })?;
        let base = root.clone();
        let (sender, receiver) = std::sync::mpsc::channel::<RawWatchMsg>();
        let mut inner = notify::recommended_watcher(move |result: notify::Result<Event>| {
            let Ok(event) = result else {
                return;
            };
            let is_valid = |path: &Path| is_watched_file(path) && !is_ignored(&base, path);
            match event.kind {
                EventKind::Create(_) => {
                    for path in event.paths {
                        if is_valid(&path)
                            && let Ok(relative) = path.strip_prefix(&base)
                        {
                            let _ = sender.send(RawWatchMsg::Event(
                                relative.to_path_buf(),
                                FileEventKind::Created,
                            ));
                        }
                    }
                }
                EventKind::Remove(_) => {
                    for path in event.paths {
                        if is_valid(&path)
                            && let Ok(relative) = path.strip_prefix(&base)
                        {
                            let _ = sender.send(RawWatchMsg::Event(
                                relative.to_path_buf(),
                                FileEventKind::Removed,
                            ));
                        }
                    }
                }
                EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
                    for path in event.paths {
                        if is_valid(&path)
                            && let Ok(relative) = path.strip_prefix(&base)
                        {
                            let _ = sender.send(RawWatchMsg::Event(
                                relative.to_path_buf(),
                                FileEventKind::Removed,
                            ));
                        }
                    }
                }
                EventKind::Modify(ModifyKind::Name(RenameMode::To)) => {
                    for path in event.paths {
                        if is_valid(&path)
                            && let Ok(relative) = path.strip_prefix(&base)
                        {
                            let _ = sender.send(RawWatchMsg::Event(
                                relative.to_path_buf(),
                                FileEventKind::Created,
                            ));
                        }
                    }
                }
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
                    if event.paths.len() == 2 {
                        let from = &event.paths[0];
                        let to = &event.paths[1];
                        let from_rel = is_valid(from)
                            .then(|| from.strip_prefix(&base).ok().map(Path::to_path_buf))
                            .flatten();
                        let to_rel = is_valid(to)
                            .then(|| to.strip_prefix(&base).ok().map(Path::to_path_buf))
                            .flatten();
                        match (from_rel, to_rel) {
                            (Some(from), Some(to)) => {
                                let _ = sender.send(RawWatchMsg::RenamePair { from, to });
                            }
                            (Some(from), None) => {
                                let _ = sender
                                    .send(RawWatchMsg::Event(from, FileEventKind::Removed));
                            }
                            (None, Some(to)) => {
                                let _ = sender.send(RawWatchMsg::Event(to, FileEventKind::Created));
                            }
                            (None, None) => {}
                        }
                    } else {
                        if let Some(from) = event.paths.first()
                            && is_valid(from)
                            && let Ok(relative) = from.strip_prefix(&base)
                        {
                            let _ = sender.send(RawWatchMsg::Event(
                                relative.to_path_buf(),
                                FileEventKind::Removed,
                            ));
                        }
                        if let Some(to) = event.paths.get(1)
                            && is_valid(to)
                            && let Ok(relative) = to.strip_prefix(&base)
                        {
                            let _ = sender.send(RawWatchMsg::Event(
                                relative.to_path_buf(),
                                FileEventKind::Created,
                            ));
                        }
                    }
                }
                EventKind::Modify(ModifyKind::Name(RenameMode::Any)) => {
                    for path in event.paths {
                        if is_valid(&path)
                            && let Ok(relative) = path.strip_prefix(&base)
                        {
                            let kind = if path.exists() {
                                FileEventKind::Created
                            } else {
                                FileEventKind::Removed
                            };
                            let _ = sender.send(RawWatchMsg::Event(relative.to_path_buf(), kind));
                        }
                    }
                }
                EventKind::Modify(_) => {
                    for path in event.paths {
                        if is_valid(&path)
                            && let Ok(relative) = path.strip_prefix(&base)
                        {
                            let _ = sender.send(RawWatchMsg::Event(
                                relative.to_path_buf(),
                                FileEventKind::Modified,
                            ));
                        }
                    }
                }
                _ => {}
            }
        })
        .map_err(|e| Error::Invalid(format!("watcher unavailable for {}: {e}", root.display())))?;
        inner
            .watch(&root, RecursiveMode::Recursive)
            .map_err(|e| Error::Invalid(format!("cannot watch {}: {e}", root.display())))?;

        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let worker_root = root.clone();
        let worker = std::thread::spawn(move || {
            let mut known_hashes = seed_known_hashes(&worker_root);
            let mut pending: BTreeMap<DocPath, FileEventKind> = BTreeMap::new();
            let mut rename_hints: Vec<(DocPath, DocPath)> = Vec::new();
            loop {
                if worker_stop.load(Ordering::Relaxed) {
                    break;
                }
                match receiver.recv_timeout(debounce) {
                    Ok(RawWatchMsg::Event(relative, kind)) => {
                        merge_pending(&mut pending, DocPath::new(relative), kind);
                    }
                    Ok(RawWatchMsg::RenamePair { from, to }) => {
                        let from_doc = DocPath::new(from);
                        let to_doc = DocPath::new(to);
                        rename_hints.push((from_doc.clone(), to_doc.clone()));
                        merge_pending(&mut pending, from_doc, FileEventKind::Removed);
                        merge_pending(&mut pending, to_doc, FileEventKind::Created);
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        flush_batch(
                            &worker_root,
                            &mut pending,
                            &mut rename_hints,
                            &mut known_hashes,
                            &on_event,
                        );
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            flush_batch(
                &worker_root,
                &mut pending,
                &mut rename_hints,
                &mut known_hashes,
                &on_event,
            );
        });

        Ok(Self {
            root,
            inner,
            stop,
            worker: Some(worker),
        })
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.inner.unwatch(&self.root);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop();
    }
}

fn merge_pending(pending: &mut BTreeMap<DocPath, FileEventKind>, doc: DocPath, kind: FileEventKind) {
    pending
        .entry(doc)
        .and_modify(|existing| *existing = merge_kinds(*existing, kind))
        .or_insert(kind);
}

fn flush_batch(
    root: &Path,
    pending: &mut BTreeMap<DocPath, FileEventKind>,
    rename_hints: &mut Vec<(DocPath, DocPath)>,
    known_hashes: &mut HashMap<DocPath, blake3::Hash>,
    on_event: &(impl Fn(FileEvent) + Send),
) {
    if pending.is_empty() {
        rename_hints.clear();
        return;
    }

    let mut batch = std::mem::take(pending);
    let hints = std::mem::take(rename_hints);

    let removed_set: HashSet<DocPath> = batch
        .iter()
        .filter(|&(_, kind)| *kind == FileEventKind::Removed)
        .map(|(doc, _)| doc.clone())
        .collect();
    let created_set: HashSet<DocPath> = batch
        .iter()
        .filter(|&(_, kind)| *kind == FileEventKind::Created)
        .map(|(doc, _)| doc.clone())
        .collect();

    let mut matched_removed: HashSet<DocPath> = HashSet::new();
    let mut matched_created: HashSet<DocPath> = HashSet::new();
    let mut renames: Vec<(DocPath, DocPath)> = Vec::new();

    // 1. Explicit RenameMode::Both hints.
    for (from, to) in hints {
        if from == to {
            continue;
        }
        if removed_set.contains(&from)
            && created_set.contains(&to)
            && !matched_removed.contains(&from)
            && !matched_created.contains(&to)
            && is_schema_path(&from) == is_schema_path(&to)
        {
            matched_removed.insert(from.clone());
            matched_created.insert(to.clone());
            renames.push((from, to));
        }
    }

    // 2. Hash-based pairing for remaining unmatched removed/created events.
    let mut removed_by_key: HashMap<(bool, blake3::Hash), Vec<DocPath>> = HashMap::new();
    for rem in &removed_set {
        if matched_removed.contains(rem) {
            continue;
        }
        if let Some(hash) = known_hashes.get(rem) {
            removed_by_key
                .entry((is_schema_path(rem), *hash))
                .or_default()
                .push(rem.clone());
        }
    }

    let mut created_hashes: HashMap<DocPath, blake3::Hash> = HashMap::new();
    let mut created_by_key: HashMap<(bool, blake3::Hash), Vec<DocPath>> = HashMap::new();
    for cre in &created_set {
        if matched_created.contains(cre) {
            continue;
        }
        if let Some(hash) = hash_file(&cre.to_fs_path(root)) {
            created_hashes.insert(cre.clone(), hash);
            created_by_key
                .entry((is_schema_path(cre), hash))
                .or_default()
                .push(cre.clone());
        }
    }

    let mut hash_renames: Vec<(DocPath, DocPath)> = Vec::new();
    for (key, rem_paths) in removed_by_key {
        if rem_paths.len() != 1 {
            continue;
        }
        let Some(cre_paths) = created_by_key.get(&key) else {
            continue;
        };
        if cre_paths.len() != 1 {
            continue;
        }
        let from = rem_paths[0].clone();
        let to = cre_paths[0].clone();
        if from != to {
            matched_removed.insert(from.clone());
            matched_created.insert(to.clone());
            hash_renames.push((from, to));
        }
    }
    hash_renames.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    renames.extend(hash_renames);

    for (from, to) in &renames {
        batch.remove(from);
        batch.remove(to);
    }

    // 3. Emit renames and update known_hashes.
    for (from, to) in renames {
        let old_hash = known_hashes.remove(&from);
        let new_hash = created_hashes
            .get(&to)
            .copied()
            .or_else(|| hash_file(&to.to_fs_path(root)))
            .or(old_hash);
        if let Some(hash) = new_hash {
            known_hashes.insert(to.clone(), hash);
        }
        on_event(FileEvent {
            path: to,
            kind: FileEventKind::Renamed,
            from: Some(from),
        });
    }

    // 4. Emit remaining events and update known_hashes.
    for (path, kind) in batch {
        match kind {
            FileEventKind::Removed => {
                known_hashes.remove(&path);
            }
            FileEventKind::Created | FileEventKind::Modified => {
                if let Some(hash) = created_hashes
                    .get(&path)
                    .copied()
                    .or_else(|| hash_file(&path.to_fs_path(root)))
                {
                    known_hashes.insert(path.clone(), hash);
                }
            }
            FileEventKind::Renamed => {}
        }
        on_event(FileEvent {
            path,
            kind,
            from: None,
        });
    }
}

fn merge_kinds(previous: FileEventKind, next: FileEventKind) -> FileEventKind {
    match (previous, next) {
        (_, FileEventKind::Removed) => FileEventKind::Removed,
        (FileEventKind::Removed, FileEventKind::Created) => FileEventKind::Modified,
        (FileEventKind::Created, FileEventKind::Modified) => FileEventKind::Created,
        (_, next) => next,
    }
}

fn is_watched_file(path: &Path) -> bool {
    let is_md = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"));
    let is_schema = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("schema.toml"));
    is_md || is_schema
}

fn is_schema_path(doc: &DocPath) -> bool {
    let lower = doc.as_str().to_ascii_lowercase();
    lower == "schema.toml" || lower.ends_with("/schema.toml")
}

fn hash_file(path: &Path) -> Option<blake3::Hash> {
    std::fs::read(path).ok().map(|bytes| blake3::hash(&bytes))
}

fn seed_known_hashes(root: &Path) -> HashMap<DocPath, blake3::Hash> {
    fn walk(root: &Path, dir: &Path, out: &mut HashMap<DocPath, blake3::Hash>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if crate::types::is_ignored_dir(&name) {
                    continue;
                }
                walk(root, &path, out);
            } else if file_type.is_file()
                && is_watched_file(&path)
                && let Ok(rel) = path.strip_prefix(root)
                && let Some(hash) = hash_file(&path)
            {
                out.insert(DocPath::new(rel), hash);
            }
        }
    }

    let mut hashes = HashMap::new();
    walk(root, root, &mut hashes);
    hashes
}

fn is_ignored(root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return true;
    };
    relative.components().any(|component| {
        let name = component.as_os_str().to_string_lossy();
        crate::types::is_ignored_dir(&name)
    })
}
