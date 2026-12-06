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

use base::scope;
use diagnostics::Diagnostic;
use flow::loans::LoanSummary;
use functions::bodies;
use lower::TableDebugTypes;
use model::ConstArguments;
use model::DeclarationCopy;
use model::DefId;
use model::ModuleId;
use model::machine::Machine;
use model::mir;

use model::editor_facts::Fact;
use model::semantic_types::TypeId;
use model::semantic_types::Types;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use source::SourceFile;
use source::Span;

/// Checks a program's declarations. Each module-scope declaration is
/// checked once, the first time anything asks for it. `modules` and
/// `module_checks` are indexed by `ModuleId`. `types` is the one type table
/// of every module, which a compile that reuses this one's results starts
/// from (`into_checks_and_types`).
pub struct Checker<'p> {
    pub modules: &'p [model::program::Module],
    pub module_checks: Vec<ModuleChecks>,
    /// Each module by its file's path.
    places: FxHashMap<&'p str, ModuleId>,
    pub types: Types,
    pub debug_types: TableDebugTypes,
    pub target: &'static Machine,
    /// What each module's check works out on its way, by module.
    work: Vec<TableWork>,
    /// The module whose check is running: what it reads and the copies it
    /// makes are its, though a declaration of another module may be
    /// checked for it.
    checking: ModuleId,
    /// What each declaration's check found about its text, by
    /// declaration; `None` unless the checker is an editor's (`new`).
    facts: Option<FxHashMap<DefId, Vec<Fact>>>,
    /// Outermost first. A declaration asked for again while on it depends
    /// on itself.
    stack: Vec<Frame>,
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
    built_bodies: FxHashMap<DeclarationCopy, bodies::Built>,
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
    /// Bodies whose loan check waits for a body they call.
    waiting_loan_checks: Vec<(DeclarationCopy, mir::Body)>,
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
    /// By declaration place; `Done(None)` when no summary will come (no
    /// body, or an error first).
    loan_summaries: Vec<State<Option<LoanSummary>>>,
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

impl<'p> Checker<'p> {
    /// Nothing checked yet of `modules`, for `target`.
    /// Nothing checked yet of `modules`, for `target`, in the type table
    /// `types`: a new one, or the one an earlier compile of the program
    /// kept, whose results this compile may reuse.
    pub fn new(
        modules: &'p [model::program::Module],
        target: &'static Machine,
        types: Types,
        for_editor: bool,
    ) -> Checker<'p> {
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
                    loan_summaries: vec![State::NotStarted; declarations],
                }
            })
            .collect();
        let places = (modules.iter().enumerate())
            .map(|(index, module)| (module.ast.file.path.as_str(), ModuleId::from_index(index)))
            .collect();
        Checker {
            modules,
            module_checks,
            places,
            types,
            debug_types: TableDebugTypes::default(),
            target,
            work: (0..modules.len()).map(|_| TableWork::default()).collect(),
            checking: ModuleId::from_index(0),
            facts: for_editor.then(FxHashMap::default),
            stack: Vec::new(),
        }
    }
}
