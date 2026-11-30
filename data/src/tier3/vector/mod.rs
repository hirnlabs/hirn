//! Embedding-backed vector tier: `fastembed-rs` on `sqlite-vec`.
//!
//! Models are cached in `~/.hirn/models/`, chunks are keyed by their `blake3`
//! content hash, and unchanged chunks keep their existing embedding
//! (HIR-76 resolution).

use std::path::PathBuf;
use std::sync::Mutex;

use fastembed::{EmbeddingModel, TextEmbedding, TextInitOptions};

use crate::error::{Error, Result};
use crate::tier3::{IndexDb, sqlite};
use crate::types::{BlockId, DocPath};
use crate::vector::{EMBEDDING_DIM, VectorChunk, VectorHit, VectorIndex};

/// The V1 embedding model, 384 dimensions.
pub const MODEL: EmbeddingModel = EmbeddingModel::AllMiniLML6V2;

/// The `sqlite-vec` implementation of [`VectorIndex`].
///
/// The connection inside `IndexDb` and the embedder both sit behind `Mutex`es
/// because `rusqlite::Connection` is not `Sync` and `TextEmbedding` needs
/// `&mut self`.
pub struct SqliteVectorIndex {
    db: IndexDb,
    embedder: Mutex<TextEmbedding>,
}

impl SqliteVectorIndex {
    /// Open the index over an existing [`IndexDb`] and load the embedding model
    /// from `~/.hirn/models/`, downloading it on first use.
    ///
    /// `IndexDb` clones share one SQLite connection, so a backend passes
    /// `backend.index().clone()` rather than opening a second handle.
    pub fn open(db: IndexDb) -> Result<Self> {
        Self::with_model_cache(db, crate::types::ProjectLayout::models_dir())
    }

    /// Open with an explicit model cache directory, for tests and offline use.
    pub fn with_model_cache(db: IndexDb, cache_dir: PathBuf) -> Result<Self> {
        let mut options = TextInitOptions::default();
        options.model_name = MODEL;
        options.cache_dir = cache_dir;
        options.show_download_progress = false;
        // `fastembed`/`ort` panics when the installed ONNX Runtime is
        // incompatible. `rebuild` and `watch` treat embeddings as optional, so
        // turn that panic into an ordinary error they can fall back from. The
        // hook is temporarily silenced because the fallback path reports the
        // same condition as a warning.
        let previous_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let initialised = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            TextEmbedding::try_new(options)
        }));
        std::panic::set_hook(previous_hook);
        let embedder = initialised
            .map_err(|_| Error::Embedding("embedding runtime could not be initialised".into()))?
            .map_err(|e| Error::Embedding(e.to_string()))?;
        Ok(Self {
            db,
            embedder: Mutex::new(embedder),
        })
    }

    /// Embed one text into a 384-dimensional vector.
    pub fn embed(&self, text: &str) -> Result<Vec<f32>> {
        let mut embedder = self
            .embedder
            .lock()
            .map_err(|_| Error::Embedding("embedder lock poisoned".into()))?;
        let mut embeddings = embedder
            .embed([text], Some(1))
            .map_err(|e| Error::Embedding(e.to_string()))?;
        embeddings
            .pop()
            .ok_or_else(|| Error::Embedding("model returned no embedding".into()))
    }
}

pub use crate::vector::chunk_hash;

impl VectorIndex for SqliteVectorIndex {
    fn upsert_document(&self, doc: &DocPath, chunks: &[VectorChunk]) -> Result<()> {
        let known = sqlite::read_chunk_hashes(&self.db, doc)?;
        let mut pending: Vec<(&str, Vec<f32>, String)> = Vec::new();
        {
            let mut embedder = self
                .embedder
                .lock()
                .map_err(|_| Error::Embedding("embedder lock poisoned".into()))?;
            for chunk in chunks {
                let hash = chunk_hash(&chunk.text);
                if known.get(chunk.block_id.as_str()) == Some(&hash) {
                    continue;
                }
                let mut vectors = embedder
                    .embed([chunk.text.as_str()], Some(1))
                    .map_err(|e| Error::Embedding(e.to_string()))?;
                let vector = vectors
                    .pop()
                    .ok_or_else(|| Error::Embedding("model returned no embedding".into()))?;
                if vector.len() != EMBEDDING_DIM {
                    return Err(Error::Embedding(format!(
                        "expected {EMBEDDING_DIM} dimensions, got {}",
                        vector.len()
                    )));
                }
                pending.push((chunk.block_id.as_str(), vector, hash));
            }
        }

        // Blocks removed since the last derivation must not keep a stale
        // embedding or a hash that would make a later re-add skip embedding.
        let live: std::collections::HashSet<&str> =
            chunks.iter().map(|chunk| chunk.block_id.as_str()).collect();
        let stale: Vec<&str> = known
            .keys()
            .filter(|id| !live.contains(id.as_str()))
            .map(String::as_str)
            .collect();
        let upserts: Vec<(&str, &[f32], &str)> = pending
            .iter()
            .map(|(id, vector, hash)| (*id, vector.as_slice(), hash.as_str()))
            .collect();
        sqlite::replace_document_vectors(&self.db, doc, &upserts, &stale)
    }

    fn delete_document(&self, doc: &DocPath) -> Result<()> {
        sqlite::delete_vectors(&self.db, doc)
    }

    fn search(&self, query: &[f32], k: usize) -> Result<Vec<VectorHit>> {
        let rows = sqlite::search_vectors(&self.db, query, k)?;
        Ok(rows
            .into_iter()
            .map(|(doc, block, distance)| VectorHit {
                handle: crate::types::NodeHandle::block(doc, BlockId::from(block)),
                distance,
            })
            .collect())
    }

    fn len(&self) -> Result<usize> {
        self.db.vector_count()
    }
}
