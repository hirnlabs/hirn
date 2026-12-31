//! `hirn-data` — the Hirn data backend.
//!
//! Three tiers behind one API:
//! - **Tier 1** (`tier1`): canonical Markdown files parsed/rendered via `hyalo-core`,
//!   `schema.toml` type folders, linting, and link extraction/rewriting.
//! - **Tier 2** (`tier2`): Loro CRDT persisted in `.hirn/crdt.db` (SQLite WAL),
//!   file watcher, atomic write-back, and snapshot compaction.
//! - **Tier 3** (`tier3`): derived, recomputable indices — SQLite (`index.db`)
//!   with typed views, FTS5, and optional `sqlite-vec`, plus Grafeo (`graph.grafeo`).
//!
//! `rpc` exposes the backend as JSON-RPC 2.0 over any transport.
//!
//! # Example
//!
//! ```no_run
//! use hirn_data::{BlockKind, DataBackend, DocPath};
//!
//! # fn main() -> hirn_data::Result<()> {
//! let mut backend = DataBackend::open("my-vault")?;
//! let doc = DocPath::new("notes/hello.md");
//! backend.load(&doc)?;
//!
//! let document = backend.document(&doc).expect("loaded above");
//! document.append_block(BlockKind::Paragraph, "A new paragraph")?;
//! backend.flush(&doc)?;
//! # Ok(())
//! # }
//! ```

pub mod api;
pub mod backend;
pub(crate) mod diff;
pub mod error;
mod reconcile;
pub mod rpc;
mod search;
pub mod sync_hooks;
pub(crate) mod tier1;
pub(crate) mod tier2;
pub(crate) mod tier3;
pub mod types;
pub mod vector;

pub use backend::{DataBackend, LoadedDocument};
pub use error::{Error, Result};
pub use reconcile::DiskReconcileReport;
pub use sync_hooks::{
    DataEvent, EventOrigin, ManifestAssetSummary, ManifestDocSummary, ManifestSummary,
    RemoteApplyReport, version_vector_includes,
};
pub use tier1::links::LinkRewrite;
pub use tier1::lint::{LintFinding, LintSeverity};
pub use tier2::{
    AssetEntry, AssetKind, FLUSH_INTERVAL_MS, FileEvent, FileEventKind, LoroDocument,
    MarkdownEntry, Watcher,
};
pub use tier3::FullTextHit;
pub use types::{
    Block, BlockId, BlockKind, DocId, DocPath, DocumentSnapshot, NodeHandle, ProjectLayout,
    PropertyType, PropertyValue, TypeName,
};
pub use vector::{
    BlockEmbedding, Embedder, EmbeddingSpec, PendingChunk, PendingDocChunks, VectorHit, chunk_hash,
};

#[cfg(test)]
mod internal_tests;
