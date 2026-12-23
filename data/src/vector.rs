//! Embedding and vector-index contract types.

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::types::{BlockId, DocPath, NodeHandle};

/// Model identity and vector dimensionality stored alongside `vec_blocks`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddingSpec {
    pub model: String,
    pub dim: usize,
}

impl EmbeddingSpec {
    pub fn new(model: impl Into<String>, dim: usize) -> Result<Self> {
        let model = model.into();
        let trimmed = model.trim();
        if trimmed.is_empty() {
            return Err(Error::Invalid(
                "embedding model name must not be empty".into(),
            ));
        }
        if dim == 0 {
            return Err(Error::Invalid("embedding dimension must be > 0".into()));
        }
        Ok(Self {
            model: trimmed.to_string(),
            dim,
        })
    }
}

/// A single block whose text needs embedding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingChunk {
    pub block_id: BlockId,
    pub text: String,
    pub hash: String,
}

/// Pending chunks and stale block ids for a document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingDocChunks {
    pub doc_path: DocPath,
    pub chunks: Vec<PendingChunk>,
    pub stale_block_ids: Vec<BlockId>,
}

/// An embedded block vector paired with its source text hash.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlockEmbedding {
    pub block_id: BlockId,
    pub vector: Vec<f32>,
    pub hash: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VectorHit {
    pub handle: NodeHandle,
    pub distance: f32,
}

pub fn chunk_hash(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

/// Convenience synchronous embedder trait implemented outside `hirn-data`.
pub trait Embedder: Send + Sync {
    fn spec(&self) -> EmbeddingSpec;
    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>>;
}
