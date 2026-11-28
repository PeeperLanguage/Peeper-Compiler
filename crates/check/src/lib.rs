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
use model::semantic_types::ImplementationId;
use model::semantic_types::TypeId;
use model::semantic_types::Types;
use model::thir::Fact;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use source::Span;

/// Checks a program's declarations. Each module-scope declaration is
/// checked once, the first time anything asks for it. `modules` and
/// `module_checks` are indexed by `ModuleId`. `types`, `debug_types` and
/// `table_work` are those of `table`'s type table; every other module's
/// table is parked (`base::tables::OwnTable`).
pub struct Checker<'p> {
    pub modules: &'p [model::program::Module],
    pub module_checks: Vec<ModuleChecks>,
    pub types: Types,
    pub debug_types: TableDebugTypes,
    pub target: &'static Machine,
    table_work: TableWork,
    table: ModuleId,
    for_editor: bool,
    /// Outermost first; the innermost's table is in use. A declaration
    /// asked for again while on it depends on itself.
    stack: Vec<Frame>,
}

/// What checking keeps by the type numbers of one table.
#[derive(Default)]
struct TableWork {
    known_implementations: FxHashMap<(TypeId, TypeId), ImplementationId>,
    /// Keyed by the type's own module and its number there.
    brought: FxHashMap<(ModuleId, TypeId), TypeId>,
    built_bodies: FxHashMap<DeclarationCopy, bodies::Built>,
    copies: FxHashMap<DeclarationCopy, generics::copies::Copied>,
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

/// One module's type table and what its check found there, kept between
/// compiles (`Checker::into_tables`, `Checker::reuse_table`); only the
/// checker reads it.
pub struct KeptTable(base::tables::OwnTable);

/// What checking one module found so far.
pub struct ModuleChecks {
    own_table: base::tables::OwnTable,
    /// The modules whose functions its constants run at compile time,
    /// whose bodies no interface holds.
    pub ran_modules: Vec<ModuleId>,
    facts: FxHashMap<DefId, Vec<Fact>>,
    reads: base::summary::Reads,
    pub diagnostics: Vec<Diagnostic>,
    /// By declaration place; `Done(None)` when no summary will come (no
    /// body, or an error first). A compile that reuses the module puts
    /// them back.
    pub loan_summaries: Vec<State<Option<LoanSummary>>>,
}

/// What a module's check can read of another module, named so that it
/// outlives a compile (`Checker::summary`, `Checker::reads`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SummaryKey {
    /// A declaration, by its path: `Point`, `Point::Sum`.
    Declaration(Box<str>),
    /// What a name stands for, or that nothing does: `utils`, `Point::Sum`.
    Name(Box<str>),
    /// Every name of the module (``) or of a type's functions (`Point::`).
    Names(Box<str>),
}

/// Where the check of one declaration is.
#[derive(Clone, Debug)]
pub enum State<T> {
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
        // it the one it kept (`reuse_table`).
        let module_checks = (0..modules.len())
            .map(|index| {
                let declarations = modules[index].entries.len();
                ModuleChecks {
                    own_table: base::tables::OwnTable::new(declarations),
                    ran_modules: Vec::new(),
                    facts: FxHashMap::default(),
                    reads: base::summary::Reads::default(),
                    diagnostics: Vec::new(),
                    loan_summaries: vec![State::NotStarted; declarations],
                }
            })
            .collect();
        Checker {
            modules,
            module_checks,
            types: Types::new(target.pointer_bits),
            debug_types: TableDebugTypes::default(),
            target,
            table_work: TableWork::default(),
            table: ModuleId::from_index(0),
            for_editor,
            stack: Vec::new(),
        }
    }
}
