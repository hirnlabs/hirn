//! `mv` and inbound link rewriting.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::backend::{DataBackend, project_documents};
use crate::error::Result;
use crate::tier1::links::rewrite_snapshot;
use crate::types::DocPath;

pub use crate::tier1::links::LinkRewrite;

/// Plan or result of moving one document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveReport {
    /// Source path.
    pub from: String,
    /// Destination path.
    pub to: String,
    /// Inbound link rewrites.
    pub rewrites: Vec<LinkRewrite>,
    /// Ambiguous or skipped link targets.
    pub warnings: Vec<String>,
    /// New type, when the destination changes type folders.
    pub new_type: Option<String>,
    /// True when the move was written.
    pub applied: bool,
}

impl DataBackend {
    /// Move one document and rewrite every inbound link.
    ///
    /// `apply == false` returns the plan without touching any file. Ambiguous
    /// bare-stem links are reported in `warnings` and left untouched.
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
            if rewritten != snapshot {
                rewritten_docs.push((doc, rewritten));
            }
        }

        if apply {
            for (doc, rewritten) in rewritten_docs {
                self.load(&doc)?;
                for block in &rewritten.blocks {
                    self.open_doc(&doc)?
                        .set_block_text(&block.id, &block.text)?;
                }
                for (key, value) in &rewritten.frontmatter {
                    self.open_doc(&doc)?.set_property(key, value)?;
                }
                self.flush(&doc)?;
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
