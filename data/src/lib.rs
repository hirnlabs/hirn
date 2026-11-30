#![warn(missing_docs)]

//! `hirn-data` — the Hirn data backend.
//!
//! Three tiers behind one API:
//!
//! - **Tier 1** (`tier1`): canonical Markdown files, parsed and rendered through
//!   `hyalo-core`, with `schema.toml` type folders and Myers block diffing.
//! - **Tier 2** (`tier2`): a Loro CRDT for open, subscribed or changed
//!   documents, the file watcher, atomic write-back and snapshot compaction.
//!   Untouched Markdown is parsed directly into Tier 3.
//! - **Tier 3** (`tier3`): fully derived, recomputable indices — SQLite
//!   (`index.db`) for typed views, FTS5 and `sqlite-vec`, Grafeo
//!   (`graph.grafeo`) for links.
//!
//! `rpc` exposes the whole thing as JSON-RPC 2.0 over any transport.
//!
//! The trait seams live at the crate root: [`MarkdownProjection`] between
//! Tier 1 and Tier 2, [`VectorIndex`] for retrieval. Only `backend` imports all
//! three tiers directly; `api` exposes command workflows over [`DataBackend`],
//! and `tier1` owns `hyalo-core` and `hyalo-mdlint`. Tier 1 owns the shared
//! schema-folder and link types; Tier 3 consumes them, because a type folder is
//! both a Markdown convention and a SQL view, and a wikilink is both a body
//! construct and a graph edge.
//!
//! # Example
//!
//! Open a project, load a document, then mutate and flush it:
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
//! backend.flush(&doc)?; // rewrites the file and every derived index
//! # Ok(())
//! # }
//! ```
//!
//! Operations that only read (`query`, `lint`, `snapshot_readonly`) never
//! write; every mutation goes through the CRDT and one flush.

pub mod api;
pub mod backend;
#[doc(hidden)]
pub mod diff;
pub mod error;
pub mod projection;
pub mod rpc;
mod search;
pub mod tier1;
pub mod tier2;
pub mod tier3;
pub mod types;
pub mod vector;

pub use backend::{DataBackend, LoadedDocument};

pub use error::{Error, Result};
pub use projection::{DocumentSnapshot, MarkdownProjection};
pub use tier2::{FileEvent, FileEventKind, Watcher};
pub use types::{
    Block, BlockId, BlockKind, DocPath, NodeHandle, ProjectLayout, PropertyType, PropertyValue,
    SubscriptionId, TypeName,
};
pub use vector::{EMBEDDING_DIM, VectorChunk, VectorHit, VectorIndex};
