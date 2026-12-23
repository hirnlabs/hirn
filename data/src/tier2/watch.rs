//! Filesystem watcher: debounced external Markdown edits with echo suppression.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use notify::{Event, EventKind, RecursiveMode, Watcher as NotifyWatcher};

use crate::error::{Error, Result};
use crate::types::DocPath;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEvent {
    pub path: DocPath,
    pub kind: FileEventKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileEventKind {
    Created,
    Modified,
    Removed,
}

pub const DEBOUNCE: Duration = Duration::from_millis(300);

/// Tracks `(path, content hash)` pairs written by this process so its own
/// write-backs are ignored when echoed by the filesystem watcher.
#[derive(Debug, Clone, Default)]
pub struct EchoGuard {
    expected: Arc<Mutex<HashSet<(PathBuf, blake3::Hash)>>>,
}

impl EchoGuard {
    fn key(path: &Path, contents: &str) -> (PathBuf, blake3::Hash) {
        (path.to_path_buf(), blake3::hash(contents.as_bytes()))
    }

    pub fn expect(&self, path: &Path, contents: &str) {
        if let Ok(mut guard) = self.expected.lock() {
            guard.insert(Self::key(path, contents));
        }
    }

    pub fn consume_echo(&self, path: &Path, contents: &str) -> bool {
        self.expected
            .lock()
            .is_ok_and(|mut guard| guard.remove(&Self::key(path, contents)))
    }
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
        let (sender, receiver) = std::sync::mpsc::channel::<(PathBuf, FileEventKind)>();
        let mut inner = notify::recommended_watcher(move |result: notify::Result<Event>| {
            let Ok(event) = result else {
                return;
            };
            let kind = match event.kind {
                EventKind::Create(_) => FileEventKind::Created,
                EventKind::Remove(_) => FileEventKind::Removed,
                EventKind::Modify(_) => FileEventKind::Modified,
                _ => return,
            };
            for path in event.paths {
                if !is_markdown(&path) || is_ignored(&base, &path) {
                    continue;
                }
                if let Ok(relative) = path.strip_prefix(&base) {
                    let _ = sender.send((relative.to_path_buf(), kind));
                }
            }
        })
        .map_err(|e| Error::Invalid(format!("watcher unavailable for {}: {e}", root.display())))?;
        inner
            .watch(&root, RecursiveMode::Recursive)
            .map_err(|e| Error::Invalid(format!("cannot watch {}: {e}", root.display())))?;

        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let worker = std::thread::spawn(move || {
            let mut pending: BTreeMap<PathBuf, FileEvent> = BTreeMap::new();
            loop {
                if worker_stop.load(Ordering::Relaxed) {
                    break;
                }
                match receiver.recv_timeout(debounce) {
                    Ok((relative, kind)) => {
                        pending
                            .entry(relative.clone())
                            .and_modify(|event| event.kind = merge_kinds(event.kind, kind))
                            .or_insert_with(|| FileEvent {
                                path: DocPath::new(relative),
                                kind,
                            });
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        for (_, event) in std::mem::take(&mut pending) {
                            on_event(event);
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            for (_, event) in pending {
                on_event(event);
            }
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

fn merge_kinds(previous: FileEventKind, next: FileEventKind) -> FileEventKind {
    match (previous, next) {
        (_, FileEventKind::Removed) => FileEventKind::Removed,
        (FileEventKind::Removed, FileEventKind::Created) => FileEventKind::Modified,
        (FileEventKind::Created, FileEventKind::Modified) => FileEventKind::Created,
        (_, next) => next,
    }
}

fn is_markdown(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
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
