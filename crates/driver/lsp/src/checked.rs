//! What the last check of a program found, kept for the next one and for
//! requests.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;

use lsp_types::CodeAction;

/// What the server keeps of a program between checks.
#[derive(Default)]
pub(crate) struct Checked {
    pub(crate) results: compile::Results, // reused by the next compile
    pub(crate) published: HashSet<PathBuf>, // the files last given diagnostics
    /// The program as last checked, whose trees the next load keeps while
    /// their text is the same; definition and hover check it.
    pub(crate) program: Option<model::program::Program>,
    pub(crate) fix_all: HashMap<PathBuf, CodeAction>, // each file's sure fixes, as of the last check
}
