//! A compile of a program: checks every declaration, each once, in the
//! order declarations ask for each other (docs/ir-design.md), and lowers each
//! function. What each declaration's check finds is kept in `check::Tables`,
//! so a declaration is checked the first time anything needs it; what the
//! phases after checking make of each body is kept in the `session`.
//!
//! A compile can reuse what the previous one found: each module's check
//! (`check::ModuleChecks`) is kept, and the next compile takes it in place
//! of checking the module again while it still holds (`Checker::reuse`).
//! THIR and MIR are rebuilt.

use std::collections::HashMap;
use std::sync::Arc;

use check::Checker;
use check::Checking;
use check::ModuleChecks;
use check::Tables;
use diagnostics::Diagnostic;
use eval::interpreter::Failure;
use eval::interpreter::program::Stream;
use eval::interpreter::program::Written;
use ids::ConstArguments;
use ids::DeclarationCopy;
use ids::DefId;
use ids::ModuleId;
use machine::Machine;
use mir::DebugTypes;
use model::editor_facts::Fact;
use model::semantic_types::Type;
use model::semantic_types::TypeId;
use model::semantic_types::Types;
use model::thir;
use runtime_abi::abi::PANIC_EXIT_CODE;
use runtime_abi::messages::panic_text;
use rustc_hash::FxHashMap;
use session::Session;
use source::Origin;
use source::Owner;
use source::SourceMap;
use source::Span;
use tree::ast;

pub mod session;

/// What a compile found, kept for the next compile of the same program.
#[derive(Default)]
pub struct Results {
    /// By module id; `None` for a module the compile did not reach.
    modules: Vec<Option<ModuleResults>>,
    /// The modules the compile checked or reused, in the program's order.
    order: Vec<ModuleId>,
    /// The type table the results are in; `None` before a compile.
    types: Option<Types>,
    /// A startup error from `run_hosted`, outside the reusable modules.
    entry_error: Option<Diagnostic>,
    /// Whether a later compile is given these results, as an editor's is:
    /// only then does each result record what it reads, which costs a
    /// compile that is not followed by another (`Results::reusable`).
    reusable: bool,
}

impl Results {
    /// No results yet, of a session that gives each compile's results to
    /// the next: its compiles record what each result reads, so the next
    /// can reuse what it did not change.
    pub fn reusable() -> Results {
        Results {
            reusable: true,
            ..Results::default()
        }
    }

    /// Every diagnostic, module by module in the program's order, but one
    /// that a module before reports: a copy of another module's function
    /// finds again what that function's own body reports there. The entry
    /// point's error, if any, comes last.
    pub fn diagnostics(&self) -> impl Iterator<Item = &Diagnostic> {
        let checked = self.order.iter().enumerate().flat_map(move |(place, id)| {
            let reported = move |diagnostic: &Diagnostic| {
                let earlier = self.order[..place].iter();
                let mut earlier = earlier.flat_map(|&id| &self.checks(id).findings);
                earlier.any(|earlier| earlier.diagnostic.reports_same(diagnostic))
            };
            let module = self.checks(*id);
            let found = module.findings.iter().map(|finding| &finding.diagnostic);
            found.filter(move |diagnostic| !reported(diagnostic))
        });
        checked.chain(&self.entry_error)
    }

    /// Every diagnostic (`diagnostics`), a copy's labeled at its first use
    /// in program order, whichever module made it: so the order the checks
    /// ran in cannot change it (docs/reuse-per-declaration.md, 3.3). One
    /// that marks the use already, as a cycle through the copy does, says
    /// where.
    fn labeled_at_uses(
        &self,
        program: &model::program::Program,
        map: &SourceMap,
    ) -> Vec<Diagnostic> {
        let mut first_use: FxHashMap<DeclarationCopy, (usize, u32, &Origin)> = FxHashMap::default();
        for (place, &id) in self.order.iter().enumerate() {
            for used in &self.checks(id).uses {
                let (_, span) = map.locate(&used.at);
                let key = (place, span.start, &used.at);
                let first = first_use.entry(used.copy).or_insert(key);
                if (key.0, key.1) < (first.0, first.1) {
                    *first = key;
                }
            }
        }
        let types = self.types.as_ref();
        let found = self.order.iter().flat_map(|&id| &self.checks(id).findings);
        let labeled = found.map(|finding| {
            let copy = finding.by.copy();
            let mut diagnostic = finding.diagnostic.clone();
            let (Some(&(_, _, at)), Some(types)) = (first_use.get(&copy), types) else {
                return diagnostic;
            };
            let at_use = (diagnostic.labels.iter())
                .any(|label| label.at.owner == at.owner && label.at.span == at.span);
            if !at_use {
                let name = model::program::copy_name(&program.modules, types, copy);
                let message = format!("in `{name}`, the copy made here");
                diagnostic = diagnostic.label(at.owner.clone(), at.span, message);
            }
            diagnostic
        });
        labeled.chain(self.entry_error.clone()).collect()
    }

    /// What an editor is told about the program's text, each fact with the
    /// result that found it; none unless these results are reusable.
    pub fn facts(&self) -> impl Iterator<Item = (Checking, &Fact)> {
        (self.modules.iter().flatten()).flat_map(|module| module.checks.facts())
    }

    /// The declarations with a result this compile reused instead of
    /// checking it again. Only tests read it: it is how a test outside this
    /// crate sees that an edit leaves what it does not touch unchecked.
    pub fn reused(&self) -> impl Iterator<Item = DefId> + '_ {
        (self.modules.iter().flatten()).flat_map(|module| module.checks.reused())
    }

    /// What the compile found of `module`, one it reached.
    fn checks(&self, module: ModuleId) -> &ModuleChecks {
        &(self.modules[module.index()].as_ref())
            .expect("the compile checked each module of its order")
            .checks
    }
}

/// What a compile found of one module.
struct ModuleResults {
    checks: ModuleChecks,
    /// The bodies it built and what each lends, kept only when `reusable`.
    builds: session::Builds,
}

/// A function with a body, or a copy of one with `const T: type`
/// parameters, as a compile hands it on (`run`): built, used once, and
/// dropped after.
pub struct CheckedFunction<'c> {
    pub function: DeclarationCopy,
    /// The module whose output it goes in: its own, or, for a copy, the one
    /// that built it and each other that calls it.
    pub module: ModuleId,
    /// Its checked body, on its first hand-off; `None` when a copy's body
    /// goes to another module that calls it, to be written there only.
    pub thir: Option<&'c thir::Body>,
    /// Its path-checked MIR, `None` when checking it found an error.
    pub mir: Option<Arc<mir::Body>>,
    pub types: &'c Types, // the compile's types so far, which the bodies name
    /// The compile's debug types so far, which `mir` names; only in a debug
    /// build.
    pub debug_types: Option<&'c DebugTypes>,
}

/// What a program did when `interpret` ran it.
pub struct Interpreted {
    pub output: Vec<Written>, // with the panic text last, if it stopped with one
    pub exit_code: u8,        // as a program's parent on Linux sees it: the low 8 bits
}

/// Compiles `program` as `run` does, then runs it from its entry
/// file's `main` with no backend or system (`eval::interpreter::program`).
/// Gives what the compile found and, when that left a program to start, what
/// it did. A program that cannot be checked has only loading's errors, and
/// does not start.
pub fn interpret(
    program: &model::program::Program,
    target: &'static Machine,
) -> (Results, Option<Interpreted>) {
    let mut bodies = HashMap::new();
    let (results, entry) = run_hosted(program, target, false, &mut |checked| {
        if let Some(body) = checked.mir {
            bodies.insert(checked.function, body);
        }
    });
    let Some((main, _)) = entry else {
        return (results, None);
    };
    let main_function = DeclarationCopy {
        definition: main,
        arguments: ConstArguments::NONE,
    };
    let mir_of = |function: DeclarationCopy| bodies.get(&function).map(|body| &**body);
    let main_body = &*bodies[&main_function];
    let outcome = eval::interpreter::program::run(main, main_body, target, &mir_of);
    let mut output = outcome.output;
    let exit_code = match outcome.ending {
        Ok(code) => code as u8,
        Err(Failure::Stopped {
            message,
            function,
            span,
        }) => {
            let origin = Origin {
                owner: Owner::Declaration(function),
                span,
            };
            let map = program.source_map();
            let (file, span) = map.locate(&origin);
            let text = panic_text(&program.root, file, message.as_bytes(), span);
            output.push(Written {
                stream: Stream::Stderr,
                text,
            });
            PANIC_EXIT_CODE as u8
        }
        Err(Failure::NoMir { .. }) => unreachable!("each function of a checked program has MIR"),
        Err(Failure::RuntimeVariable { .. }) => {
            unreachable!("only compile-time entries can have unavailable captures")
        }
    };
    let interpreted = Interpreted { output, exit_code };
    (results, Some(interpreted))
}

/// What a compile of `program` reports, loading's diagnostics first, then
/// the check's in `results`, by the file and place of each label in turn,
/// then code and message, each once: an order that does not depend on the order the checks ran in, which a
/// compile that reuses some results changes. A program that cannot be
/// checked has only loading's, whatever `results` an editor kept. While a
/// module's tree has a hole, the check's are left out too: most would
/// follow from the hole, and they come once it is filled; they stay in
/// `results`, for the next compile that reuses them.
pub fn reported(program: &model::program::Program, results: &Results) -> Vec<Diagnostic> {
    let complete = |id: &ModuleId| program.modules[id.index()].ast.complete;
    let shown = program.checkable && program.order.iter().all(complete);
    let map = program.source_map();
    let mut checked: Vec<Diagnostic> = if shown {
        results.labeled_at_uses(program, &map)
    } else {
        Vec::new()
    };
    checked.sort_by_cached_key(|diagnostic| {
        let places: Vec<(String, u32, u32)> = (diagnostic.labels.iter())
            .map(|label| {
                let (file, span) = map.locate(&label.at);
                (file.path.clone(), span.start, span.end)
            })
            .collect();
        (places, diagnostic.code.id, diagnostic.message.clone())
    });
    // A repeat says what one before it says and only adds places: a copy's
    // check finds again what its generic's own does, with the copy's use
    // added, and sorts after it.
    let mut shown: Vec<Diagnostic> = program.diagnostics.clone();
    let loaded = shown.len();
    for diagnostic in checked {
        let repeats = |earlier: &Diagnostic| {
            earlier.code == diagnostic.code
                && earlier.message == diagnostic.message
                && earlier.labels.len() <= diagnostic.labels.len()
                && (earlier.labels.iter().zip(&diagnostic.labels)).all(|(a, b)| {
                    a.at.owner == b.at.owner && a.at.span == b.at.span && a.message == b.message
                })
        };
        if !shown[loaded..].iter().any(repeats) {
            shown.push(diagnostic);
        }
    }
    shown
}

/// Checks every declaration of `program`, lowers each function to MIR, with
/// debug types for a debugger when `debug_info`, and gives what it found. A
/// module of `previous` (a compile of the same program for the same
/// `target`, or `Results::default()`) whose text is unchanged
/// and whose reads find what they found keeps its diagnostics, and its
/// bodies are not checked again. Each function with a body goes to
/// `use_output` in declaration order, module by module, once it is built;
/// its THIR is dropped then, and its MIR, shared with `use_output`, is kept
/// to the compile's end for runs at compile time. Integers as wide as a
/// pointer (`isize`, `usize`) have
/// `target`'s `pointer_bits` bits. A program with a missing module or an
/// import cycle (`Program::checkable`) is not checked: its errors would
/// follow from those, so it finds nothing. `use_output` is a `dyn`, so that this and
/// the checking and lowering it runs are built once, here, not again in each
/// crate that calls it with a closure of its own.
pub fn run(
    program: &model::program::Program,
    target: &'static Machine,
    previous: Results,
    debug_info: bool,
    use_output: &mut dyn FnMut(CheckedFunction),
) -> Results {
    if !program.checkable {
        return Results {
            reusable: previous.reusable,
            ..Results::default()
        };
    }
    let reusable = previous.reusable;
    let modules = program.modules.as_slice();
    // A previous compile's results and its type table name modules and
    // declarations by the ids an editor's loads keep; a program loaded
    // afresh with other ids, or whose imports resolve otherwise, or one
    // compiled for another target, which lays types out otherwise, reuses
    // none of them.
    let ids_kept = previous.modules.len() <= modules.len()
        && (previous.modules.iter().zip(modules)).all(|(cached, module)| {
            (cached.as_ref()).is_none_or(|cached| cached.checks.file.path == module.ast.file.path)
        });
    let resolution_changed = (previous.modules.iter().enumerate()).any(|(index, cached)| {
        let module = ModuleId::from_index(index);
        (cached.as_ref()).is_some_and(|cached| cached.checks.resolution_changed(modules, module))
    });
    let (types, mut kept) = match previous.types {
        Some(types) if ids_kept && !resolution_changed && types.target == target => {
            (types, previous.modules)
        }
        _ => (Types::new(target), Vec::new()),
    };
    // A session that keeps results keeps what an editor is told too.
    let mut tables = Tables::new(modules, types, reusable);
    if reusable {
        tables.record_reads();
    }
    let mut session = Session::new(modules, debug_info);
    // One THIR body for every function, so its memory is reused.
    let mut thir = thir::Body::default();
    for &id in &program.order {
        let cached = kept.get_mut(id.index()).and_then(Option::take);
        Checker::new(modules, &mut tables, &mut session).begin_module(id);
        if let Some(cached) = cached {
            settle_kept(&mut tables, &mut session, &cached, &mut thir, use_output);
        }
        let mut checker = Checker::new(modules, &mut tables, &mut session);
        checker.declare_types(id);
        compile_module(&mut tables, &mut session, id, &mut thir, use_output);
        Checker::new(modules, &mut tables, &mut session).finish_module(id);
    }
    let mut reached = vec![false; modules.len()];
    for id in &program.order {
        reached[id.index()] = true;
    }
    let (checks, types) = tables.into_checks_and_types();
    // A compile no other follows keeps no bodies.
    let builds = session
        .into_builds()
        .map(|builds| if reusable { builds } else { Default::default() });
    let found = (checks.into_iter().zip(builds)).zip(reached);
    Results {
        modules: found
            .map(|((checks, builds), reached)| reached.then_some(ModuleResults { checks, builds }))
            .collect(),
        order: program.order.clone(),
        types: Some(types),
        entry_error: None,
        reusable,
    }
}

/// Compiles every body for a hosted executable and validates startup.
/// Gives `main` and whether it returns an exit code when the program can
/// start. A library has no entry module, and a program with errors cannot
/// start. Reports an invalid `main` outside the reusable module checks.
pub fn run_hosted(
    program: &model::program::Program,
    target: &'static Machine,
    debug_info: bool,
    use_output: &mut dyn FnMut(CheckedFunction),
) -> (Results, Option<(DefId, bool)>) {
    let mut results = run(program, target, Results::default(), debug_info, use_output);
    let entry = hosted_entry(program, &mut results);
    (results, entry)
}

fn hosted_entry(program: &model::program::Program, results: &mut Results) -> Option<(DefId, bool)> {
    let entry = program.entry?;
    let checked = results.modules.iter().flatten().flat_map(|module| {
        module
            .checks
            .findings
            .iter()
            .map(|finding| &finding.diagnostic)
    });
    if !program.checkable
        || program
            .diagnostics
            .iter()
            .chain(checked)
            .any(Diagnostic::is_error)
    {
        return None;
    }
    let module = &program.modules[entry.index()];
    let tree = &module.ast;
    let main = (module.declarations.in_order()).find_map(|(slot, declared)| {
        match tree.decls[declared.declaration] {
            ast::Decl::Function(function)
                if function.owner.is_none()
                    && function.body.is_some()
                    && function.name.text(&tree.file) == "main" =>
            {
                Some((
                    DefId {
                        module: entry,
                        index: slot,
                    },
                    function.name.span,
                    // A type or `const T: type` parameter is not among its type's.
                    function.signature.parameters.is_empty()
                        && function.signature.type_parameters.is_empty(),
                ))
            }
            _ => None,
        }
    });
    let no_entry_point = |span: Span| {
        Diagnostic::new(
            diagnostics::INVALID_ENTRY_POINT,
            "program entrypoint must be a local body-backed `fn main()` or `fn main() -> i32`",
        )
        .label(&tree.file, span, "")
    };
    let Some((main, name, takes_nothing)) = main else {
        results.entry_error = Some(no_entry_point(Span::at(0)));
        return None;
    };
    let signature = (results.checks(entry))
        .declaration_type(main.index)
        .expect("a fresh compile checked the entry signature");
    let types = (results.types.as_ref()).expect("a compile that checked keeps its types");
    let exit_code = match &types[signature] {
        Type::Function { result, .. } if takes_nothing => match types.real(*result) {
            TypeId::VOID => Some(false),
            TypeId::I32 => Some(true),
            _ => None,
        },
        _ => None,
    };
    if exit_code.is_none() {
        results.entry_error = Some(no_entry_point(name));
    }
    exit_code.map(|exit_code| (main, exit_code))
}

/// Checks each function and constant of `module` where it is declared, used
/// or not, and gives each, with its MIR for a function, to `use_output`.
fn compile_module<'p>(
    tables: &mut Tables,
    session: &mut Session<'p>,
    module: ModuleId,
    thir: &mut thir::Body,
    use_output: &mut dyn FnMut(CheckedFunction),
) {
    let modules = session.modules();
    for (slot, _) in modules[module.index()].declarations.in_order() {
        let definition = DefId {
            module,
            index: slot,
        };
        compile_declaration(tables, session, definition, thir, use_output);
    }
    // The copies the module's bodies made, and those their bodies made.
    while let Some(copy) = tables.next_copy() {
        session.hand_on(tables, copy, thir, use_output);
    }
    session.finish_loan_checks(tables);
}

/// Settles the results `cached`, an earlier compile's of the module, kept:
/// each group of those that read each other is reused whole while it holds
/// (`Checker::group_holds`), else each member is checked again now, so the
/// groups after it read its new face (docs/reuse-per-declaration.md, 3.2).
fn settle_kept<'p>(
    tables: &mut Tables,
    session: &mut Session<'p>,
    cached: &ModuleResults,
    thir: &mut thir::Body,
    use_output: &mut dyn FnMut(CheckedFunction),
) {
    let modules = session.modules();
    for group in cached.checks.kept_groups() {
        let holds = Checker::new(modules, tables, session).group_holds(&cached.checks, &group);
        for &result in &group {
            if !holds {
                // A body is checked by handing it on; a declaration's own
                // result is its type, signature or value, and its body has
                // a result of its own.
                match result {
                    Checking::Body(copy) if copy.arguments == ConstArguments::NONE => {
                        compile_declaration(tables, session, copy.definition, thir, use_output);
                    }
                    // A copy is made on demand: one that no longer holds is
                    // made again by a use that still needs it. Its body is
                    // built here only when its type was reused.
                    Checking::Body(copy) if tables.is_settled(Checking::Declaration(copy)) => {
                        session.hand_on(tables, copy, thir, use_output);
                    }
                    Checking::Body(_) => {}
                    Checking::Declaration(copy) if copy.arguments == ConstArguments::NONE => {
                        Checker::new(modules, tables, session).check_declaration(copy.definition);
                    }
                    Checking::Declaration(_) => {}
                }
                continue;
            }
            Checker::new(modules, tables, session).reuse_result(&cached.checks, result);
            if let Checking::Body(function) = result {
                session.reuse_body(tables, function, &cached.builds);
            }
        }
    }
}

/// Checks the declaration `definition` by its kind, and hands a function
/// with a body on (`Session::hand_on`), unless what it would check is
/// settled already. A slot whose declaration is gone has nothing.
fn compile_declaration<'p>(
    tables: &mut Tables,
    session: &mut Session<'p>,
    definition: DefId,
    thir: &mut thir::Body,
    use_output: &mut dyn FnMut(CheckedFunction),
) {
    let modules = session.modules();
    let loaded = &modules[definition.module.index()];
    let Some(entry) = loaded.declarations.get(definition.index) else {
        return;
    };
    let tree = &loaded.ast;
    let function = DeclarationCopy {
        definition,
        arguments: ConstArguments::NONE,
    };
    match tree.decls[entry.declaration] {
        // A call makes a copy, built below. Its own body is checked with
        // each type parameter standing for itself (`Type::Parameter`),
        // where what each copy decides reports nothing: what the body has
        // wrong whatever its types are is reported here, once, though no
        // call copies it.
        ast::Decl::Function(declared)
            if check::generics::first_copy_parameter(tree, declared.signature).is_some() =>
        {
            let name = declared.name.span;
            let settled = tables.is_settled(Checking::Body(function));
            let mut checker = Checker::new(modules, tables, session);
            let signature = checker.function_type(definition, name);
            if !settled {
                checker.check_body(function, signature, name, thir, false);
            }
        }
        ast::Decl::Function(_) => session.hand_on(tables, function, thir, use_output),
        ast::Decl::Const { name, .. } => {
            _ = Checker::new(modules, tables, session).constant(definition, name.span);
        }
        ast::Decl::Type(_) | ast::Decl::Alias(_) => {
            Checker::new(modules, tables, session).check_declaration(definition);
        }
    }
}

#[cfg(test)]
mod tests;
