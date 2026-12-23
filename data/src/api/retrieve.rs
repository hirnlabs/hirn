//! Optional hybrid retrieval (FTS5 BM25 + caller-supplied vector RRF fusion).

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::backend::DataBackend;
use crate::error::{Error, Result};
use crate::tier3::sqlite;
use crate::types::DocPath;

const RRF_K: f64 = 60.0;
const GRAPH_SEED_LIMIT: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetrieveMode {
    Keyword,
    Semantic,
    #[default]
    Hybrid,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RetrieveQuery {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub vector: Option<Vec<f32>>,
    #[serde(default)]
    pub mode: RetrieveMode,
    #[serde(default)]
    pub properties: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub type_name: Option<String>,
    #[serde(default)]
    pub glob: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub context_window: usize,
    #[serde(default)]
    pub expand_graph: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetrieveHit {
    pub doc_path: String,
    pub title: Option<String>,
    pub type_name: Option<String>,
    pub block_id: Option<String>,
    pub text: Option<String>,
    pub score: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fts_rank: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vector_rank: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vector_distance: Option<f32>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub via_graph: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
}

struct FusedEntry {
    text: Option<String>,
    score: f64,
    fts_rank: Option<usize>,
    vector_rank: Option<usize>,
    vector_distance: Option<f32>,
}

impl DataBackend {
    /// Retrieve blocks/documents using lexical BM25, vector similarity, or RRF hybrid fusion.
    pub fn retrieve(&self, query: &RetrieveQuery) -> Result<Vec<RetrieveHit>> {
        self.ensure_fresh()?;
        let limit = query.limit.unwrap_or(10);
        let use_lexical = matches!(query.mode, RetrieveMode::Keyword | RetrieveMode::Hybrid);
        let use_semantic = matches!(query.mode, RetrieveMode::Semantic | RetrieveMode::Hybrid);

        if use_semantic
            && let Some(vec) = query.vector.as_deref()
            && let Some(spec) = self.embedding_spec()?
            && vec.len() != spec.dim
        {
            return Err(Error::Invalid(format!(
                "`vector` must have {} dimensions for model `{}`, got {}",
                spec.dim,
                spec.model,
                vec.len()
            )));
        }

        if limit == 0 {
            return Ok(Vec::new());
        }

        let candidates = self.filtered_candidates(
            query.type_name.as_deref(),
            query.glob.as_deref(),
            &query.properties,
            &query.tags,
        )?;
        let has_filter = query.type_name.is_some()
            || query.glob.is_some()
            || !query.properties.is_empty()
            || !query.tags.is_empty();
        let meta: HashMap<String, (Option<String>, Option<String>)> = candidates
            .iter()
            .map(|(path, title, type_name)| (path.clone(), (title.clone(), type_name.clone())))
            .collect();
        let universe: HashSet<String> = meta.keys().cloned().collect();
        let allowed_docs = has_filter.then_some(&universe);

        let mut fused: HashMap<(String, Option<String>), FusedEntry> = HashMap::new();

        if use_lexical && let Some(text) = query.text.as_deref().filter(|t| !t.trim().is_empty()) {
            for (idx, (doc_path, block_id, block_text, _bm25)) in
                self.fts_hits(text, &universe)?.into_iter().enumerate()
            {
                let rank = idx + 1;
                let entry = fused
                    .entry((doc_path, block_id))
                    .or_insert_with(|| FusedEntry {
                        text: None,
                        score: 0.0,
                        fts_rank: None,
                        vector_rank: None,
                        vector_distance: None,
                    });
                entry.score += 1.0 / (RRF_K + rank as f64);
                entry.fts_rank = Some(rank);
                entry.text = Some(block_text);
            }
        }

        if use_semantic && let Some(vec) = query.vector.as_deref() {
            let k = limit.max(20);
            for (idx, (doc_path, block_id, distance)) in
                sqlite::search_vectors(&self.index, vec, k, allowed_docs)?
                    .into_iter()
                    .enumerate()
            {
                let rank = idx + 1;
                let entry = fused
                    .entry((doc_path, Some(block_id)))
                    .or_insert_with(|| FusedEntry {
                        text: None,
                        score: 0.0,
                        fts_rank: None,
                        vector_rank: None,
                        vector_distance: None,
                    });
                entry.score += 1.0 / (RRF_K + rank as f64);
                entry.vector_rank = Some(rank);
                entry.vector_distance = Some(distance);
            }
        }

        let mut hits: Vec<RetrieveHit> = fused
            .into_iter()
            .map(|((doc_path, block_id), entry)| {
                let (title, type_name) = meta.get(&doc_path).cloned().unwrap_or((None, None));
                RetrieveHit {
                    doc_path,
                    title,
                    type_name,
                    block_id,
                    text: entry.text,
                    score: entry.score,
                    fts_rank: entry.fts_rank,
                    vector_rank: entry.vector_rank,
                    vector_distance: entry.vector_distance,
                    via_graph: false,
                    context: None,
                }
            })
            .collect();

        hits.sort_by(|left, right| {
            right
                .score
                .partial_cmp(&left.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left.doc_path.cmp(&right.doc_path))
                .then_with(|| left.block_id.cmp(&right.block_id))
        });
        hits.truncate(limit);

        if query.expand_graph && hits.len() < limit {
            let mut seeds = Vec::new();
            let mut seed_seen = HashSet::new();
            for hit in &hits {
                if seed_seen.insert(hit.doc_path.clone()) {
                    seeds.push(hit.doc_path.clone());
                    if seeds.len() >= GRAPH_SEED_LIMIT {
                        break;
                    }
                }
            }
            let mut seen_docs: HashSet<String> = hits.iter().map(|h| h.doc_path.clone()).collect();
            for (seed_idx, seed_doc) in seeds.iter().enumerate() {
                if hits.len() >= limit {
                    break;
                }
                let neighbor_score = 0.5 / (RRF_K + (seed_idx + 1) as f64);
                for neighbor in self.graph_neighbor_paths(&DocPath::new(seed_doc)) {
                    if hits.len() >= limit {
                        break;
                    }
                    if let Some(allowed) = allowed_docs
                        && !allowed.contains(&neighbor)
                    {
                        continue;
                    }
                    if !seen_docs.insert(neighbor.clone()) {
                        continue;
                    }
                    let (title, type_name) = meta.get(&neighbor).cloned().unwrap_or((None, None));
                    hits.push(RetrieveHit {
                        doc_path: neighbor,
                        title,
                        type_name,
                        block_id: None,
                        text: None,
                        score: neighbor_score,
                        fts_rank: None,
                        vector_rank: None,
                        vector_distance: None,
                        via_graph: true,
                        context: None,
                    });
                }
            }
        }

        for hit in &mut hits {
            if let Some(block_id) = &hit.block_id {
                let doc = DocPath::new(&hit.doc_path);
                if hit.text.is_none() {
                    hit.text = self.index.block_text(&doc, block_id)?;
                }
                if query.context_window > 0 {
                    hit.context =
                        self.index
                            .block_context(&doc, block_id, query.context_window)?;
                }
            }
        }

        Ok(hits)
    }
}
