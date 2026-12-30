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

#[test]
fn schema_toml_edits_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    let (_watcher, receiver) = start_watcher(dir.path());
    write_file(dir.path(), "notes/schema.toml", "required = [\"title\"]\n");

    let event = receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("a change to schema.toml is reported");
    assert_eq!(event.path.as_str(), "notes/schema.toml");
    assert!(matches!(
        event.kind,
        FileEventKind::Created | FileEventKind::Modified
    ));
    assert_eq!(event.from, None);
}

#[test]
fn renaming_markdown_file_emits_renamed_event() {
    let dir = tempfile::tempdir().unwrap();
    let (_watcher, receiver) = start_watcher(dir.path());
    write_file(dir.path(), "old.md", "# unique rename payload\n");

    let initial = receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("initial creation event is reported");
    assert_eq!(initial.path.as_str(), "old.md");
    while receiver.recv_timeout(Duration::from_millis(400)).is_ok() {}

    std::fs::rename(dir.path().join("old.md"), dir.path().join("new.md")).unwrap();

    let event = receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("renaming a Markdown file emits a Renamed event");
    assert_eq!(event.kind, FileEventKind::Renamed);
    assert_eq!(event.path.as_str(), "new.md");
    assert_eq!(event.from.as_ref().map(|p| p.as_str()), Some("old.md"));
}

#[test]
fn moving_markdown_file_out_emits_removed_event() {
    let sandbox = tempfile::tempdir().unwrap();
    let inside = sandbox.path().join("inside");
    let outside = sandbox.path().join("outside");
    std::fs::create_dir_all(&inside).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    let (_watcher, receiver) = start_watcher(&inside);
    write_file(&inside, "away.md", "# leaving the project\n");

    let initial = receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("initial creation event is reported");
    assert_eq!(initial.path.as_str(), "away.md");
    while receiver.recv_timeout(Duration::from_millis(400)).is_ok() {}

    std::fs::rename(inside.join("away.md"), outside.join("away.md")).unwrap();

    let event = receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("moving a Markdown file outside the root emits Removed");
    assert_eq!(event.kind, FileEventKind::Removed);
    assert_eq!(event.path.as_str(), "away.md");
    assert_eq!(event.from, None);
}

#[test]
fn echo_guard_suppresses_expected_removals_and_renames() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "drop.md", "Delete me.\n");
    write_file(dir.path(), "keep.md", "Delete externally.\n");
    write_file(dir.path(), "old.md", "Rename me.\n");

    let mut backend = hirn_data::DataBackend::open(dir.path()).unwrap();
    let (sender, receiver) = mpsc::channel();
    backend
        .start_watching_with_debounce(Duration::from_millis(50), move |ev| {
            let _ = sender.send(ev);
        })
        .unwrap();
    std::thread::sleep(Duration::from_millis(250));

    // Delete `drop.md` under echo guard (via a remote tombstone).
    backend.import_project().unwrap();
    let drop_path = hirn_data::DocPath::new("drop.md");
    let old_path = hirn_data::DocPath::new("old.md");
    let new_path = hirn_data::DocPath::new("new.md");
    let drop_id = backend.doc_id_for(&drop_path).unwrap().unwrap();
    let old_id = backend.doc_id_for(&old_path).unwrap().unwrap();

    // Mutate a second replica's manifest to tombstone drop.md and rename old.md -> new.md.
    let replica = tempfile::tempdir().unwrap();
    let mut remote = hirn_data::DataBackend::open(replica.path()).unwrap();
    let snap = backend.export_manifest_snapshot().unwrap();
    remote.apply_remote_manifest_updates(&snap).unwrap();
    remote.apply_remote_doc_updates(
        &drop_id,
        &backend.export_doc_snapshot(&drop_id).unwrap().unwrap(),
    ).unwrap();
    remote.apply_remote_doc_updates(
        &old_id,
        &backend.export_doc_snapshot(&old_id).unwrap().unwrap(),
    ).unwrap();
    remote.delete(&drop_path).unwrap();
    remote.rename(&old_path, &new_path).unwrap();

    let delta = remote
        .export_manifest_updates(&backend.manifest_version_vector().unwrap())
        .unwrap();
    backend.apply_remote_manifest_updates(&delta).unwrap();

    // Meanwhile delete `keep.md` externally without echo guard — this MUST be reported.
    std::fs::remove_file(dir.path().join("keep.md")).unwrap();

    let mut events = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        if let Ok(ev) = receiver.recv_timeout(Duration::from_millis(100)) {
            events.push(ev);
        } else if events.iter().any(|e| e.path.as_str() == "keep.md") {
            break;
        }
    }
    backend.stop_watching();

    assert!(
        events
            .iter()
            .any(|e| e.path.as_str() == "keep.md" && e.kind == FileEventKind::Removed),
        "expected external delete of keep.md to be reported, got {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| e.path.as_str() == "drop.md" || e.path.as_str() == "old.md" || e.path.as_str() == "new.md"),
        "expected remote delete/rename echoes to be suppressed, got {events:?}"
    );
}
