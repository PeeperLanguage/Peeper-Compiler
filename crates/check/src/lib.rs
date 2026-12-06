//! Semantic analysis: what each name means, the type of each expression and
//! the value of each constant, built into THIR in one walk per body
//! (docs/ir-design.md). It starts with each module's scope.

mod base;
mod concepts;
mod conformance;
mod declaration;
mod expression;
pub mod fold;
mod functions;
pub mod generics;
mod statement;

#[cfg(test)]
mod testing;

use std::sync::Arc;

use arena::Id;
use base::scope;
use diagnostics::Diagnostic;
use eval::interpreter;
use model::ConstArguments;
use model::DeclarationCopy;
use model::DefId;
use model::ModuleId;
use model::constant;
use model::thir;

use model::editor_facts::Fact;
use model::semantic_types::TypeId;
use model::semantic_types::Types;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use source::SourceFile;
use source::Span;

/// The tables a compile's checks fill: what each declaration's check
/// found, by module, the one type table of every module, which a compile
/// that reuses this one's results starts from (`into_checks_and_types`),
/// and what the checks under way hold. The session owns them; a `Checker`
/// borrows them for each request.
pub struct Tables<'p> {
    pub module_checks: Vec<ModuleChecks>,
    /// Each module by its file's path.
    places: FxHashMap<&'p str, ModuleId>,
    pub types: Types,
    /// What each module's check works out on its way, by module.
    work: Vec<TableWork>,
    /// The module whose check is running: what it reads and the copies it
    /// makes are its, though a declaration of another module may be
    /// checked for it.
    checking: ModuleId,
    /// What each declaration's check found about its text, by
    /// declaration; `None` unless the tables are an editor's (`new`).
    facts: Option<FxHashMap<DefId, Vec<Fact>>>,
    /// Outermost first. A declaration asked for again while on it depends
    /// on itself.
    stack: Vec<Frame>,
}

/// Checks a program's declarations, each module-scope one once, the first
/// time anything asks for it, into the session's `tables`. `modules` and
/// the tables' module checks are indexed by `ModuleId`. It keeps nothing
/// between requests: what a check needs of the phases after it, it asks
/// the session (`demands`).
pub struct Checker<'s, 'p> {
    pub modules: &'p [model::program::Module],
    tables: &'s mut Tables<'p>,
    demands: &'s mut dyn Demands<'p>,
}

/// What a check asks of the session that runs it.
pub trait Demands<'p> {
    /// The value of `expression` of `body`, checked for `definition`, run
    /// at compile time with the given `captures` and `temporaries`
    /// (`thir::Body::expression_variables`), through `tables`. `Ok(None)`
    /// when what stopped it is reported already.
    fn evaluate(
        &mut self,
        tables: &mut Tables<'p>,
        definition: DefId,
        body: &thir::Body,
        expression: Id<thir::Expr>,
        captures: &[Id<thir::Variable>],
        temporaries: &[Id<thir::Variable>],
    ) -> Result<Option<constant::Value>, interpreter::Failure>;

    /// A fingerprint of what callers know of the function `function`'s
    /// loans, which changes when that does.
    fn loans_fingerprint(&self, function: DefId) -> u64;
}

/// What one module's check works out on its way, by type and by copy, not
/// kept for the next compile. Each module makes the copies it uses, so it
/// records what they read and reports what they find.
#[derive(Default)]
struct TableWork {
    interface_conformance: FxHashMap<(TypeId, TypeId), conformance::Conformance>,
    /// Each type whose declarations the module has read (`read_types`), so
    /// each is walked once.
    read_types: FxHashSet<TypeId>,
    copies: FxHashMap<DeclarationCopy, generics::copies::Copied>,
    /// Exact types without a checked `where` or a scheduled body.
    deferred_signatures: FxHashMap<DeclarationCopy, TypeId>,
    /// Not built yet, in the order made.
    copies_to_build: Vec<DeclarationCopy>,
    /// A struct given an open type has no copy to hold its field types.
    open_struct_fields: FxHashMap<DeclarationCopy, Box<[TypeId]>>,
    /// No copy grown from these is built any more: each nesting level
    /// could double the copies.
    roots_too_deep: FxHashSet<DeclarationCopy>,
}

/// A declaration being checked.
struct Frame {
    definition: DefId,
    /// A copy's arguments; in a generic declaration's own check, its type
    /// parameters themselves; else `ConstArguments::NONE`.
    arguments: ConstArguments,
    used_at: Span,
    /// False for a body built only to run at compile time, and for a
    /// `const` parameter's type read again for a call.
    records_facts: bool,
}

/// What checking one module found, kept between compiles: a compile that
/// reuses the module takes it whole (`Checker::reuse`).
pub struct ModuleChecks {
    /// Its path names the module in the next compile.
    pub file: Arc<SourceFile>,
    /// Set when this check is finished for reuse.
    resolution: Option<ModuleResolution>,
    /// Taken from a compile before, not checked in this one.
    pub reused: bool,
    found: base::found::Found,
    /// Modules whose function bodies were needed to check or run its const
    /// expressions, including bodies of generic copies.
    const_body_dependencies: Vec<String>,
    /// What its check read of each module before it, by that module's
    /// path: each key with the fingerprint it had, `None` when it named
    /// nothing.
    reads: FxHashMap<String, FxHashMap<SummaryKey, Option<u64>>>,
    summary: FxHashMap<SummaryKey, u64>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Stable identities of a module and the files its imports resolved to.
struct ModuleResolution {
    path: String,
    imports: Box<[String]>,
}

/// What a module's check can read of another module, named by the ids an
/// editor's loads keep, so that it outlives a compile (`Checker::summary`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum SummaryKey {
    Declaration(DefId),
    /// What a name of the owner stands for, or that nothing does: `utils`
    /// of the module, `Sum` of `Point`.
    Name(scope::Owner, Box<str>),
    /// Every name of the owner: the module's, or a type's functions.
    Names(scope::Owner),
}

/// Where the check of one declaration is.
#[derive(Clone, Debug)]
pub(crate) enum State<T> {
    NotStarted, // or being checked: then it is in `Checker::stack`
    Done(T),
}

impl<'p> Tables<'p> {
    /// Nothing checked yet of `modules`, in the type table `types`, for its
    /// target: a new one, or the one an earlier compile of the program kept,
    /// whose results this compile may reuse.
    pub fn new(
        modules: &'p [model::program::Module],
        types: Types,
        for_editor: bool,
    ) -> Tables<'p> {
        let module_checks = (0..modules.len())
            .map(|index| {
                let declarations = modules[index].declarations.slots();
                ModuleChecks {
                    file: modules[index].ast.file.clone(),
                    resolution: None,
                    reused: false,
                    found: base::found::Found::new(declarations),
                    const_body_dependencies: Vec::new(),
                    reads: FxHashMap::default(),
                    summary: FxHashMap::default(),
                    diagnostics: Vec::new(),
                }
            })
            .collect();
        let places = (modules.iter().enumerate())
            .map(|(index, module)| (module.ast.file.path.as_str(), ModuleId::from_index(index)))
            .collect();
        Tables {
            module_checks,
            places,
            types,
            work: (0..modules.len()).map(|_| TableWork::default()).collect(),
            checking: ModuleId::from_index(0),
            facts: for_editor.then(FxHashMap::default),
            stack: Vec::new(),
        }
    }
}

impl Tables<'_> {
    /// The module whose check is running: a copy it makes is its own.
    pub fn checking(&self) -> ModuleId {
        self.checking
    }

    /// Whether the declaration of `copy`, or the copy itself, is being
    /// checked: a run that calls it would depend on itself.
    pub fn is_checking(&self, copy: DeclarationCopy) -> bool {
        self.stack.iter().any(|frame| frame.copy() == copy)
    }

    /// Whether the module being checked made `copy`, a copy of a
    /// declaration with type or `const` parameters: one with an error is
    /// not kept.
    pub fn made_copy(&self, copy: DeclarationCopy) -> bool {
        self.work[self.checking.index()].copies.contains_key(&copy)
    }
}

impl<'s, 'p> Checker<'s, 'p> {
    /// Checks of `modules` into `tables`, asking `demands` for what only
    /// the phases after checking give.
    pub fn new(
        modules: &'p [model::program::Module],
        tables: &'s mut Tables<'p>,
        demands: &'s mut dyn Demands<'p>,
    ) -> Checker<'s, 'p> {
        Checker {
            modules,
            tables,
            demands,
        }
    }
}
