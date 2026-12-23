//! Tier 3 — one derived SQLite database at `<project>/.hirn/index.db`.

pub mod graph;
pub mod sqlite;
pub mod vector;

pub use sqlite::{FullTextHit, IndexDb};
