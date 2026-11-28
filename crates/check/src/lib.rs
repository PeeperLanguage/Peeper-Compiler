//! Semantic analysis: what each name means, the type of each expression and
//! the value of each constant, built into THIR in one walk per body
//! (docs/ir-design.md). It starts with each module's scope.

mod builder;
mod conformance;
mod declaration;
mod expression;
pub mod fold;
mod functions;
pub mod generics;
mod locals;
pub mod scope;
mod statement;

// One file per concept, named as the parser's file that reads it.
mod arrays;
mod chars;
mod enums;
mod interfaces;
mod optionals;
mod pipes;
mod printing;
mod ranges;
mod raw_pointers;
mod slices;
mod structs;
mod tables;

// The checker's own parts.
mod checking;
mod facts;
mod reporting;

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

/// Checks a program's declarations. Each module-scope declaration (`DefId`)
/// is checked once, the first time anything asks for it, and its result is
/// kept in the table of its category: types, functions or constants. A body's
/// own names (`Symbol::Local`) are checked in place with the body.
pub struct Checker<'p> {
    pub modules: &'p [model::program::Module], // in the program's order
    /// What checking each module found so far, by `ModuleId`.
    pub module_checks: Vec<ModuleChecks>,
    /// The types of the table in use, `table`'s (`tables`): built-in and
    /// declared, its own and those it brought in.
    pub types: Types,
    /// The debug type of each type of the table in use that its lowered
    /// bodies name so far (`lower::lower`); only a backend reads them.
    pub debug_types: TableDebugTypes,
    /// The machine the program is for: the width of `isize` and `usize` is
    /// its `pointer_bits`, and a value may take its `largest_object` bytes.
    pub target: &'static Machine,
    /// What the table in use keeps by its types' numbers.
    internals: CheckerInternals,
    /// The module whose table is in use: `types`, `debug_types` and
    /// `internals` are its; every other module's is parked with what its
    /// checks found (`tables::OwnTable`).
    table: ModuleId,
    /// Whether the facts found are recorded (`ModuleChecks::facts`), as for
    /// an editor.
    records_editor_facts: bool,
    /// The declarations being checked, outermost first: the innermost's
    /// module is the module being checked (`current_module`), and its table
    /// is the one in use. One asked for again while it is here depends on
    /// itself.
    declarations_being_checked: Vec<Checking>,
}

/// What checking keeps by the numbers of one type table on its way, which
/// no declaration of the program states (`Table`).
#[derive(Default)]
struct CheckerInternals {
    /// Each type and interface pair found to implement (`implementation`),
    /// so its methods are looked up once.
    known_implementations: FxHashMap<(TypeId, TypeId), ImplementationId>,
    /// Each type of another table brought into this one, by that table's
    /// module and its number there (`bring_in`).
    brought: FxHashMap<(ModuleId, TypeId), TypeId>,
    /// How far the body of each function, or each copy of one, is built
    /// (`build_function`).
    built_bodies: FxHashMap<DeclarationCopy, bodies::Built>,
    /// Each copy of a function or type with type or `const` parameters
    /// made so far (`copy_type`).
    copies: FxHashMap<DeclarationCopy, generics::copies::Copied>,
    /// The copies made whose bodies the compile has not built yet, in the
    /// order made; it takes them (`next_copy`).
    copies_to_build: Vec<DeclarationCopy>,
    /// The field types of each struct given an open type, which has no copy
    /// to hold them, read once (`field_types_given`).
    open_struct_fields: FxHashMap<DeclarationCopy, Box<[TypeId]>>,
    /// The roots (`Copied::root`) whose copies nested too deep
    /// (`COPY_DEPTH_LIMIT`): no copy grown from one is built any more, as a
    /// function that makes two copies inside each would make twice as many
    /// at each depth. Copies grown from other roots still are.
    roots_too_deep: FxHashSet<DeclarationCopy>,
    /// Bodies of the module being compiled whose loan check waits for a
    /// body they call, until its end (`check_loans`).
    waiting_loan_checks: Vec<(DeclarationCopy, mir::Body)>,
}

/// A declaration being checked (`Checker::declarations_being_checked`).
struct Checking {
    definition: DefId,
    /// The module whose table it is checked in: its own, or for a copy or a
    /// body built to run at compile time, the one it is made for.
    table: ModuleId,
    /// What its type and `const` parameters are given, when it is a
    /// function or a struct that has them: a copy's, or each type
    /// parameter itself in its own check (`own_arguments`); else
    /// `ConstArguments::NONE`.
    arguments: ConstArguments,
    /// Where its asker wrote its name (its own name, when checked for its
    /// own sake).
    used_at: Span,
    /// Whether its facts are recorded (`Checker::record`). Not those of a
    /// function's body built only to run at compile time
    /// (`evaluate_call`): the compile builds the body again and records them
    /// with the THIR that explains its locals; nor a `const` value
    /// parameter's type read again for a call (`const_value_type`), whose
    /// facts are the signature's. A declaration it checks is checked once,
    /// in an entry of its own, which records its facts.
    records_facts: bool,
}

/// What checking one module found so far (`Checker::module_checks`). A
/// list of declarations holds a slot for each top-level declaration, by its
/// place.
pub struct ModuleChecks {
    /// Its type table, and the types and constants its declarations' checks
    /// found in it.
    own_table: tables::OwnTable,
    /// The modules whose functions its constants may run at compile time
    /// (`evaluate_call`), so a constant's value depends on their bodies,
    /// which no interface holds.
    pub ran_modules: Vec<ModuleId>,
    /// The facts found in it (`Checker::record`), by the declaration being
    /// checked.
    facts: FxHashMap<DefId, Vec<Fact>>,
    /// What checking it reported, in order.
    pub diagnostics: Vec<Diagnostic>,
    /// Each function's loan summary, what its body does with what its
    /// callers lend (`check_loans`): `Done(None)` when none will come, as
    /// it has no body, or its signature or body had an error first. A
    /// compile that reuses the module puts them back.
    pub loan_summaries: Vec<State<Option<LoanSummary>>>,
}

/// Where the check of one declaration is.
#[derive(Clone, Debug)]
pub enum State<T> {
    NotStarted, // or being checked: then it is in `Checker::declarations_being_checked`
    Done(T),
}

impl<'p> Checker<'p> {
    /// Nothing checked yet of `modules`, for `target`.
    /// Facts are recorded when `record_facts`, as for an editor.
    pub fn new(
        modules: &'p [model::program::Module],
        target: &'static Machine,
        record_facts: bool,
    ) -> Checker<'p> {
        // The first module's table is in use; every other is parked. A copy
        // of a fresh one is cheaper than interning the fixed types again.
        let fresh = Types::new(target.pointer_bits);
        let module_checks = (0..modules.len())
            .map(|index| {
                let declarations = modules[index].entries.len();
                let parked = (index > 0).then(|| fresh.clone());
                ModuleChecks {
                    own_table: tables::OwnTable::new(declarations, parked),
                    ran_modules: Vec::new(),
                    facts: FxHashMap::default(),
                    diagnostics: Vec::new(),
                    loan_summaries: vec![State::NotStarted; declarations],
                }
            })
            .collect();
        Checker {
            modules,
            module_checks,
            types: fresh,
            debug_types: TableDebugTypes::default(),
            target,
            internals: CheckerInternals::default(),
            table: ModuleId::from_index(0),
            records_editor_facts: record_facts,
            declarations_being_checked: Vec::new(),
        }
    }
}
