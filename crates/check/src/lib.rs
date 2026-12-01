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

use model::semantic_types::TypeId;
use model::semantic_types::Types;
use model::thir::Fact;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use source::SourceFile;
use source::Span;

/// Checks a program's declarations. Each module-scope declaration is
/// checked once, the first time anything asks for it. `modules` and
/// `module_checks` are indexed by `ModuleId`. `types`, `debug_types` and
/// `table_work` are those of `table`'s type table; every other module's
/// table is parked (`base::tables::OwnTable`).
pub struct Checker<'p> {
    pub modules: &'p [model::program::Module],
    pub module_checks: Vec<ModuleChecks>,
    /// Each module by its file's path.
    places: FxHashMap<&'p str, ModuleId>,
    pub types: Types,
    pub debug_types: TableDebugTypes,
    pub target: &'static Machine,
    table_work: TableWork,
    table: ModuleId,
    /// What each declaration's check found about its text, by
    /// declaration; `None` unless the checker is an editor's (`new`).
    facts: Option<FxHashMap<DefId, Vec<Fact>>>,
    /// Outermost first; the innermost's table is in use. A declaration
    /// asked for again while on it depends on itself.
    stack: Vec<Frame>,
}

/// What checking keeps by the type numbers of one table.
#[derive(Default)]
struct TableWork {
    interface_conformance: FxHashMap<(TypeId, TypeId), conformance::Conformance>,
    /// Keyed by the type's own module and its number there.
    brought: FxHashMap<(ModuleId, TypeId), TypeId>,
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
    /// Its own module, or for a copy or a compile-time body, the module
    /// it is made for.
    table: ModuleId,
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
    /// Its import path and the source files its imports resolved to.
    module_path: String,
    imports: Vec<String>,
    /// Taken from a compile before, not checked in this one.
    pub reused: bool,
    own_table: base::tables::OwnTable,
    /// Modules whose function bodies were needed to check or run const
    /// expressions in this table, including bodies of generic copies.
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

/// What a module's check can read of another module, named so that it
/// outlives a compile (`Checker::summary`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum SummaryKey {
    /// A declaration, by its path: `Point`, `Point::Sum`.
    Declaration(Box<str>),
    /// What a name stands for, or that nothing does: `utils`, `Point::Sum`.
    Name(Box<str>),
    /// Every name of the module (``) or of a type's functions (`Point::`).
    Names(Box<str>),
}

/// Where the check of one declaration is.
#[derive(Clone, Debug)]
pub(crate) enum State<T> {
    NotStarted, // or being checked: then it is in `Checker::stack`
    Done(T),
}

impl<'p> Checker<'p> {
    /// Nothing checked yet of `modules`, for `target`.
    pub fn new(
        modules: &'p [model::program::Module],
        target: &'static Machine,
        for_editor: bool,
    ) -> Checker<'p> {
        // The first module's table is in use; every other is made when first
        // used (`use_table`), unless a compile that reuses the module gives
        // it the one it kept (`reuse`).
        let module_checks = (0..modules.len())
            .map(|index| {
                let declarations = modules[index].entries.len();
                ModuleChecks {
                    file: modules[index].ast.file.clone(),
                    module_path: modules[index].path.clone(),
                    imports: modules[index]
                        .imports
                        .iter()
                        .map(|import| modules[import.module.index()].ast.file.path.clone())
                        .collect(),
                    reused: false,
                    own_table: base::tables::OwnTable::new(declarations),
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
            types: Types::new(target.pointer_bits),
            debug_types: TableDebugTypes::default(),
            target,
            table_work: TableWork::default(),
            table: ModuleId::from_index(0),
            facts: for_editor.then(FxHashMap::default),
            stack: Vec::new(),
        }
    }
}
