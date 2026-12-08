//! What the last check of a program found, kept for the next one and for
//! requests.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;

use lsp_types::CodeAction;

/// What the server keeps of a program between checks.
pub(crate) struct Checked {
    pub(crate) results: compile::Results, // last compile, kept across failed loads for reuse
    pub(crate) published: HashSet<PathBuf>, // the files last given diagnostics
    /// Latest load, even if uncheckable. Requests use this graph, and the
    /// next load keeps its trees where the text is unchanged.
    pub(crate) program: Option<model::program::Program>,
    pub(crate) fix_all: HashMap<PathBuf, CodeAction>, // each file's sure fixes, as of the last check
}

impl Default for Checked {
    /// Nothing checked yet; each check's results are kept for the next.
    fn default() -> Checked {
        Checked {
            results: compile::Results::reusable(),
            published: HashSet::new(),
            program: None,
            fix_all: HashMap::new(),
        }
    }
}
