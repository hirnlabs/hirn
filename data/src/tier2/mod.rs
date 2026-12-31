//! Tier 2 — Loro CRDT engine persisted in `<project>/.hirn/crdt.db`.

pub mod doc;
pub mod manifest;
pub mod store;
pub mod watch;
pub mod writeback;

pub use doc::LoroDocument;
pub use manifest::{
    AssetEntry, AssetKind, MarkdownEntry, ProjectManifest, conflict_copy_path, is_asset_deleted,
    is_markdown_deleted,
};
pub use store::LoroStore;
pub use watch::{FileEvent, FileEventKind, Watcher};

/// Default write-back flush cadence in milliseconds (500 ms).
pub const FLUSH_INTERVAL_MS: u64 = 500;
