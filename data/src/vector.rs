//! Vector index seam.

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::types::{BlockId, DocPath, NodeHandle};

pub const EMBEDDING_DIM: usize = 384;

#[derive(Debug, Clone, PartialEq)]
pub struct VectorChunk {
    pub doc_path: DocPath,
    pub block_id: BlockId,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VectorHit {
    pub handle: NodeHandle,
    pub distance: f32,
}

pub fn chunk_hash(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

#[allow(clippy::len_without_is_empty)]
pub trait VectorIndex: Send + Sync {
    /// Replace chunks for `doc_path`, keeping embeddings whose hash is unchanged.
    /// Returns the number of chunks embedded.
    fn upsert_document(&self, doc_path: &DocPath, chunks: &[VectorChunk]) -> Result<usize>;

    fn delete_document(&self, doc_path: &DocPath) -> Result<()>;

    fn search(&self, query: &[f32], k: usize) -> Result<Vec<VectorHit>>;

    fn len(&self) -> Result<usize>;
}
