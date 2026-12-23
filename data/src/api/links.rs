//! `mv` and inbound link rewriting.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::backend::{DataBackend, project_documents};
use crate::error::Result;
use crate::tier1::links::rewrite_snapshot;
use crate::types::DocPath;

pub use crate::tier1::links::LinkRewrite;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveReport {
    pub from: String,
    pub to: String,
    pub rewrites: Vec<LinkRewrite>,
    pub warnings: Vec<String>,
    pub new_type: Option<String>,
    pub applied: bool,
}

impl DataBackend {
    /// Move a document and rewrite inbound links. Ambiguous bare-stem links
    /// are reported in `warnings` and left untouched.
    pub fn move_with_links(
        &mut self,
        from: &DocPath,
        to: &DocPath,
        apply: bool,
    ) -> Result<MoveReport> {
        self.check_move_paths(from, to)?;
        let source_type = self.type_for(from);
        let target_type = self
            .resolve_folder_for_dir(to.parent_dir())
            .map(|folder| folder.name);
        let new_type = target_type.filter(|target| source_type.as_ref() != Some(target));

        let mut stem_counts: HashMap<String, usize> = HashMap::new();
        let mut files = Vec::new();
        for doc in project_documents(&self.root)? {
            *stem_counts
                .entry(doc.stem().to_ascii_lowercase())
                .or_default() += 1;
            if doc != *from {
                files.push(doc);
            }
        }

        let mut rewrites = Vec::new();
        let mut warnings = Vec::new();
        let mut rewritten_docs = Vec::new();
        for doc in files {
            let snapshot = self.snapshot_readonly(&doc)?;
            let (rewritten, mut changes, mut doc_warnings) =
                rewrite_snapshot(&snapshot, from, to, &doc, &stem_counts);
            rewrites.append(&mut changes);
            warnings.append(&mut doc_warnings);
            let changed_blocks: Vec<(crate::types::BlockId, String)> = snapshot
                .blocks
                .iter()
                .zip(&rewritten.blocks)
                .filter(|(old, new)| old.text != new.text)
                .map(|(_, new)| (new.id.clone(), new.text.clone()))
                .collect();
            let changed_props: Vec<(String, crate::types::PropertyValue)> = snapshot
                .frontmatter
                .iter()
                .zip(&rewritten.frontmatter)
                .filter(|(old, new)| old.1 != new.1)
                .map(|(_, (k, v))| (k.clone(), v.clone()))
                .collect();
            if !changed_blocks.is_empty() || !changed_props.is_empty() {
                rewritten_docs.push((doc, changed_blocks, changed_props));
            }
        }

        if apply {
            for (doc, changed_blocks, changed_props) in rewritten_docs {
                let was_open = self.open.contains_key(&doc);
                self.load(&doc)?;
                {
                    let document = self.open_doc(&doc)?;
                    for (id, text) in &changed_blocks {
                        document.set_block_text(id, text)?;
                    }
                    for (key, value) in &changed_props {
                        document.set_property(key, value)?;
                    }
                }
                if changed_blocks.is_empty() {
                    self.flush_frontmatter(&doc)?;
                } else {
                    self.flush(&doc)?;
                }
                if !was_open {
                    self.release(&doc);
                }
            }
            self.move_document(from, to, new_type.clone())?;
        }

        Ok(MoveReport {
            from: from.to_string(),
            to: to.to_string(),
            rewrites,
            warnings,
            new_type: new_type.map(|name| name.to_string()),
            applied: apply,
        })
    }
}
