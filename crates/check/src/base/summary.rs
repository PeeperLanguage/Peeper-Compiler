//! What each result reads (`Read`), its fingerprints, and how a compile
//! settles the results a compile before kept: each group of results that
//! read each other is reused while its texts and the reads leaving it are
//! as they were, else checked again (docs/reuse-per-declaration.md, 3.2).

use std::hash::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::sync::Arc;

use arena::graphs;
use diagnostics::Diagnostic;
use diagnostics::NoteKind;
use ids::ConstArguments;
use ids::DeclarationCopy;
use ids::DefId;
use ids::ModuleId;
use model::editor_facts::Fact;
use model::entries;
use model::program::Module;
use model::semantic_types::Type;
use model::semantic_types::TypeId;
use model::thir::Symbol;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use source::Origin;
use source::Owner;
use source::Span;

use crate::Checker;
use crate::Checking;
use crate::Finding;
use crate::Kept;
use crate::ModuleChecks;
use crate::ModuleResolution;
use crate::Read;
use crate::Tables;
use crate::Use;
use crate::base::scope;

fn resolved_imports(modules: &[Module], module: ModuleId) -> impl Iterator<Item = &str> {
    modules[module.index()]
        .imports
        .iter()
        .map(|import| modules[import.module.index()].ast.file.path.as_str())
}

impl ModuleChecks {
    /// Whether the module `module` of `modules`, which this check of a
    /// compile before is of, resolves its imports otherwise now while its
    /// text is the same. Then no old check is reused: another module may
    /// hold copies checked with the old resolution.
    pub fn resolution_changed(&self, modules: &[Module], module: ModuleId) -> bool {
        let resolution = self
            .resolution
            .as_ref()
            .expect("a cached check is finished");
        let new = &modules[module.index()];
        resolution.path != new.path
            || (resolution
                .imports
                .iter()
                .map(String::as_str)
                .ne(resolved_imports(modules, module))
                && (Arc::ptr_eq(&self.file, &new.ast.file) || self.file.text == new.ast.file.text))
    }

    /// What an editor is told about the module's text, each fact with the
    /// result that found it; none unless the compile kept results.
    pub fn facts(&self) -> impl Iterator<Item = (Checking, &Fact)> {
        let results = self.results.iter();
        results.flat_map(|(&by, kept)| kept.facts.iter().map(move |fact| (by, fact)))
    }

    /// The declarations with a result this compile reused instead of
    /// checking it again.
    pub fn reused(&self) -> impl Iterator<Item = DefId> + '_ {
        let reused = self.results.iter().filter(|(_, kept)| kept.reused);
        reused.map(|(result, _)| result.definition())
    }

    /// The kept results in groups of those that read each other, each
    /// group after every group it reads: the order a later compile settles
    /// them in (`Checker::group_holds`). A read of another module names an
    /// earlier one, settled before, so only reads inside the module order
    /// them.
    pub fn kept_groups(&self) -> Vec<Vec<Checking>> {
        let mut results: Vec<Checking> = self.results.keys().copied().collect();
        // A fixed order, so the groups are the same every run.
        results.sort_by_key(|result| {
            let definition = result.definition();
            let arguments = result.copy().arguments.index();
            (
                definition.index,
                arguments,
                matches!(result, Checking::Body(_)),
            )
        });
        let place: FxHashMap<Checking, usize> = (results.iter().enumerate())
            .map(|(place, &result)| (result, place))
            .collect();
        let edges: Vec<Vec<usize>> = (results.iter())
            .map(|result| {
                let reads = self.results[result].reads.keys();
                reads
                    .filter_map(|read| place.get(&read.result()?).copied())
                    .collect()
            })
            .collect();
        let groups = graphs::groups(&edges);
        (groups.into_iter())
            .map(|group| group.into_iter().map(|place| results[place]).collect())
            .collect()
    }
}

impl Read {
    /// The result that gives what it reads: a declaration's face comes from
    /// its declaration's result, a function's loans from its body's. A name
    /// or a text comes from no result.
    fn result(&self) -> Option<Checking> {
        match *self {
            Read::Declaration(copy) => Some(Checking::Declaration(copy)),
            Read::Loans(copy) => Some(Checking::Body(copy)),
            Read::Body(_) | Read::Found(..) | Read::Name(..) | Read::Names(..) => None,
        }
    }
}

impl Tables {
    /// Starts building `result`: what is read is filed under it from now on,
    /// afresh, until `end_result`.
    pub(crate) fn begin_result(&mut self, result: Checking) {
        if self.records_reads {
            let module = self.result_module(result).index();
            let work = &mut self.work[module];
            work.reads.insert(result, FxHashSet::default());
        }
        self.building.push((self.stack.len(), result));
    }

    /// Ends the result begun last.
    pub(crate) fn end_result(&mut self) {
        self.building.pop();
    }

    /// The result being built, if any: the one begun last.
    pub(crate) fn building(&self) -> Option<Checking> {
        self.building.last().map(|&(_, result)| result)
    }

    /// Whether `result` was checked or reused in this compile.
    pub fn is_settled(&self, result: Checking) -> bool {
        let copy = result.copy();
        if copy.arguments != ConstArguments::NONE && !self.copies.contains_key(&copy) {
            return false; // not made or reused in this compile yet
        }
        let module = self.result_module(result).index();
        self.module_checks[module].results.contains_key(&result)
            || self.work[module].reads.contains_key(&result)
    }

    /// Records that the result being built read `read`. Only a result
    /// reads: a check settling kept results is not kept itself.
    fn read(&mut self, read: Read) {
        let Some(by) = self.building() else {
            return;
        };
        let module = self.result_module(by).index();
        let work = &mut self.work[module];
        if let Some(reads) = work.reads.get_mut(&by) {
            reads.insert(read);
        }
    }

    /// Records that the result being built read the face of `copy`.
    pub(crate) fn read_copy(&mut self, copy: DeclarationCopy) {
        self.read(Read::Declaration(copy));
    }

    /// Records that the body `by` read the loans of each function of
    /// `callees`, which its loan check reads. A copy's are the face of its
    /// generic, which a call reads already.
    pub fn read_loans(&mut self, by: Checking, callees: impl IntoIterator<Item = DeclarationCopy>) {
        let module = self.result_module(by).index();
        let work = &mut self.work[module];
        let Some(reads) = work.reads.get_mut(&by) else {
            return;
        };
        for callee in callees {
            if callee.arguments == ConstArguments::NONE {
                reads.insert(Read::Loans(callee));
            }
        }
    }
}

impl Checker<'_, '_> {
    /// Records that the result being built read the declaration `definition`.
    pub(crate) fn read_declaration(&mut self, definition: DefId) {
        let own = DeclarationCopy {
            definition,
            arguments: ConstArguments::NONE,
        };
        self.tables.read(Read::Declaration(own));
    }

    /// Records that the result being built looked up `name` of `owner` in
    /// `module`, found or not.
    pub(crate) fn read_name(&mut self, module: ModuleId, owner: scope::Owner, name: &str) {
        self.tables.read(Read::Name(module, owner, name.into()));
    }

    /// Records that the result being built looked up a name of `owner` in
    /// `module` and found the declaration `definition`: kept by its id, as
    /// most lookups find one.
    pub(crate) fn read_found(&mut self, module: ModuleId, owner: scope::Owner, definition: DefId) {
        self.tables.read(Read::Found(module, owner, definition));
    }

    /// Records that the result being built read every name of `owner` in
    /// `module`, as "did you mean" does.
    pub(crate) fn read_names(&mut self, module: ModuleId, owner: scope::Owner) {
        self.tables.read(Read::Names(module, owner));
    }

    /// Records that a run at compile time of the result being built used
    /// the body of `definition`.
    pub(crate) fn read_body(&mut self, definition: DefId) {
        self.tables.read(Read::Body(definition));
    }

    /// Finishes the check of `module`: each result it built keeps its reads
    /// with their fingerprints, everything read being settled now.
    pub fn finish_module(&mut self, module: ModuleId) {
        let reads = std::mem::take(&mut self.tables.work[module.index()].reads);
        for (result, keys) in reads {
            let text = self.text_fingerprint(result.definition());
            let places = self.found_places(module, result);
            let reads = (keys.into_iter())
                .map(|read| {
                    let fingerprint = self.fingerprint(&read);
                    (read, fingerprint)
                })
                .collect();
            let facts = (self.tables.facts.as_mut())
                .and_then(|facts| facts.remove(&result))
                .unwrap_or_default();
            let kept = Kept {
                text,
                places,
                reads,
                facts,
                reused: false,
            };
            (self.tables.module_checks[module.index()].results).insert(result, kept);
        }
        self.tables.module_checks[module.index()].resolution = Some(ModuleResolution {
            path: self.modules[module.index()].path.clone(),
            imports: resolved_imports(self.modules, module)
                .map(str::to_owned)
                .collect(),
        });
    }

    /// Whether the kept results `group` of `previous`, which read each
    /// other, still hold: none was settled in this compile, each one's
    /// declaration has the text it had and no cycle error, and each read
    /// leaving the group gives the fingerprint it gave. A declaration read
    /// that is not settled yet is checked first, for its face.
    pub fn group_holds(&mut self, previous: &ModuleChecks, group: &[Checking]) -> bool {
        let members: FxHashSet<Checking> = group.iter().copied().collect();
        for &member in group {
            let kept = &previous.results[&member];
            let cycle = (previous.findings.iter()).any(|finding| {
                finding.by == member && finding.diagnostic.code == diagnostics::CIRCULAR_DEPENDENCY
            });
            let modules = self.modules;
            let gone = (kept.places.iter()).any(|&(definition, _)| {
                (modules[definition.module.index()]
                    .declarations
                    .get(definition.index))
                .is_none()
            });
            // A copy with an error is made again: what its use reports, as a
            // false `where`, is worked out anew (`use_copy`).
            let failed_copy =
                (previous.copies.get(&member.copy())).is_some_and(|&ty| ty == TypeId::INVALID);
            if self.tables.is_settled(member)
                || kept.text != self.text_fingerprint(member.definition())
                || cycle
                || gone
                || failed_copy
            {
                return false;
            }
        }
        for &member in group {
            for (read, &fingerprint) in &previous.results[&member].reads {
                if read
                    .result()
                    .is_some_and(|result| members.contains(&result))
                {
                    continue;
                }
                if let Read::Declaration(copy) = *read
                    && !self.tables.is_settled(Checking::Declaration(copy))
                {
                    // Settling makes no copy: a reader of one not made yet
                    // is checked again, and makes it if it still uses it.
                    if copy.arguments != ConstArguments::NONE {
                        return false;
                    }
                    self.check_declaration(copy.definition);
                }
                if self.fingerprint(read) != fingerprint {
                    return false;
                }
            }
        }
        true
    }

    /// Takes `result` from `previous` whole: its type or constant, what it
    /// found, each place moved as its declaration moved since, and what it
    /// read. Only a fresh check finds a place anew.
    pub fn reuse_result(&mut self, previous: &ModuleChecks, result: Checking) {
        // A kept copy joins this compile's table, kept by the module whose
        // results are settled, before anything asks for its module.
        if let Checking::Declaration(copy) = result
            && copy.arguments != ConstArguments::NONE
        {
            let compiling = self.tables.compiling;
            self.tables
                .reuse_copy(copy, previous.copies[&copy], compiling);
        }
        let kept = &previous.results[&result];
        let shifts: Vec<(DefId, i64)> = (kept.places.iter())
            .map(|&(definition, then)| {
                let now = self.declaration_start(definition);
                (definition, i64::from(now) - i64::from(then))
            })
            .collect();
        let found = previous
            .findings
            .iter()
            .filter(|finding| finding.by == result);
        let found: Vec<Finding> = (found.cloned())
            .map(|mut finding| {
                move_places(&mut finding.diagnostic, &shifts);
                finding
            })
            .collect();
        let uses: Vec<Use> = (previous.uses.iter())
            .filter(|used| used.by == result)
            .cloned()
            .map(|mut used| {
                move_origin(&mut used.at, &shifts);
                used
            })
            .collect();
        let places = (kept.places.iter())
            .map(|&(definition, _)| (definition, self.declaration_start(definition)))
            .collect();
        let facts = (kept.facts.iter())
            .map(|&fact| {
                let mut at = Origin {
                    owner: Owner::Declaration(result.definition()),
                    span: fact.span,
                };
                move_origin(&mut at, &shifts);
                Fact {
                    span: at.span,
                    ..fact
                }
            })
            .collect();
        let kept = Kept {
            text: kept.text,
            places,
            reads: kept.reads.clone(),
            facts,
            reused: true,
        };
        let module = self.tables.result_module(result).index();
        let checks = &mut self.tables.module_checks[module];
        match result {
            Checking::Declaration(copy) if copy.arguments == ConstArguments::NONE => {
                checks
                    .found
                    .reuse_slot(&previous.found, copy.definition.index);
            }
            Checking::Declaration(copy) => {
                checks.copies.insert(copy, previous.copies[&copy]);
            }
            Checking::Body(_) => {}
        }
        checks.findings.extend(found);
        checks.uses.extend(uses);
        checks.results.insert(result, kept);
    }

    /// Each declaration a place of `result`'s findings in `module` is owned
    /// by, with where it begins now.
    fn found_places(&self, module: ModuleId, result: Checking) -> Vec<(DefId, u32)> {
        let checks = &self.tables.module_checks[module.index()];
        let found = checks
            .findings
            .iter()
            .filter(|finding| finding.by == result);
        let uses = checks.uses.iter().filter(|used| used.by == result);
        let used_at = uses.filter_map(|used| match used.at.owner {
            Owner::Declaration(definition) => Some(definition),
            Owner::File(_) => None,
        });
        let mut owners: Vec<DefId> = (found.flat_map(|finding| places_of(&finding.diagnostic)))
            .chain(used_at)
            .chain([result.definition()]) // its facts are in its own text
            .collect();
        owners.sort_by_key(|definition| (definition.module.index(), definition.index));
        owners.dedup();
        (owners.into_iter())
            .map(|definition| (definition, self.declaration_start(definition)))
            .collect()
    }

    /// Checks the declaration `definition` by its kind: its type, signature
    /// or value. A slot whose declaration is gone has none.
    pub fn check_declaration(&mut self, definition: DefId) {
        let module = &self.modules[definition.module.index()];
        let Some(entry) = module.declarations.get(definition.index) else {
            return;
        };
        let used_at = entry.name.span;
        match entry.kind {
            entries::EntryKind::Constant => _ = self.constant(definition, used_at),
            entries::EntryKind::Function(_) => _ = self.function_type(definition, used_at),
            _ => _ = self.declared_type(definition, used_at),
        }
    }

    /// Where `definition` begins now; 0 for a declaration that is gone.
    fn declaration_start(&self, definition: DefId) -> u32 {
        let module = &self.modules[definition.module.index()];
        (module.declarations.get(definition.index))
            .map_or(0, |entry| module.ast.decls.span(entry.declaration).start)
    }

    /// A hash of `definition`'s text as it is written now, its attributes'
    /// too, which its check reads (`check_attributes`), or of its absence.
    fn text_fingerprint(&self, definition: DefId) -> u64 {
        let module = &self.modules[definition.module.index()];
        let tree = &module.ast;
        let text = (module.declarations.get(definition.index)).map(|entry| {
            let metadata = tree.decls[entry.declaration].metadata();
            let attributes: Vec<&str> = (tree.children.lists.items(metadata.attributes))
                .map(|attribute| tree.file.slice(tree.children.attributes.span(attribute)))
                .collect();
            (
                attributes,
                tree.file.slice(tree.decls.span(entry.declaration)),
            )
        });
        let mut hasher = DefaultHasher::new();
        text.hash(&mut hasher);
        hasher.finish()
    }

    /// A hash of what `read` reads now.
    fn fingerprint(&self, read: &Read) -> u64 {
        match read {
            Read::Declaration(copy) => {
                let mut hasher = DefaultHasher::new();
                self.face(copy.definition).hash(&mut hasher);
                // A copy's own face is its type, in the table results are kept with.
                (self.tables.copies.get(copy))
                    .map(|copied| copied.ty)
                    .hash(&mut hasher);
                hasher.finish()
            }
            Read::Loans(copy) => self.demands.loans_fingerprint(copy.definition),
            Read::Body(definition) => self.text_fingerprint(*definition),
            Read::Found(module, owner, definition) => {
                let declared = &self.modules[definition.module.index()].declarations;
                let found = (declared.get(definition.index)).and_then(|entry| {
                    let file = &self.modules[definition.module.index()].ast.file;
                    let name = entry.name.text(file);
                    scope::name_of(self.modules, *module, *owner, name)
                });
                self.symbol_fingerprint(found)
            }
            Read::Name(module, owner, name) => {
                let found = scope::name_of(self.modules, *module, *owner, name);
                self.symbol_fingerprint(found)
            }
            Read::Names(module, owner) => {
                // A reader of the list may pick names by kind, as a
                // suggestion of a type does.
                let names = scope::names_of(self.modules, *module, *owner);
                let mut list: Vec<(&str, u64)> = names
                    .map(|(name, symbol)| (name, self.symbol_fingerprint(Some(symbol))))
                    .collect();
                list.sort_unstable();
                let mut hasher = DefaultHasher::new();
                list.hash(&mut hasher);
                hasher.finish()
            }
        }
    }

    /// A hash of which declaration or module a name stands for and that
    /// entry's text, or of its standing for nothing. The declaration's face
    /// is read apart, when the reader uses it (`Read::Declaration`).
    fn symbol_fingerprint(&self, symbol: Option<Symbol>) -> u64 {
        let modules = self.modules;
        let mut hasher = DefaultHasher::new();
        symbol
            .map(|symbol| std::mem::discriminant(&symbol))
            .hash(&mut hasher);
        match symbol {
            None => {}
            Some(Symbol::Module(import)) => {
                let target = import.resolve(modules).module;
                modules[target.index()].path.hash(&mut hasher);
            }
            Some(
                Symbol::Function(definition)
                | Symbol::Type(definition)
                | Symbol::Constant(definition),
            ) => {
                definition.hash(&mut hasher);
                let module = &modules[definition.module.index()];
                let entry = module.declarations.entry(definition.index);
                // Whether a prelude name is seen reads its entry
                // (`scope::prelude_shares`).
                entry.hash_text(&module.ast.file, &mut hasher);
            }
            // Its payload is the enum's face, which its reader reads apart.
            Some(Symbol::Case { owner, place }) => (owner, place).hash(&mut hasher),
            Some(_) => {
                unreachable!("a name read stands for a module, a declaration or a case")
            }
        }
        hasher.finish()
    }

    /// A hash of what a reader of the declaration `definition` sees of it:
    /// its slot, its entry, its checked type, value or members, or that it
    /// is gone. A reader keeps declarations by their slots (a `DefId` in a
    /// type). A type is fed by its id: results are reused only with the type
    /// table they were made in, where an id is one type. A declared type's
    /// id is its declaration, not what it holds, which its own face covers.
    /// A function's loans are its body's (`Read::Loans`).
    fn face(&self, definition: DefId) -> u64 {
        let module = &self.modules[definition.module.index()];
        let mut hasher = DefaultHasher::new();
        let Some(entry) = module.declarations.get(definition.index) else {
            return hasher.finish(); // gone: no slot, entry or type is hashed
        };
        let file = &module.ast.file;
        definition.index.hash(&mut hasher);
        entry.hash_text(file, &mut hasher);
        if let Some(ty) = self.checked_type(definition) {
            ty.hash(&mut hasher);
            let parts = match &self.tables.types[ty] {
                Type::Interface { methods, .. } => Some(&**methods),
                _ => self.tables.types.members(ty).map(|members| members.fields),
            };
            parts.hash(&mut hasher);
        }
        if let Some(constant) = self.checked_constant(definition) {
            constant.ty.hash(&mut hasher);
            constant.value.hash(&mut hasher);
        }
        hasher.finish()
    }
}

/// The declarations that own a place of `diagnostic`, a label's or a fix's.
fn places_of(diagnostic: &Diagnostic) -> impl Iterator<Item = DefId> + '_ {
    let fixes = diagnostic
        .notes
        .iter()
        .flat_map(|note| note.fixes())
        .map(|fix| &fix.at);
    let origins = diagnostic.labels.iter().map(|label| &label.at).chain(fixes);
    origins.filter_map(|origin| match origin.owner {
        Owner::Declaration(definition) => Some(definition),
        Owner::File(_) => None,
    })
}

/// Moves each place of `diagnostic` owned by a declaration of `shifts` by
/// that declaration's bytes. A place lies in its owner's text, so it stays
/// in the file.
fn move_places(diagnostic: &mut Diagnostic, shifts: &[(DefId, i64)]) {
    for label in &mut diagnostic.labels {
        move_origin(&mut label.at, shifts);
    }
    for note in &mut diagnostic.notes {
        if let NoteKind::Help(fixes) | NoteKind::Guess(fixes) = &mut note.kind {
            fixes
                .iter_mut()
                .for_each(|fix| move_origin(&mut fix.at, shifts));
        }
    }
}

/// Moves `origin`, when a declaration of `shifts` owns it, by that
/// declaration's bytes.
fn move_origin(origin: &mut Origin, shifts: &[(DefId, i64)]) {
    let Owner::Declaration(definition) = origin.owner else {
        return;
    };
    let Some(&(_, shift)) = shifts.iter().find(|&&(owner, _)| owner == definition) else {
        return;
    };
    let moved = |offset: u32| {
        let moved = i64::from(offset) + shift;
        usize::try_from(moved).expect("a place lies in its owner's text")
    };
    origin.span = Span::new(moved(origin.span.start), moved(origin.span.end));
}
