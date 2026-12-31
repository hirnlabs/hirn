//! `find` and selector resolution over Tier 3.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::backend::DataBackend;
use crate::error::{Error, Result};
use crate::search::{SearchNode, parse as parse_search};
use crate::tier1::schema::{matches_property_filters, parse_property_filters};
use crate::tier3::sqlite::DocumentRow;

pub(crate) type FtsHitRow = (String, Option<String>, String, f64);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindQuery {
    pub text: Option<String>,
    pub properties: Vec<String>,
    pub tags: Vec<String>,
    pub type_name: Option<String>,
    pub glob: Option<String>,
    pub limit: Option<usize>,
    pub all: bool,
    pub filenames_only: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FindHit {
    pub doc_path: String,
    pub title: Option<String>,
    pub type_name: Option<String>,
    pub block_id: Option<String>,
    pub text: Option<String>,
    pub score: Option<f64>,
}

#[derive(Debug, Clone)]
struct TextHit {
    block_id: Option<String>,
    text: String,
    score: f64,
}

impl DataBackend {
    /// Resolve selectors for a write, briefly retrying `StaleIndex` while a
    /// concurrent writer finishes committing.
    pub fn find_for_write(&self, query: &FindQuery) -> Result<Vec<FindHit>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.find(query) {
                Ok(hits) => return Ok(hits),
                Err(error) if matches!(error, Error::StaleIndex(_)) && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Full-text, property, tag, type, and glob search over Tier 3.
    pub fn find(&self, query: &FindQuery) -> Result<Vec<FindHit>> {
        self.ensure_fresh()?;
        let limit = if query.all {
            usize::MAX
        } else {
            query.limit.unwrap_or(20)
        };
        let mut candidates = self.filtered_candidates(
            query.type_name.as_deref(),
            query.glob.as_deref(),
            &query.properties,
            &query.tags,
        )?;

        let mut text_hits = HashMap::new();
        if let Some(text) = query.text.as_deref().filter(|t| !t.trim().is_empty()) {
            let universe: HashSet<String> =
                candidates.iter().map(|(path, _, _)| path.clone()).collect();
            let node = parse_search(text).map_err(Error::Invalid)?;
            let matched = self.evaluate_text_node(&node, &universe, true, &mut text_hits)?;
            candidates.retain(|(path, _, _)| matched.contains(path));
        }

        let mut out = Vec::new();
        for (path, title, type_name) in candidates {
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

    pub(crate) fn filtered_candidates(
        &self,
        type_name: Option<&str>,
        glob: Option<&str>,
        properties: &[String],
        tags: &[String],
    ) -> Result<Vec<DocumentRow>> {
        let filters = parse_property_filters(properties)?;
        let mut candidates = self.index.list_documents()?;
        if let Some(type_name) = type_name {
            candidates.retain(|(_, _, candidate)| candidate.as_deref() == Some(type_name));
        }
        if let Some(glob) = glob {
            candidates.retain(|(path, _, _)| glob_match(glob, path));
        }
        if !filters.is_empty() || !tags.is_empty() {
            let all_props = self.index.all_document_properties()?;
            let empty_props = IndexMap::new();
            candidates.retain(|(path, _, _)| {
                let props = all_props.get(path).unwrap_or(&empty_props);
                matches_property_filters(props, &filters, tags)
            });
        }
        Ok(candidates)
    }

    pub(crate) fn fts_hits(&self, text: &str, universe: &HashSet<String>) -> Result<Vec<FtsHitRow>> {
        let node = parse_search(text).map_err(Error::Invalid)?;
        let mut text_hits = HashMap::new();
        let matched = self.evaluate_text_node(&node, universe, true, &mut text_hits)?;
        let mut out: Vec<FtsHitRow> = matched
            .into_iter()
            .filter(|path| universe.contains(path))
            .filter_map(|path| {
                let hit = text_hits.remove(&path)?;
                Some((path, hit.block_id, hit.text, hit.score))
            })
            .collect();
        out.sort_by(|left, right| {
            left.3
                .partial_cmp(&right.3)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left.0.cmp(&right.0))
                .then_with(|| left.1.cmp(&right.1))
        });
        Ok(out)
    }

    /// Evaluate the boolean search tree over document sets (negated leaves do
    /// not contribute snippets or scores).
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
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, ti));
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::FindQuery;
    use crate::backend::DataBackend;

    #[test]
    fn find_sorts_by_bm25_before_truncating_to_limit() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("notes")).unwrap();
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
