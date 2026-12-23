//! Watcher debounce and ignore rules.

mod common;

use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use common::write_file;
use hirn_data::{FileEvent, FileEventKind, Watcher};

fn start_watcher(path: &Path) -> (Watcher, mpsc::Receiver<FileEvent>) {
    let (sender, receiver) = mpsc::channel();
    let watcher = Watcher::start(path, move |event: FileEvent| {
        let _ = sender.send(event);
    })
    .unwrap();
    // Give the platform watcher a moment to attach before the first write.
    std::thread::sleep(Duration::from_millis(300));
    (watcher, receiver)
}

#[test]
fn external_markdown_edits_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    let (_watcher, receiver) = start_watcher(dir.path());
    write_file(dir.path(), "note.md", "# hello\n");

    let event = receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("a change to a Markdown file is reported");
    assert_eq!(event.path.as_str(), "note.md");
    assert!(matches!(
        event.kind,
        FileEventKind::Created | FileEventKind::Modified
    ));
}

#[test]
fn relative_root_still_reports_markdown_edits() {
    let cwd = std::env::current_dir().unwrap();
    let dir = tempfile::Builder::new()
        .prefix("hirn-watch-rel-")
        .tempdir_in(&cwd)
        .unwrap();
    let relative = dir.path().strip_prefix(&cwd).unwrap().to_path_buf();
    assert!(!relative.is_absolute());

    let (_watcher, receiver) = start_watcher(&relative);
    write_file(dir.path(), "note.md", "# relative root\n");

    let event = receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("a relative watch root still reports events");
    assert_eq!(event.path.as_str(), "note.md");
}

#[test]
fn non_markdown_and_hidden_paths_are_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let (_watcher, receiver) = start_watcher(dir.path());

    write_file(dir.path(), "notes.json", "{}\n");
    write_file(dir.path(), ".hirn/cache.md", "# hidden\n");

    assert!(receiver.recv_timeout(Duration::from_millis(700)).is_err());
}

#[test]
fn rapid_edits_are_coalesced_into_one_event() {
    let dir = tempfile::tempdir().unwrap();
    let (_watcher, receiver) = start_watcher(dir.path());

    for revision in 0..5 {
        write_file(dir.path(), "burst.md", &format!("# revision {revision}\n"));
        std::thread::sleep(Duration::from_millis(10));
    }

    let first = receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("a debounced event is reported");
    assert_eq!(first.path.as_str(), "burst.md");

    let mut count = 1;
    while let Ok(event) = receiver.recv_timeout(Duration::from_millis(600)) {
        assert_eq!(event.path.as_str(), "burst.md");
        count += 1;
    }
    assert_eq!(count, 1);
}
