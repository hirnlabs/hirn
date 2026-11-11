//! Binary-level coverage for the v1 `hirn-data` surface.
//!
//! The tests spawn the real binary against throwaway projects. Keep this file
//! behaviour-oriented: each command gets one small fixture and one assertion
//! about what a user or agent sees.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_hirn-data");

const SCHEMA: &str = r###"
required = ["title"]
required_sections = ["## Notes"]
filename = "{n:02}-{slug}.md"

[properties.title]
type = "string"

[properties.status]
type = "enum"
values = ["todo", "done"]

[properties.tags]
type = "list"

[properties.related]
type = "string"

[properties.priority]
type = "number"
"###;

const FIRST: &str = "---
title: First Note
status: todo
tags:
  - alpha
related: \"[[notes/02-second]]\"
priority: 2
---
# First Note

## Notes

Embedded storage details.

- [] bare checkbox

See [[notes/02-second]] and [second](notes/02-second.md).
";

const SECOND: &str = "---
title: Second Note
status: done
tags: [beta]
related: \"[[notes/01-first]]\"
---
# Second Note

## Notes

Link back [[notes/01-first]].
";

const NESTED: &str = "---
title: Nested Note
status: todo
meta:
  owner: alice
refs:
  - id: 2
    kind: external
---
# Nested Note

## Notes

Nested body only.
";

fn write(root: &Path, relative: &str, contents: &str) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn fixture() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "notes/schema.toml", SCHEMA);
    write(dir.path(), "notes/01-first.md", FIRST);
    write(dir.path(), "notes/02-second.md", SECOND);
    dir
}

fn init(dir: &Path) {
    let output = run(dir, &["init"]);
    assert!(
        output.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .arg("--project")
        .arg(dir)
        .arg("--log-level")
        .arg("error")
        .args(args)
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

fn json(output: &Output) -> Value {
    serde_json::from_str(stdout(output).trim())
        .unwrap_or_else(|error| panic!("stdout was not JSON: {error}\n{}", stdout(output)))
}

fn bytes(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else if path.extension().is_some_and(|ext| ext == "md") {
                out.push((
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    std::fs::read(&path).unwrap(),
                ));
            }
        }
    }
    walk(dir, dir, &mut out);
    out.sort_by(|left, right| left.0.cmp(&right.0));
    out
}

fn loro_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "loro") {
                out.push(path);
            }
        }
    }
    walk(&dir.join(".hirn"), &mut out);
    out
}

#[test]
fn init_is_byte_preserving_and_doctor_is_healthy() {
    let dir = fixture();
    let before = bytes(dir.path());
    init(dir.path());
    assert_eq!(before, bytes(dir.path()), "init rewrote Markdown");
    assert!(dir.path().join(".hirn").is_dir());
    assert!(
        loro_files(dir.path()).is_empty(),
        "init created Loro state for cold documents"
    );

    let doctor = run(dir.path(), &["doctor", "--json"]);
    assert!(
        doctor.status.success(),
        "doctor failed: {}\n{}",
        stdout(&doctor),
        stderr(&doctor)
    );
    let report = json(&doctor);
    assert_eq!(report["healthy"], true);
    assert_eq!(report["freshness"]["fresh"], true);
}

#[test]
fn read_cat_and_missing_files_work_without_hirn() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "plain/readme.md", "hello\nworld\n");

    let read = run(
        dir.path(),
        &["read", "plain/readme.md", "--lines", "2:2", "--json"],
    );
    assert!(read.status.success(), "{}", stderr(&read));
    let value = json(&read);
    assert_eq!(value["path"], "plain/readme.md");
    assert_eq!(value["start"], 2);
    assert_eq!(value["end"], 2);
    assert_eq!(value["lines"][0]["text"], "world");
    assert!(!dir.path().join(".hirn").exists(), "read created .hirn");

    let cat = run(dir.path(), &["cat", "plain/readme.md", "--json"]);
    assert!(cat.status.success(), "{}", stderr(&cat));
    assert_eq!(json(&cat)["content"], "hello\nworld\n");

    let missing = run(dir.path(), &["read", "plain/nope.md"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(stderr(&missing).contains("not found"));
}

#[test]
fn new_strict_placeholder_sequence_and_path_safety() {
    let dir = fixture();
    init(dir.path());

    let strict = run(
        dir.path(),
        &[
            "new",
            "--type",
            "notes",
            "--var",
            "status=todo",
            "--dry-run",
        ],
    );
    assert_eq!(strict.status.code(), Some(1));
    assert!(stderr(&strict).contains("title"));
    assert!(!dir.path().join("notes/03-untitled.md").exists());

    let placeholder = run(
        dir.path(),
        &[
            "new",
            "--type",
            "notes",
            "--title",
            "Third Note",
            "--placeholders",
            "--dry-run",
            "--json",
        ],
    );
    assert!(placeholder.status.success(), "{}", stderr(&placeholder));
    let value = json(&placeholder);
    assert_eq!(value["path"], "notes/03-third-note.md");
    assert!(value["content"].as_str().unwrap().contains("## Notes"));
    assert!(value["content"].as_str().unwrap().contains("TBD"));

    let created = run(
        dir.path(),
        &[
            "new",
            "--type",
            "notes",
            "--title",
            "Third Note",
            "--placeholders",
            "--json",
        ],
    );
    assert!(created.status.success(), "{}", stderr(&created));
    assert_eq!(json(&created)["path"], "notes/03-third-note.md");
    assert!(dir.path().join("notes/03-third-note.md").is_file());

    let escape = run(
        dir.path(),
        &[
            "new",
            "--type",
            "notes",
            "--file",
            "../outside.md",
            "--placeholders",
        ],
    );
    assert_eq!(escape.status.code(), Some(1));
    assert!(!dir.path().join("../outside.md").exists());

    let existing = run(
        dir.path(),
        &[
            "new",
            "--type",
            "notes",
            "--file",
            "notes/01-first.md",
            "--placeholders",
        ],
    );
    assert_eq!(existing.status.code(), Some(1));
    assert!(stderr(&existing).contains("already exists"));
}

#[test]
fn find_selectors_and_summary_match_the_fixture() {
    let dir = fixture();
    write(dir.path(), "notes/03-nested.md", NESTED);
    init(dir.path());

    let text = run(dir.path(), &["find", "Embedded", "--json"]);
    assert!(text.status.success(), "{}", stderr(&text));
    assert_eq!(json(&text)[0]["doc_path"], "notes/01-first.md");

    let boolean = run(dir.path(), &["find", "Embedded OR Link", "--json"]);
    assert!(boolean.status.success(), "{}", stderr(&boolean));
    assert_eq!(json(&boolean).as_array().unwrap().len(), 2);

    let negated = run(dir.path(), &["find", "Link -back", "--json"]);
    assert!(negated.status.success(), "{}", stderr(&negated));
    assert_eq!(json(&negated).as_array().unwrap().len(), 0);

    let property = run(dir.path(), &["find", "--property", "status=todo", "--json"]);
    assert_eq!(json(&property)[0]["doc_path"], "notes/01-first.md");

    let ordering = run(dir.path(), &["find", "--property", "priority>=2", "--json"]);
    assert!(ordering.status.success(), "{}", stderr(&ordering));
    assert_eq!(json(&ordering)[0]["doc_path"], "notes/01-first.md");

    let nested = run(
        dir.path(),
        &["find", "--property", "meta.owner=alice", "--json"],
    );
    assert!(nested.status.success(), "{}", stderr(&nested));
    assert_eq!(json(&nested)[0]["doc_path"], "notes/03-nested.md");

    let list = run(dir.path(), &["find", "--property", "refs.id=2", "--json"]);
    assert!(list.status.success(), "{}", stderr(&list));
    assert_eq!(json(&list)[0]["doc_path"], "notes/03-nested.md");

    let tag = run(dir.path(), &["find", "--tag", "beta", "--json"]);
    assert_eq!(json(&tag)[0]["doc_path"], "notes/02-second.md");

    let glob = run(dir.path(), &["find", "--glob", "notes/01-*", "--json"]);
    assert_eq!(json(&glob).as_array().unwrap().len(), 1);

    let filenames = run(
        dir.path(),
        &[
            "find",
            "--glob",
            "notes/*",
            "--filenames-only",
            "--all",
            "--json",
        ],
    );
    let names = json(&filenames);
    assert_eq!(names.as_array().unwrap().len(), 3);
    assert!(
        names
            .as_array()
            .unwrap()
            .iter()
            .all(|hit| hit["text"].is_null())
    );

    let summary = run(dir.path(), &["summary", "--json"]);
    assert!(summary.status.success(), "{}", stderr(&summary));
    let summary = json(&summary);
    assert_eq!(summary["documents"], 3);
    assert_eq!(summary["files"], 3);
    assert_eq!(summary["types"][0]["name"], "notes");
    assert_eq!(summary["types"][0]["documents"], 3);
    assert_eq!(summary["tags"].as_array().unwrap().len(), 2);
    assert_eq!(summary["links"], 2);
    assert_eq!(summary["freshness"]["fresh"], true);
}

#[test]
fn query_binds_parameters_and_refuses_writes() {
    let dir = fixture();
    init(dir.path());

    let rows = run(
        dir.path(),
        &[
            "query",
            "SELECT title FROM documents WHERE doc_path = :x",
            "--param",
            "x=notes/01-first.md",
            "--json",
        ],
    );
    assert!(rows.status.success(), "{}", stderr(&rows));
    assert_eq!(json(&rows)[0]["title"], "First Note");

    let injection = run(
        dir.path(),
        &[
            "query",
            "SELECT title FROM documents WHERE doc_path = :x",
            "--param",
            "x=notes/01-first.md'; DROP TABLE documents; --",
        ],
    );
    assert!(injection.status.success(), "{}", stderr(&injection));
    let still_there = run(
        dir.path(),
        &["query", "SELECT count(*) AS n FROM documents", "--json"],
    );
    assert_eq!(json(&still_there)[0]["n"], 2);

    let write = run(dir.path(), &["query", "DELETE FROM documents"]);
    assert_eq!(write.status.code(), Some(1));
    assert!(stderr(&write).contains("read-only"));

    let graph = run(
        dir.path(),
        &[
            "query",
            "MATCH (d:Document) RETURN d.path AS path ORDER BY path",
            "--json",
        ],
    );
    assert!(graph.status.success(), "{}", stderr(&graph));

    let csv = run(
        dir.path(),
        &[
            "query",
            "SELECT title FROM documents ORDER BY doc_path",
            "--csv",
        ],
    );
    assert!(csv.status.success(), "{}", stderr(&csv));
    assert!(stdout(&csv).starts_with("title\nFirst Note\nSecond Note"));

    let many = run(
        dir.path(),
        &[
            "query",
            "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 1001) SELECT x FROM n",
            "--json",
        ],
    );
    assert!(many.status.success(), "{}", stderr(&many));
    assert!(stderr(&many).contains("1001 rows"), "{}", stderr(&many));

    let silenced = run(
        dir.path(),
        &[
            "query",
            "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 1001) SELECT x FROM n",
            "--json",
            "--all",
        ],
    );
    assert!(silenced.status.success(), "{}", stderr(&silenced));
    assert!(!stderr(&silenced).contains("1001 rows"));
}

#[test]
fn set_single_applies_and_multi_previews() {
    let dir = fixture();
    init(dir.path());

    let single = run(
        dir.path(),
        &[
            "set",
            "--property",
            "status=done",
            "--glob",
            "notes/01-*",
            "--json",
        ],
    );
    assert!(single.status.success(), "{}", stderr(&single));
    assert!(
        std::fs::read_to_string(dir.path().join("notes/01-first.md"))
            .unwrap()
            .contains("status: done")
    );

    let selected = run(
        dir.path(),
        &[
            "set",
            "--property",
            "priority=3",
            "--where",
            "priority>=2",
            "--json",
        ],
    );
    assert!(selected.status.success(), "{}", stderr(&selected));
    assert!(
        std::fs::read_to_string(dir.path().join("notes/01-first.md"))
            .unwrap()
            .contains("priority: 3.0")
    );

    let multi = run(
        dir.path(),
        &[
            "set",
            "--property",
            "status=done",
            "--type",
            "notes",
            "--json",
        ],
    );
    assert_eq!(multi.status.code(), Some(1));
    assert!(stderr(&multi).contains("preview only"));

    let applied = run(
        dir.path(),
        &[
            "set",
            "--property",
            "status=done",
            "--type",
            "notes",
            "--apply",
            "--json",
        ],
    );
    assert!(applied.status.success(), "{}", stderr(&applied));
}

#[test]
fn mv_rewrites_wikilinks_markdown_and_frontmatter_links() {
    let dir = fixture();
    init(dir.path());

    let moved = run(
        dir.path(),
        &[
            "mv",
            "notes/01-first.md",
            "notes/renamed.md",
            "--apply",
            "--json",
        ],
    );
    assert!(moved.status.success(), "{}", stderr(&moved));
    assert!(!dir.path().join("notes/01-first.md").exists());
    assert!(dir.path().join("notes/renamed.md").is_file());

    let second = std::fs::read_to_string(dir.path().join("notes/02-second.md")).unwrap();
    assert!(second.contains("[[notes/renamed]]"), "{second}");
    assert!(
        second.contains("related: '[[notes/renamed]]'")
            || second.contains("related: \"[[notes/renamed]]\""),
        "{second}"
    );

    let collision = run(
        dir.path(),
        &["mv", "notes/renamed.md", "notes/02-second.md"],
    );
    assert_eq!(collision.status.code(), Some(1));

    write(
        dir.path(),
        "notes/03-third.md",
        "---\ntitle: Third\nstatus: done\n---\n# Third\n\n## Notes\n\n[[notes/renamed]] and [renamed](notes/renamed.md).\n",
    );
    let rebuilt = run(dir.path(), &["rebuild", "--no-vectors"]);
    assert!(rebuilt.status.success(), "{}", stderr(&rebuilt));

    let preview = run(dir.path(), &["mv", "notes/renamed.md", "notes/again.md"]);
    assert_eq!(preview.status.code(), Some(1));
    assert!(!dir.path().join("notes/again.md").exists());

    let moved_again = run(
        dir.path(),
        &[
            "mv",
            "notes/renamed.md",
            "notes/again.md",
            "--apply",
            "--json",
        ],
    );
    assert!(moved_again.status.success(), "{}", stderr(&moved_again));
    let third = std::fs::read_to_string(dir.path().join("notes/03-third.md")).unwrap();
    assert!(third.contains("[[notes/again]]"), "{third}");
    assert!(third.contains("[renamed](notes/again.md)"), "{third}");

    write(
        dir.path(),
        "tasks/schema.toml",
        "required = [\"title\"]\nfilename = \"{slug}.md\"\n\n[properties.title]\ntype = \"string\"\n",
    );
    let rebuilt = run(dir.path(), &["rebuild", "--no-vectors"]);
    assert!(rebuilt.status.success(), "{}", stderr(&rebuilt));
    let crossed = run(
        dir.path(),
        &[
            "mv",
            "notes/again.md",
            "tasks/from-notes.md",
            "--apply",
            "--json",
        ],
    );
    assert!(crossed.status.success(), "{}", stderr(&crossed));
    assert_eq!(json(&crossed)["new_type"], "tasks");
    let moved = std::fs::read_to_string(dir.path().join("tasks/from-notes.md")).unwrap();
    assert!(moved.contains("type: tasks"), "{moved}");
    let typed = run(dir.path(), &["find", "--type", "tasks", "--json"]);
    assert!(typed.status.success(), "{}", stderr(&typed));
    assert_eq!(json(&typed)[0]["doc_path"], "tasks/from-notes.md");
}

#[test]
fn lint_reports_findings_and_fixes_single_document() {
    let dir = fixture();
    init(dir.path());

    let findings = run(dir.path(), &["lint", "--json"]);
    assert_eq!(findings.status.code(), Some(1), "{}", stderr(&findings));
    let findings = json(&findings);
    let items = findings["findings"].as_array().unwrap();
    assert!(items.iter().any(|item| item["rule"] == "HYALO001"
        && item["fixable"] == true
        && item["column"].as_u64().unwrap() > 0));

    let dry = run(dir.path(), &["lint", "--fix", "--dry-run", "--json"]);
    assert!(dry.status.success(), "{}", stderr(&dry));
    assert!(
        std::fs::read_to_string(dir.path().join("notes/01-first.md"))
            .unwrap()
            .contains("- []")
    );

    let fixed = run(dir.path(), &["lint", "--fix", "--json"]);
    assert!(fixed.status.success(), "{}", stderr(&fixed));
    let fixed_source = std::fs::read_to_string(dir.path().join("notes/01-first.md")).unwrap();
    assert!(fixed_source.contains("- [ ]"), "{fixed_source}");
}

#[test]
fn lint_fix_previews_multiple_files_and_applies_on_request() {
    let dir = fixture();
    write(
        dir.path(),
        "notes/02-second.md",
        &SECOND.replace("Link back", "- [] second checkbox\n\nLink back"),
    );
    init(dir.path());

    let preview = run(dir.path(), &["lint", "--fix", "--json"]);
    assert_eq!(preview.status.code(), Some(1));
    assert!(stderr(&preview).contains("preview only"));
    for path in ["notes/01-first.md", "notes/02-second.md"] {
        assert!(
            std::fs::read_to_string(dir.path().join(path))
                .unwrap()
                .contains("- []"),
            "{path} was written before --apply"
        );
    }

    let applied = run(dir.path(), &["lint", "--fix", "--apply", "--json"]);
    assert!(applied.status.success(), "{}", stderr(&applied));
    for path in ["notes/01-first.md", "notes/02-second.md"] {
        assert!(
            std::fs::read_to_string(dir.path().join(path))
                .unwrap()
                .contains("- [ ]"),
            "{path} was not fixed"
        );
    }
}

#[test]
fn rebuild_handles_drift_and_preserves_markdown() {
    let dir = fixture();
    init(dir.path());
    write(
        dir.path(),
        "notes/02-second.md",
        &SECOND.replace("Link back", "Edited link back"),
    );

    let stale = run(dir.path(), &["find", "Link back"]);
    assert_eq!(stale.status.code(), Some(1));
    assert!(stderr(&stale).contains("rebuild"));

    let before = bytes(dir.path());
    let rebuilt = run(dir.path(), &["rebuild", "--no-vectors", "--json"]);
    assert!(rebuilt.status.success(), "{}", stderr(&rebuilt));
    assert_eq!(before, bytes(dir.path()), "rebuild rewrote Markdown");
    assert_eq!(json(&rebuilt)["documents"], 2);

    let fresh = run(dir.path(), &["find", "Edited link back", "--json"]);
    assert!(fresh.status.success(), "{}", stderr(&fresh));
}

#[test]
fn watch_once_runs_startup_and_maintenance() {
    let dir = fixture();
    init(dir.path());

    let once = run(dir.path(), &["watch", "--once", "--json"]);
    assert!(once.status.success(), "{}", stderr(&once));
    let report = json(&once);
    assert_eq!(report["documents"], 2);
    assert_eq!(report["fresh"], true);

    write(
        dir.path(),
        "notes/02-second.md",
        &SECOND.replace("Link back", "Edited while watching"),
    );
    let drift = run(dir.path(), &["watch", "--once", "--json"]);
    assert!(drift.status.success(), "{}", stderr(&drift));
    let report = json(&drift);
    assert_eq!(report["rebuilt"], true);
    assert_eq!(report["fresh"], true);
    assert!(
        loro_files(dir.path()).is_empty(),
        "watch created Loro state for a cold document"
    );
    let fresh = run(dir.path(), &["find", "Edited while watching", "--json"]);
    assert!(fresh.status.success(), "{}", stderr(&fresh));
}

#[test]
fn watch_exits_two_on_unrecoverable_startup_state() {
    let dir = fixture();
    init(dir.path());
    write(dir.path(), "notes/schema.toml", "required = [\n");

    let output = run(dir.path(), &["watch", "--once", "--json"]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(stderr(&output).contains("unrecoverable startup inconsistency"));
}

#[test]
fn lint_fix_rule_filter_keeps_schema_fixes_out() {
    let dir = fixture();
    write(
        dir.path(),
        "notes/03-third.md",
        "---\ntitle: Third\nstatus: done\n---\n# Third\n\nNo notes section.\n",
    );
    init(dir.path());

    let fixed = run(
        dir.path(),
        &["lint", "--fix", "--rule", "HYALO001", "--apply", "--json"],
    );
    assert!(fixed.status.success(), "{}", stderr(&fixed));

    let first = std::fs::read_to_string(dir.path().join("notes/01-first.md")).unwrap();
    assert!(first.contains("- [ ]"), "{first}");
    let third = std::fs::read_to_string(dir.path().join("notes/03-third.md")).unwrap();
    assert!(!third.contains("## Notes"), "{third}");
}

#[test]
fn doctor_reports_schema_errors_instead_of_aborting() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "notes/schema.toml", "required = [\n");

    let output = run(dir.path(), &["doctor", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let report = json(&output);
    assert_eq!(report["healthy"], false);
    assert!(
        report["issues"][0]
            .as_str()
            .unwrap()
            .contains("schema error"),
        "{report}"
    );
}

#[test]
fn golden_doctor_and_find_filenames_json() {
    let dir = fixture();
    init(dir.path());

    let doctor = run(dir.path(), &["doctor", "--json"]);
    assert!(doctor.status.success(), "{}", stderr(&doctor));
    let expected: Value = serde_json::from_str(include_str!("fixtures/doctor.json")).unwrap();
    assert_eq!(json(&doctor), expected);

    let find = run(
        dir.path(),
        &[
            "find",
            "--glob",
            "notes/*",
            "--filenames-only",
            "--all",
            "--json",
        ],
    );
    assert!(find.status.success(), "{}", stderr(&find));
    let expected: Value =
        serde_json::from_str(include_str!("fixtures/find-filenames.json")).unwrap();
    assert_eq!(json(&find), expected);
}

#[test]
fn two_cli_processes_merge_distinct_property_sets() {
    let dir = fixture();
    init(dir.path());

    let left = Command::new(BIN)
        .arg("--project")
        .arg(dir.path())
        .arg("--log-level")
        .arg("error")
        .args([
            "set",
            "--glob",
            "notes/01-*",
            "--property",
            "left=one",
            "--apply",
            "--json",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let right = Command::new(BIN)
        .arg("--project")
        .arg(dir.path())
        .arg("--log-level")
        .arg("error")
        .args([
            "set",
            "--glob",
            "notes/01-*",
            "--property",
            "right=two",
            "--apply",
            "--json",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let left = left.wait_with_output().unwrap();
    let right = right.wait_with_output().unwrap();
    assert!(
        left.status.success(),
        "left {:?}: {}",
        left.status,
        stderr(&left)
    );
    assert!(
        right.status.success(),
        "right {:?}: stdout={} stderr={}",
        right.status,
        String::from_utf8_lossy(&right.stdout),
        stderr(&right)
    );

    let rows = run(
        dir.path(),
        &[
            "query",
            "SELECT key, value FROM properties WHERE doc_path = 'notes/01-first.md' AND key IN ('left', 'right') ORDER BY key",
            "--json",
        ],
    );
    assert!(rows.status.success(), "{}", stderr(&rows));
    let rows = json(&rows);
    let mut keys: Vec<&str> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["key"].as_str().unwrap())
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["left", "right"]);
}

#[test]
fn global_help_version_and_json_errors() {
    let help = Command::new(BIN).arg("--help").output().unwrap();
    assert!(help.status.success());
    assert!(stdout(&help).contains("hirn-data"));

    let version = Command::new(BIN).arg("--version").output().unwrap();
    assert!(version.status.success());

    let dir = tempfile::tempdir().unwrap();
    let error = run(dir.path(), &["--json", "read", "missing.md"]);
    assert_eq!(error.status.code(), Some(1));
    let value: Value = serde_json::from_str(stderr(&error).trim()).unwrap();
    assert!(value["error"].is_string());
}
