//! Embedding-backed vector tier: `fastembed-rs` on `sqlite-vec`.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Mutex;

use fastembed::{EmbeddingModel, TextEmbedding, TextInitOptions};

use crate::error::{Error, Result};
use crate::tier3::{IndexDb, sqlite};
use crate::types::{BlockId, DocPath, NodeHandle};
use crate::vector::{EMBEDDING_DIM, VectorChunk, VectorHit, VectorIndex, chunk_hash};

/// The V1 embedding model, 384 dimensions.
pub const MODEL: EmbeddingModel = EmbeddingModel::AllMiniLML6V2;

static PANIC_HOOK_LOCK: Mutex<()> = Mutex::new(());

pub struct SqliteVectorIndex {
    db: IndexDb,
    embedder: Mutex<TextEmbedding>,
}

impl SqliteVectorIndex {
    pub fn open(db: IndexDb) -> Result<Self> {
        Self::with_model_cache(db, crate::types::ProjectLayout::models_dir())
    }

    pub fn with_model_cache(db: IndexDb, cache_dir: PathBuf) -> Result<Self> {
        let mut options = TextInitOptions::default();
        options.model_name = MODEL;
        options.cache_dir = cache_dir;
        options.show_download_progress = false;
        // `fastembed`/`ort` panics on incompatible ONNX Runtime; silence the hook
        // under a mutex so concurrent opens do not race on the process-global hook.
        let initialised = {
            let _hook_guard = PANIC_HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let previous_hook = std::panic::take_hook();
            std::panic::set_hook(Box::new(|_| {}));
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                TextEmbedding::try_new(options)
            }));
            std::panic::set_hook(previous_hook);
            res
        };
        let embedder = initialised
            .map_err(|_| Error::Embedding("embedding runtime could not be initialised".into()))?
            .map_err(|e| Error::Embedding(e.to_string()))?;
        Ok(Self {
            db,
            embedder: Mutex::new(embedder),
        })
    }

    pub fn embed(&self, text: &str) -> Result<Vec<f32>> {
        let mut embedder = self
            .embedder
            .lock()
            .map_err(|_| Error::Embedding("embedder lock poisoned".into()))?;
        embed_locked(&mut embedder, text)
    }
}

fn embed_locked(embedder: &mut TextEmbedding, text: &str) -> Result<Vec<f32>> {
    let mut vectors = embedder
        .embed([text], Some(1))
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
    Ok(vector)
}

impl VectorIndex for SqliteVectorIndex {
    fn upsert_document(&self, doc: &DocPath, chunks: &[VectorChunk]) -> Result<usize> {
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
                let vector = embed_locked(&mut embedder, &chunk.text)?;
                pending.push((chunk.block_id.as_str(), vector, hash));
            }
        }

        let live: HashSet<&str> = chunks.iter().map(|c| c.block_id.as_str()).collect();
        let stale: Vec<&str> = known
            .keys()
            .filter(|id| !live.contains(id.as_str()))
            .map(String::as_str)
            .collect();
        let embedded = pending.len();
        sqlite::replace_document_vectors(&self.db, doc, &pending, &stale)?;
        Ok(embedded)
    }

    fn delete_document(&self, doc: &DocPath) -> Result<()> {
        sqlite::delete_vectors(&self.db, doc)
    }

    fn search(&self, query: &[f32], k: usize) -> Result<Vec<VectorHit>> {
        let rows = sqlite::search_vectors(&self.db, query, k)?;
        Ok(rows
            .into_iter()
            .map(|(doc, block, distance)| VectorHit {
                handle: NodeHandle::block(doc, BlockId::from(block)),
                distance,
            })
            .collect())
    }

    fn len(&self) -> Result<usize> {
        self.db.vector_count()
    }
}
