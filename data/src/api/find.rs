//! `find` and selector resolution over Tier 3.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::backend::DataBackend;
use crate::error::{Error, Result};
use crate::search::{SearchNode, parse as parse_search};
use crate::tier1::schema::{matches_property_filters, parse_property_filters};

/// Selectors for `find`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindQuery {
    /// Boolean full-text query, in the hyalo/FTS5 grammar.
    pub text: Option<String>,
    /// Hyalo property filters (`status=todo`, `priority>=3`, `!archived`).
    pub properties: Vec<String>,
    /// Tags that must be present.
    pub tags: Vec<String>,
    /// Type folder name.
    pub type_name: Option<String>,
    /// Glob against the project-relative path.
    pub glob: Option<String>,
    /// Maximum hits. `None` uses the caller's default.
    pub limit: Option<usize>,
    /// Return every hit.
    pub all: bool,
    /// Return document paths only.
    pub filenames_only: bool,
}

/// One `find` hit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FindHit {
    /// Project-relative path.
    pub doc_path: String,
    /// Document title, when present.
    pub title: Option<String>,
    /// Type folder, when the document has one.
    pub type_name: Option<String>,
    /// Matching block, for text hits.
    pub block_id: Option<String>,
    /// Matching text or snippet.
    pub text: Option<String>,
    /// BM25 score for text hits.
    pub score: Option<f64>,
}

/// Best block hit for a document after evaluating a boolean search tree.
#[derive(Debug, Clone)]
struct TextHit {
    block_id: Option<String>,
    text: String,
    score: f64,
}

impl DataBackend {
    /// Resolve selectors for a write.
    ///
    /// A concurrent writer can have rewritten a file but not yet committed its
    /// index. Wait briefly for that writer instead of failing the whole
    /// multi-process edit, then fall back to the normal stale-index error.
    pub fn find_for_write(&self, query: &FindQuery) -> Result<Vec<FindHit>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.find(query) {
                Ok(hits) => return Ok(hits),
                Err(error) => {
                    if !matches!(error, Error::StaleIndex(_)) || Instant::now() >= deadline {
                        return Err(error);
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        }
    }

    /// Full-text, property, tag, type and glob search over Tier 3.
    pub fn find(&self, query: &FindQuery) -> Result<Vec<FindHit>> {
        self.ensure_fresh()?;
        let limit = if query.all {
            usize::MAX
        } else {
            query.limit.unwrap_or(20)
        };
        let filters = parse_property_filters(&query.properties)?;

        let mut candidates = self.index.list_documents()?;
        if let Some(type_name) = &query.type_name {
            candidates.retain(|(_, _, candidate)| candidate.as_deref() == Some(type_name));
        }
        if let Some(glob) = &query.glob {
            candidates.retain(|(path, _, _)| glob_match(glob, path));
        }

        let universe: HashSet<String> =
            candidates.iter().map(|(path, _, _)| path.clone()).collect();
        let (text_matches, mut text_hits) =
            if let Some(text) = query.text.as_deref().filter(|text| !text.trim().is_empty()) {
                let node = parse_search(text).map_err(Error::Invalid)?;
                self.evaluate_text_query(&node, &universe)?
            } else {
                (universe, HashMap::new())
            };
        if query.text.is_some() {
            candidates.retain(|(path, _, _)| text_matches.contains(path));
        }

        let needs_props = !filters.is_empty() || !query.tags.is_empty();
        let all_props = if needs_props {
            Some(self.index.all_document_properties()?)
        } else {
            None
        };
        let empty_props = IndexMap::new();

        let mut out = Vec::new();
        for (path, title, type_name) in candidates {
            if let Some(all_props) = &all_props {
                let props = all_props.get(&path).unwrap_or(&empty_props);
                if !matches_property_filters(props, &filters, &query.tags) {
                    continue;
                }
            }
            let hit = (!query.filenames_only)
                .then(|| text_hits.remove(&path))
                .flatten();
            out.push(FindHit {
                doc_path: path,
                title,
                type_name,
                block_id: hit.as_ref().and_then(|h| h.block_id.clone()),
                text: hit.as_ref().map(|h| h.text.clone()),
                score: hit.map(|h| h.score),
            });
        }
        out.sort_by(|left, right| {
            left.score
                .unwrap_or(0.0)
                .partial_cmp(&right.score.unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left.doc_path.cmp(&right.doc_path))
        });
        out.truncate(limit);
        Ok(out)
    }

    fn evaluate_text_query(
        &self,
        node: &SearchNode,
        universe: &HashSet<String>,
    ) -> Result<(HashSet<String>, HashMap<String, TextHit>)> {
        let mut hits = HashMap::new();
        let matched = self.evaluate_text_node(node, universe, true, &mut hits)?;
        Ok((matched, hits))
    }

    /// Evaluate the hyalo boolean tree over document sets.
    ///
    /// FTS5 has no unary `NOT`, so each leaf is queried separately and the
    /// tree is combined with set algebra. Negated leaves never contribute a
    /// snippet or score.
    fn evaluate_text_node(
        &self,
        node: &SearchNode,
        universe: &HashSet<String>,
        positive: bool,
        hits: &mut HashMap<String, TextHit>,
    ) -> Result<HashSet<String>> {
        match node {
            SearchNode::Term(_) | SearchNode::Prefix(_) | SearchNode::Phrase(_) => {
                let rows = self.query_full_text(&node.fts_leaf(), 100_000)?;
                let mut matched = HashSet::new();
                for hit in rows {
                    let doc = hit.handle.doc_path.to_string();
                    matched.insert(doc.clone());
                    if positive {
                        let candidate = TextHit {
                            block_id: hit.handle.block_id.as_ref().map(ToString::to_string),
                            text: hit.text,
                            score: hit.score,
                        };
                        match hits.get(&doc) {
                            Some(existing) if existing.score <= candidate.score => {}
                            _ => {
                                hits.insert(doc, candidate);
                            }
                        }
                    }
                }
                Ok(matched)
            }
            SearchNode::And(children) => {
                let mut iter = children.iter();
                let Some(first) = iter.next() else {
                    return Ok(universe.clone());
                };
                let mut matched = self.evaluate_text_node(first, universe, positive, hits)?;
                for child in iter {
                    let child_matches = self.evaluate_text_node(child, universe, positive, hits)?;
                    matched.retain(|path| child_matches.contains(path));
                }
                Ok(matched)
            }
            SearchNode::Or(children) => {
                let mut matched = HashSet::new();
                for child in children {
                    matched.extend(self.evaluate_text_node(child, universe, positive, hits)?);
                }
                Ok(matched)
            }
            SearchNode::Not(child) => {
                let excluded = self.evaluate_text_node(child, universe, !positive, hits)?;
                Ok(universe.difference(&excluded).cloned().collect())
            }
        }
    }
}

fn glob_match(pattern: &str, text: &str) -> bool {
    fn inner(pattern: &[u8], text: &[u8]) -> bool {
        if pattern.is_empty() {
            return text.is_empty();
        }
        match pattern[0] {
            b'*' => inner(&pattern[1..], text) || (!text.is_empty() && inner(pattern, &text[1..])),
            b'?' => !text.is_empty() && inner(&pattern[1..], &text[1..]),
            byte => !text.is_empty() && text[0] == byte && inner(&pattern[1..], &text[1..]),
        }
    }
    inner(pattern.as_bytes(), text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::FindQuery;
    use crate::backend::DataBackend;

    #[test]
    fn find_sorts_by_bm25_before_truncating_to_limit() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("notes")).unwrap();
        // Alphabetically earlier doc has one weak match; later doc has dense matches.
        std::fs::write(
            dir.path().join("notes/a-weak.md"),
            "---\ntitle: Weak\n---\n\nquartz mixed with lots of unrelated filler words one two three four five six seven eight nine ten.\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("notes/z-strong.md"),
            "---\ntitle: Strong\n---\n\nquartz quartz quartz.\n",
        )
        .unwrap();
        let mut backend = DataBackend::open(dir.path()).unwrap();
        backend.rebuild_index().unwrap();

        let hits = backend
            .find(&FindQuery {
                text: Some("quartz".into()),
                limit: Some(1),
                ..FindQuery::default()
            })
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].doc_path, "notes/z-strong.md");
    }
}
