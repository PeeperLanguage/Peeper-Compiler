//! Semantic analysis: what each name means, the type of each expression and
//! the value of each constant, built into THIR in one walk per body
//! (docs/ir-design.md). It starts with each module's scope.

mod base;
mod concepts;
mod conformance;
mod declaration;
mod destructure;
mod expression;
pub mod fold;
mod functions;
pub mod generics;
mod pattern;
mod statement;

#[cfg(test)]
mod testing;

use std::sync::Arc;

use arena::Id;
use base::scope;
use diagnostics::Diagnostic;
use eval::interpreter;
use ids::ConstArguments;
use ids::DeclarationCopy;
use ids::DefId;
use ids::ModuleId;
use mir::constant;
use model::thir;

use model::editor_facts::Fact;
use model::semantic_types::TypeId;
use model::semantic_types::Types;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use source::Origin;
use source::SourceFile;
use source::Span;

/// The tables a compile's checks fill: what each declaration's check
/// found, by module, the one type table of every module, which a compile
/// that reuses this one's results starts from (`into_checks_and_types`),
/// and what the checks under way hold. The session owns them; a `Checker`
/// borrows them for each request.
pub struct Tables {
    pub module_checks: Vec<ModuleChecks>,
    pub types: Types,
    /// What each module's check works out on its way, by module.
    work: Vec<TableWork>,
    /// The module being compiled: the copies made while no result is
    /// built, at its end, are its.
    compiling: ModuleId,
    /// The results being built, innermost last, each with how many frames
    /// were on the stack when it began: what is read and found is filed
    /// under the last (`building`), and a cycle under the one its first
    /// frame is checked in (`report_cycle`).
    building: Vec<(usize, Checking)>,
    /// Whether each result records what it reads, for a later compile to
    /// reuse it by (`record_reads`); a compile no other follows does not.
    records_reads: bool,
    /// Each copy of a declaration with type or `const` parameters that
    /// this compile made or reused: one for the program, made by the first
    /// module that uses it (docs/reuse-per-declaration.md, 3.3).
    copies: FxHashMap<DeclarationCopy, generics::copies::Copied>,
    /// Exact types without a checked `where` or a scheduled body.
    deferred_signatures: FxHashMap<DeclarationCopy, TypeId>,
    /// A type declaration given an open type has no copy to hold the types
    /// of its parts (`part_types_given`).
    open_part_types: FxHashMap<DeclarationCopy, Box<[Option<TypeId>]>>,
    /// No copy grown from these is built any more: each nesting level
    /// could double the copies.
    roots_too_deep: FxHashSet<DeclarationCopy>,
    /// What each declaration's check found about its text, by
    /// declaration; `None` unless the tables are an editor's (`new`).
    facts: Option<FxHashMap<Checking, Vec<Fact>>>,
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
    tables: &'s mut Tables,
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
        tables: &mut Tables,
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
    /// Each type whose declarations a result has read (`read_types`), so
    /// each is walked once for it.
    read_types: FxHashSet<(Checking, TypeId)>,
    /// What each result checked in the module read; fingerprinted when the
    /// module finishes, everything read being settled then.
    reads: FxHashMap<Checking, FxHashSet<Read>>,
    /// The copies the module made whose bodies are not built yet, in the
    /// order made: the module that makes a copy builds it.
    copies_to_build: Vec<DeclarationCopy>,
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

/// What a check builds: the type, signature or value of a declaration or
/// a copy of one, or the body of a function or a copy of one; a
/// declaration's own is the copy given nothing. What it reads and finds is
/// filed under it, so that a later compile can take it alone
/// (docs/reuse-per-declaration.md, 3.2, 3.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Checking {
    Declaration(DeclarationCopy),
    Body(DeclarationCopy),
}

impl Checking {
    /// The declaration or copy whose result it is.
    pub fn copy(self) -> DeclarationCopy {
        match self {
            Checking::Declaration(copy) | Checking::Body(copy) => copy,
        }
    }

    /// The declaration whose result, or whose copy's, it is.
    pub fn definition(self) -> DefId {
        self.copy().definition
    }
}

/// What checking one module found, kept between compiles: each result
/// with what it read, which a later compile reuses or checks again result
/// by result (`Checker::settle_kept`).
pub struct ModuleChecks {
    /// Its file when checked, whose path names the module in the next
    /// compile: an import list that resolves otherwise while the text is the
    /// same drops every kept result (`resolution_changed`).
    pub file: Arc<SourceFile>,
    /// Set when this check is finished for reuse.
    resolution: Option<ModuleResolution>,
    found: base::found::Found,
    /// Each result checked or reused in the module.
    results: FxHashMap<Checking, Kept>,
    /// What the module's checks found, each with the result it is filed
    /// under, in the order found.
    pub findings: Vec<Finding>,
    /// Each use of a copy by a result of the module: gathering labels a
    /// copy's findings at its first use in program order.
    pub uses: Vec<Use>,
    /// Each copy whose results the module keeps, with its type: the module
    /// that made it first (`Copied::kept_in`).
    copies: FxHashMap<DeclarationCopy, TypeId>,
}

/// That a result used a copy, at a place in the declaration whose text
/// holds the use.
#[derive(Clone, Debug)]
pub struct Use {
    pub by: Checking,
    pub copy: DeclarationCopy,
    pub at: Origin,
}

/// A diagnostic, and the result whose check found it.
#[derive(Clone, Debug)]
pub struct Finding {
    pub by: Checking,
    pub diagnostic: Diagnostic,
}

/// What one result read, kept between compiles: it is reused while its
/// declaration's text and each read's fingerprint are the same.
struct Kept {
    /// A hash of its declaration's text.
    text: u64,
    /// Its own declaration, and each declaration its findings have a place
    /// in, with where each began when they were found: a compile that
    /// reuses it moves each place as its declaration moved since
    /// (`Checker::reuse_result`).
    places: Vec<(DefId, u32)>,
    reads: FxHashMap<Read, u64>,
    /// What an editor is told about its text (`editor_facts`), when facts
    /// are recorded: find references and the like read them.
    facts: Vec<Fact>,
    /// Taken from a compile before, not checked in this one.
    reused: bool,
}

/// Stable identities of a module and the files its imports resolved to.
struct ModuleResolution {
    path: String,
    imports: Box<[String]>,
}

/// What a result reads, by a key that outlives a compile.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Read {
    /// The face of a declaration or copy: its type, signature or value.
    Declaration(DeclarationCopy),
    /// A function's loan summary, which a caller's body checks lending by.
    Loans(DeclarationCopy),
    /// A function's text, whose body a run at compile time used.
    Body(DefId),
    /// That a name of the owner in a module stands for the declaration it
    /// found: the declaration's own name, looked up there now, finds it.
    Found(ModuleId, scope::Owner, DefId),
    /// What a name of the owner stands for in a module, here not a
    /// declaration: nothing, or an import (`utils` of the module).
    Name(ModuleId, scope::Owner, Box<str>),
    /// Every name of the owner in a module.
    Names(ModuleId, scope::Owner),
}

/// Where the check of one declaration is.
#[derive(Clone, Debug)]
pub(crate) enum State<T> {
    NotStarted, // or being checked: then it is in `Checker::stack`
    Done(T),
}

impl Tables {
    /// Nothing checked yet of `modules`, in the type table `types`, for its
    /// target: a new one, or the one an earlier compile of the program kept,
    /// whose results this compile may reuse.
    pub fn new(modules: &[model::program::Module], types: Types, for_editor: bool) -> Tables {
        let module_checks = (0..modules.len())
            .map(|index| {
                let declarations = modules[index].declarations.slots();
                ModuleChecks {
                    file: modules[index].ast.file.clone(),
                    resolution: None,
                    found: base::found::Found::new(declarations),
                    results: FxHashMap::default(),
                    findings: Vec::new(),
                    uses: Vec::new(),
                    copies: FxHashMap::default(),
                }
            })
            .collect();
        Tables {
            module_checks,
            types,
            work: (0..modules.len()).map(|_| TableWork::default()).collect(),
            compiling: ModuleId::from_index(0),
            building: Vec::new(),
            records_reads: false,
            copies: FxHashMap::default(),
            deferred_signatures: FxHashMap::default(),
            open_part_types: FxHashMap::default(),
            roots_too_deep: FxHashSet::default(),
            facts: for_editor.then(FxHashMap::default),
            stack: Vec::new(),
        }
    }
}

impl Tables {
    /// Makes each result record what it reads, for a later compile that
    /// reuses it.
    pub fn record_reads(&mut self) {
        self.records_reads = true;
    }

    /// The module of the result being built, or the module being compiled
    /// between results: a copy made then is its own.
    pub fn checking(&self) -> ModuleId {
        (self.building()).map_or(self.compiling, |result| result.definition().module)
    }

    /// The module whose findings and kept results hold `result`'s: a
    /// declaration's own module, and a copy's, the module that made it.
    pub fn result_module(&self, result: Checking) -> ModuleId {
        let copy = result.copy();
        if copy.arguments == ConstArguments::NONE {
            return copy.definition.module;
        }
        (self.copies.get(&copy))
            .expect("a copy's result is asked for once the copy is made")
            .kept_in
    }

    /// What the module of the result being built works out on its way, to
    /// change.
    fn current_work_mut(&mut self) -> &mut TableWork {
        let module = self.checking().index();
        &mut self.work[module]
    }

    /// Whether the declaration of `copy`, or the copy itself, is being
    /// checked: a run that calls it would depend on itself.
    pub fn is_checking(&self, copy: DeclarationCopy) -> bool {
        self.stack.iter().any(|frame| frame.copy() == copy)
    }

    /// Whether this compile made or reused `copy`, a copy of a declaration
    /// with type or `const` parameters.
    pub fn made_copy(&self, copy: DeclarationCopy) -> bool {
        self.copies.contains_key(&copy)
    }
}

impl<'s, 'p> Checker<'s, 'p> {
    /// Checks of `modules` into `tables`, asking `demands` for what only
    /// the phases after checking give.
    pub fn new(
        modules: &'p [model::program::Module],
        tables: &'s mut Tables,
        demands: &'s mut dyn Demands<'p>,
    ) -> Checker<'s, 'p> {
        Checker {
            modules,
            tables,
            demands,
        }
    }
}
