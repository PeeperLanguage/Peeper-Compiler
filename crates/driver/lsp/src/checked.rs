//! What the last check found, kept for the next one and for requests: the
//! compile results, and each module's facts by name.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;

use editor::facts;
use lsp_types::CodeAction;

use crate::host;

/// What the server keeps of a program between checks.
#[derive(Default)]
pub(crate) struct Checked {
    pub(crate) results: compile::Results, // reused by the next compile
    pub(crate) published: HashSet<PathBuf>, // the files last given diagnostics
    pub(crate) found: editor::Found,      // what definition and hover read
    pub(crate) fix_all: HashMap<PathBuf, CodeAction>, // each file's sure fixes, as of the last check
}
impl Checked {
    /// Compiles `program` again, reusing what the last compile found, and
    /// keeps the facts of each module's text and the names of its
    /// constants: a module the compile reused gave no facts, and the facts
    /// found before still fit it; a module checked again gets its new facts.
    pub(crate) fn recompile(&mut self, program: &model::program::Program) {
        let mut found: HashMap<PathBuf, Vec<facts::CachedFact>> = HashMap::new();
        let previous = std::mem::take(&mut self.results);
        let mut cache_facts = |output: compile::Output| {
            let (file, facts) = editor::facts::output_facts(program, output);
            found.entry(file).or_default().extend(facts);
        };
        // shortcut: the editor checks for the host, so a `usize` constant that
        // fits it but not a `-target i686-linux` build is reported only by that
        // build; check for a project's target when a project can name one.
        self.results = compile::run(
            program,
            host(),
            previous,
            compile::Options {
                record_facts: true,
                ..compile::Options::default()
            },
            &mut cache_facts,
        );
        let reused: HashSet<&Path> = self
            .results
            .reused()
            .map(|file| Path::new(&file.path))
            .collect();
        self.found
            .facts
            .retain(|file, _| reused.contains(file.as_path()));
        self.found.facts.extend(found);
    }
}
