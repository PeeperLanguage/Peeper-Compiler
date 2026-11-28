//! What a module's check reads of other modules, and what other modules can
//! read of it, each by a key that outlives a compile (`SummaryKey`). A
//! compile reuses a module whose reads all find the fingerprints they found
//! before (docs/compile-at-scale.md 6.3).
//!
//! A read is recorded for the table in use: a copy of another module's
//! generic, or a body run at compile time, is checked in the table of the
//! module that uses it, so what it reads is that module's read.

use std::collections::HashMap;
use std::hash::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;

use model::DefId;
use model::ModuleId;
use model::entries;
use model::semantic_types::Type;
use model::semantic_types::TypeId;
use model::thir::Symbol;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

use crate::Checker;
use crate::State;
use crate::SummaryKey;
use crate::base::scope;
use crate::base::scope::Owner;

/// What one module's check read of other modules.
#[derive(Default)]
pub(crate) struct Reads {
    declarations: FxHashSet<DefId>,
    /// Each name looked up, found or not.
    names: FxHashMap<(ModuleId, Owner), FxHashSet<Box<str>>>,
    /// Each list of names read whole, as "did you mean" does.
    lists: FxHashSet<(ModuleId, Owner)>,
}

impl Checker<'_> {
    /// Records that the table in use read the declaration `definition`.
    pub(crate) fn read_declaration(&mut self, definition: DefId) {
        if definition.module != self.table {
            let reads = &mut self.module_checks[self.table.index()].reads;
            reads.declarations.insert(definition);
        }
    }

    /// Records that the table in use looked up `name` of `owner` in `module`.
    pub(crate) fn read_name(&mut self, module: ModuleId, owner: Owner, name: &str) {
        if module == self.table {
            return;
        }
        let reads = &mut self.module_checks[self.table.index()].reads;
        let names = reads.names.entry((module, owner)).or_default();
        if !names.contains(name) {
            names.insert(name.into());
        }
    }

    /// Records that the table in use read every name of `owner` in `module`.
    pub(crate) fn read_names(&mut self, module: ModuleId, owner: Owner) {
        if module != self.table {
            let reads = &mut self.module_checks[self.table.index()].reads;
            reads.lists.insert((module, owner));
        }
    }

    /// What the check of `module` read of other modules, each with the
    /// module it read. For an editor, the order of each module it read
    /// anything of too: its facts name that module's declarations by their
    /// places (`editor`'s `CachedKind::Declaration`).
    pub fn reads(&self, module: ModuleId) -> Vec<(ModuleId, SummaryKey)> {
        let reads = &self.module_checks[module.index()].reads;
        let declarations = (reads.declarations.iter()).map(|&definition| {
            let path = model::program::declared_path(self.modules, definition);
            (definition.module, SummaryKey::Declaration(path.into()))
        });
        let names = reads.names.iter().flat_map(|(&(read, owner), names)| {
            (names.iter()).map(move |name| (read, SummaryKey::Name(self.owned(owner, name))))
        });
        let lists = (reads.lists.iter())
            .map(|&(read, owner)| (read, SummaryKey::Names(self.owned(owner, ""))));
        let mut found: Vec<(ModuleId, SummaryKey)> =
            declarations.chain(names).chain(lists).collect();
        if self.for_editor {
            let read: FxHashSet<ModuleId> = found.iter().map(|&(read, _)| read).collect();
            found.extend(read.into_iter().map(|read| (read, SummaryKey::Order)));
        }
        found
    }

    /// What other modules can read of `module`, each with a fingerprint
    /// that changes when what they read does. Asked once its declarations
    /// are checked, while its table is in use. A name declared again keeps
    /// its first meaning, as a lookup finds it; a name of a declaration
    /// changes with it.
    pub fn summary(&self, module: ModuleId) -> HashMap<SummaryKey, u64> {
        let modules = self.modules;
        let mut summary = HashMap::new();
        let mut order = DefaultHasher::new();
        for index in 0..modules[module.index()].entries.len() {
            let definition = DefId {
                module,
                index: index as u32,
            };
            let path = model::program::declared_path(modules, definition);
            path.hash(&mut order);
            (summary.entry(SummaryKey::Declaration(path.into())))
                .or_insert_with(|| self.fingerprint(definition));
        }
        summary.insert(SummaryKey::Order, order.finish());
        let names = &modules[module.index()].names;
        let types = (names.functions.keys()).map(|&index| Owner::Type(DefId { module, index }));
        for owner in std::iter::once(Owner::Module).chain(types) {
            let mut list: Vec<&str> = Vec::new();
            for (name, symbol) in scope::names_of(modules, module, owner) {
                list.push(name);
                let mut hasher = DefaultHasher::new();
                std::mem::discriminant(&symbol).hash(&mut hasher);
                match symbol {
                    Symbol::Module(target) => modules[target.index()].path.hash(&mut hasher),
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
                (summary.entry(SummaryKey::Name(self.owned(owner, name))))
                    .or_insert(hasher.finish());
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
    fn owned(&self, owner: Owner, name: &str) -> Box<str> {
        match owner {
            Owner::Module => name.into(),
            Owner::Type(owner) => {
                let owner = model::program::declared_text(self.modules, owner);
                format!("{owner}::{name}").into()
            }
        }
    }

    /// A hash of what another module can read of the declaration
    /// `definition`, of the module whose table is in use: its entry, its
    /// checked type, value or members, and a function's loan summary.
    /// Another declaration it names is fed by its path, not by what it
    /// holds, which its own fingerprint covers.
    fn fingerprint(&self, definition: DefId) -> u64 {
        let module = &self.modules[definition.module.index()];
        let entry = &module.entries[definition.index as usize];
        let file = &module.ast.file;
        let mut hasher = DefaultHasher::new();
        entry.hash_text(file, &mut hasher);
        // Another module's use builds a copy of a generic function or type
        // from its text.
        if !entry.copy_parameters.is_empty() {
            file.slice(entry.declaration).hash(&mut hasher);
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
