//! What a module's check reads of other modules, and what other modules can
//! read of it, each by a key that outlives a compile (`SummaryKey`), and the
//! rule by which a compile reuses a module's check: its reads all find the
//! fingerprints they found before (docs/compile-at-scale.md 6.3).
//!
//! A read is recorded for the table in use: a copy of another module's
//! generic, or a body run at compile time, is checked in the table of the
//! module that uses it, so what it reads is that module's read.

use std::hash::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::sync::Arc;

use model::DefId;
use model::ModuleId;
use model::entries;
use model::program::Module;
use model::semantic_types::Type;
use model::semantic_types::TypeId;
use model::thir::Symbol;
use rustc_hash::FxHashMap;

use crate::Checker;
use crate::ModuleChecks;
use crate::ModuleResolution;
use crate::State;
use crate::SummaryKey;
use crate::base::scope;
use crate::base::tables;

fn resolved_imports(modules: &[Module], module: ModuleId) -> impl Iterator<Item = &str> {
    modules[module.index()]
        .imports
        .iter()
        .map(|import| modules[import.module.index()].ast.file.path.as_str())
}

impl Checker<'_> {
    /// Records that the table in use read the declaration `definition`.
    pub(crate) fn read_declaration(&mut self, definition: DefId) {
        if definition.module != self.table {
            let path = model::program::declared_path(self.modules, definition);
            self.read(definition.module, SummaryKey::Declaration(path.into()));
        }
    }

    /// Records that the table in use looked up `name` of `owner` in
    /// `module`, found or not.
    pub(crate) fn read_name(&mut self, module: ModuleId, owner: scope::Owner, name: &str) {
        if module != self.table {
            self.read(module, SummaryKey::Name(self.owned(owner, name)));
        }
    }

    /// Records that the table in use read every name of `owner` in
    /// `module`, as "did you mean" does.
    pub(crate) fn read_names(&mut self, module: ModuleId, owner: scope::Owner) {
        if module != self.table {
            self.read(module, SummaryKey::Names(self.owned(owner, "")));
        }
    }

    /// Records that the table in use read `key` of `module`, with the
    /// fingerprint `module`'s summary gives it now: a module reads only
    /// modules before it, whose summaries are done.
    fn read(&mut self, module: ModuleId, key: SummaryKey) {
        let (earlier, rest) = self.module_checks.split_at_mut(self.table.index());
        let read = (earlier.get(module.index())).expect("a module reads only modules before it");
        let reads = &mut rest[0].reads;
        let path = &read.file.path;
        if !reads.contains_key(path) {
            reads.insert(path.clone(), FxHashMap::default());
        }
        let keys = reads.get_mut(path).expect("inserted above");
        keys.entry(key)
            .or_insert_with_key(|key| read.summary.get(key).copied());
    }

    /// Whether to discard old checks before reusing any module. The same
    /// text can acquire new imports, and another module's table may hold
    /// copies checked using the old resolution.
    pub fn resolution_changed(&self, previous: &[ModuleChecks]) -> bool {
        previous.iter().any(|old| {
            let Some(&module) = self.places.get(old.file.path.as_str()) else {
                return false;
            };
            let resolution = old.resolution.as_ref().expect("a cached check is finished");
            let new = &self.modules[module.index()];
            resolution.path != new.path
                || (resolution
                    .imports
                    .iter()
                    .map(String::as_str)
                    .ne(resolved_imports(self.modules, module))
                    && (Arc::ptr_eq(&old.file, &new.ast.file)
                        || old.file.text == new.ast.file.text))
        })
    }

    /// Takes `previous`, the check of `module` in a compile before, in place
    /// of this compile's, when it still holds: the module's text is the
    /// same, each of its reads finds the fingerprint it found, and the
    /// modules whose bodies its const expressions depend on and whose files
    /// its diagnostics point into are reused. Its type table comes too when
    /// `table_kept`: while it and every module before it have the places
    /// they had then, by which the table names modules and declarations.
    /// Gives whether it did. Asked once each module before it is done.
    pub fn reuse(
        &mut self,
        module: ModuleId,
        mut previous: ModuleChecks,
        table_kept: bool,
    ) -> bool {
        let index = module.index();
        let file = &self.modules[index].ast.file;
        // A file the loader kept is the same one, read again.
        if !Arc::ptr_eq(&previous.file, file) && previous.file.text != file.text {
            return false;
        }
        let place = |path: &str| (self.places.get(path)).filter(|place| place.index() < index);
        // A reused module's summary is the one its readers found.
        let reads_unchanged = previous.reads.iter().all(|(path, read)| {
            place(path).is_some_and(|place| {
                let checks = &self.module_checks[place.index()];
                checks.reused
                    || (read.iter())
                        .all(|(key, fingerprint)| checks.summary.get(key) == fingerprint.as_ref())
            })
        });
        // Const checking and evaluation depend on callee bodies, and each
        // diagnostic depends on the text of the files it points into.
        let reused = |path: &String| {
            *path == file.path
                || place(path).is_some_and(|place| self.module_checks[place.index()].reused)
        };
        let pointed = previous.diagnostics.iter().flat_map(|diagnostic| {
            let fixes = diagnostic.notes.iter().flat_map(|note| note.fixes());
            let labels = diagnostic.labels.iter().map(|label| &label.file);
            labels.chain(fixes.map(|fix| &fix.file))
        });
        let others_reused = (previous.const_body_dependencies.iter())
            .chain(pointed.map(|file| &file.path))
            .all(reused);
        if !reads_unchanged || !others_reused {
            return false;
        }
        previous.file = file.clone();
        previous.reused = true;
        if !table_kept {
            previous.own_table = tables::OwnTable::new(self.modules[index].declarations.slots());
        }
        self.module_checks[index] = previous;
        self.reuse_table(module);
        true
    }

    /// Finishes the check of `module`, its bodies checked: what other
    /// modules can read of it (`summary`). What it found stays whole, also
    /// what a module before it reported, so that what a reused module keeps
    /// depends on nothing another module found.
    pub fn finish_module(&mut self, module: ModuleId) {
        self.module_checks[module.index()].summary = self.summary(module);
        self.module_checks[module.index()].resolution = Some(ModuleResolution {
            path: self.modules[module.index()].path.clone(),
            imports: resolved_imports(self.modules, module)
                .map(str::to_owned)
                .collect(),
        });
    }

    /// What other modules can read of `module`, each with a fingerprint
    /// that changes when what they read does. Asked once its declarations
    /// are checked, while its table is in use. A name stands for what a
    /// lookup finds (`scope::name_of`); a path declared more than once, an
    /// error, changes with each of its declarations, so with the one a
    /// lookup finds; a name of a declaration changes with it.
    fn summary(&self, module: ModuleId) -> FxHashMap<SummaryKey, u64> {
        let modules = self.modules;
        let mut summary = FxHashMap::default();
        for (slot, _) in modules[module.index()].declarations.in_order() {
            let definition = DefId {
                module,
                index: slot,
            };
            let path = model::program::declared_path(modules, definition);
            let fingerprint = self.fingerprint(definition);
            (summary.entry(SummaryKey::Declaration(path.into())))
                .and_modify(|before| {
                    let mut hasher = DefaultHasher::new();
                    (*before, fingerprint).hash(&mut hasher);
                    *before = hasher.finish();
                })
                .or_insert(fingerprint);
        }
        let names = &modules[module.index()].names;
        let types =
            (names.functions.keys()).map(|&index| scope::Owner::Type(DefId { module, index }));
        for owner in std::iter::once(scope::Owner::Module).chain(types) {
            // Each name with what it stands for: a reader of the list may
            // pick names by kind, as a suggestion of a type does.
            let mut list: Vec<(&str, u64)> = Vec::new();
            for (name, symbol) in scope::names_of(modules, module, owner) {
                let mut hasher = DefaultHasher::new();
                std::mem::discriminant(&symbol).hash(&mut hasher);
                match symbol {
                    Symbol::Module(import) => {
                        let target = import.resolve(modules).module;
                        modules[target.index()].path.hash(&mut hasher);
                    }
                    Symbol::Function(definition)
                    | Symbol::Type(definition)
                    | Symbol::Constant(definition) => {
                        // Its declaration's fingerprint: whether a prelude
                        // name is seen reads its entry (`scope::prelude_shares`).
                        let path = model::program::declared_path(modules, definition);
                        summary[&SummaryKey::Declaration(path.into())].hash(&mut hasher);
                    }
                    _ => unreachable!("a module's names stand for modules and declarations"),
                }
                let fingerprint = hasher.finish();
                list.push((name, fingerprint));
                if scope::name_of(modules, module, owner, name) == Some(symbol) {
                    summary.insert(SummaryKey::Name(self.owned(owner, name)), fingerprint);
                }
            }
            list.sort_unstable();
            let mut hasher = DefaultHasher::new();
            list.hash(&mut hasher);
            summary.insert(SummaryKey::Names(self.owned(owner, "")), hasher.finish());
        }
        summary
    }

    /// `name` among the names of `owner`, as a key: `name` of a module's
    /// own, `Point::name` of a type's functions.
    fn owned(&self, owner: scope::Owner, name: &str) -> Box<str> {
        match owner {
            scope::Owner::Module => name.into(),
            scope::Owner::Type(owner) => {
                let owner = model::program::declared_text(self.modules, owner);
                format!("{owner}::{name}").into()
            }
        }
    }

    /// A hash of what another module can read of the declaration
    /// `definition`, of the module whose table is in use: its slot, its
    /// entry, its checked type, value or members, and a function's loan
    /// summary. A reader keeps declarations by their slots (a `DefId` in
    /// its table, an editor's facts). Loads that follow each other keep a
    /// declaration's slot wherever it moves in its file, but a program
    /// loaded afresh numbers slots in source order.
    /// Another declaration it names is fed by its path, not by what it
    /// holds, which its own fingerprint covers.
    fn fingerprint(&self, definition: DefId) -> u64 {
        let module = &self.modules[definition.module.index()];
        let entry = module.declarations.entry(definition.index);
        let file = &module.ast.file;
        let mut hasher = DefaultHasher::new();
        definition.index.hash(&mut hasher);
        entry.hash_text(file, &mut hasher);
        // Another module's use builds a copy of a generic function or type
        // from its text.
        if !entry.copy_parameters.is_empty() {
            file.slice(module.ast.decls.span(entry.declaration))
                .hash(&mut hasher);
        }
        if let entries::EntryKind::Function(_) = entry.kind {
            // Without a summary, as when the body has an error, callers lend
            // what the signature names; with one they may lend less.
            let checked = &self.module_checks[definition.module.index()];
            let summary = match &checked.loan_summaries[definition.index as usize] {
                State::Done(summary) => summary.as_ref(),
                State::NotStarted => None,
            };
            summary.hash(&mut hasher);
        }
        if let Some(ty) = self.checked_type(definition) {
            self.hash_type(ty, &mut hasher);
            // `hash_type` stops at a declared type's name.
            let parts = match &self.types[ty] {
                Type::Interface { methods, .. } => Some(&**methods),
                ty => ty.members().map(|members| members.fields),
            };
            for &part in parts.into_iter().flatten() {
                self.hash_type(part, &mut hasher);
            }
        }
        if let Some(constant) = self.checked_constant(definition) {
            self.hash_type(constant.ty, &mut hasher);
            constant.value.hash(&mut hasher);
        }
        hasher.finish()
    }

    /// Feeds `ty` to `hasher` by what it is (`Types::hash`): a declared type
    /// by its module's path and its name.
    fn hash_type(&self, ty: TypeId, hasher: &mut DefaultHasher) {
        let modules = self.modules;
        self.types.hash(ty, hasher, |definition, hasher| {
            modules[definition.module.index()].path.hash(hasher);
            model::program::declared_text(modules, definition).hash(hasher);
        });
    }
}
