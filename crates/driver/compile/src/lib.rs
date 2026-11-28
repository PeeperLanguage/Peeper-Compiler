//! A compile of a program: checks every declaration, each once, in the
//! order declarations ask for each other (docs/ir-design.md), and lowers each
//! function. What each declaration's check finds is kept in `check::Checker`,
//! so a declaration is checked the first time anything needs it.
//!
//! A compile can reuse what the previous one found: a module whose text and
//! imported interfaces are unchanged keeps its diagnostics, and its bodies are
//! not checked again. Only each module's source file, interface hash,
//! diagnostics and loan summaries are kept between compiles; ids, types, THIR
//! and MIR are rebuilt, since their numbering shifts.

use std::collections::HashMap;
use std::hash::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::sync::Arc;

use check::Checker;
use check::State;
use diagnostics::Diagnostic;
use eval::interpreter::Failure;
use eval::interpreter::program::Stream;
use eval::interpreter::program::Written;
use flow::loans::LoanSummary;
use model::ConstArguments;
use model::DeclarationCopy;
use model::DefId;
use model::ModuleId;
use model::machine::Machine;
use model::mir;
use model::mir::DebugTypes;
use model::semantic_types::Constant;
use model::semantic_types::Type;
use model::semantic_types::TypeId;
use model::semantic_types::Types;
use model::thir;
use runtime_abi::abi::PANIC_EXIT_CODE;
use runtime_abi::messages::panic_text;
use source::SourceFile;
use source::Span;
use tree::ast;

/// What a compile found, kept for the next compile of the same program.
#[derive(Default)]
pub struct Results {
    modules: Vec<ModuleResults>, // in the program's order
    /// The program's `main` and whether it gives the exit code, found by
    /// `run` for an entry module with no error in the program.
    entry_point: Option<(DefId, bool)>,
}

impl Results {
    /// Every diagnostic, module by module in the program's order.
    pub fn diagnostics(&self) -> impl Iterator<Item = &Diagnostic> {
        self.modules.iter().flat_map(|module| &module.diagnostics)
    }

    /// The entry module's `main` and whether it returns the program's exit
    /// code (`fn main() -> i32`), when the compile was given an entry module
    /// and neither loading nor checking found an error.
    pub fn entry_point(&self) -> Option<(DefId, bool)> {
        self.entry_point
    }

    /// The files of the modules this compile reused instead of checking them
    /// again.
    pub fn reused(&self) -> impl Iterator<Item = &SourceFile> {
        let reused = self.modules.iter().filter(|module| module.reused);
        reused.map(|module| &*module.file)
    }
}

/// What a compile found in one module, kept for the next compile.
struct ModuleResults {
    file: Arc<SourceFile>, // its path tells the module's entry in the next compile
    interface: u64,        // a hash of what other modules see; set when the module is done
    /// From building its scope, then checking it. Kept per module, not for
    /// the whole program, so the next compile can keep an unchanged module's
    /// and check only the others. Loading's errors are one list for the
    /// whole program (`model::program::Program`), since every load is done anew.
    diagnostics: Vec<Diagnostic>,
    reused: bool,  // kept from the previous compile, not checked
    changed: bool, // its interface differs from the previous compile's; set when it is done
    /// The files of the modules whose functions its constants ran at compile
    /// time (`Checker::ran_modules`): it is reused only if they are.
    ran_modules: Vec<String>,
    /// Its functions' loan summaries (`ModuleChecks::loan_summaries`): a
    /// reused module's bodies are not checked, and its callers need them.
    loan_summaries: Vec<State<Option<LoanSummary>>>,
}

impl ModuleResults {
    /// Nothing found yet in the module read from `file`.
    fn new(file: Arc<SourceFile>) -> ModuleResults {
        ModuleResults {
            file,
            interface: 0,
            diagnostics: Vec::new(),
            reused: false,
            changed: true,
            ran_modules: Vec::new(),
            loan_summaries: Vec::new(),
        }
    }
}

/// What a compile hands on as it goes (`run`), each piece used once and
/// dropped after.
#[expect(
    clippy::large_enum_variant,
    reason = "each is moved once to `use_output`, never kept in a list"
)]
pub enum Output<'c> {
    Function(CheckedFunction<'c>),
    /// A module constant `definition`, of a module checked, with its type and
    /// value; `None` when it had an error.
    Constant {
        definition: DefId,
        constant: Option<&'c Constant>,
        types: &'c Types, // its module's types so far, which `constant` names
    },
    /// The facts of `module` no function was handed on with
    /// (`Checker::other_facts`); none unless the compile records facts.
    Facts {
        module: ModuleId,
        facts: &'c [thir::Fact],
        types: &'c Types, // its types so far, which the literals' types name
    },
}

/// A function with a body, or a copy of one with `const T: type`
/// parameters, as a compile hands it on: built, used once, and dropped
/// after.
pub struct CheckedFunction<'c> {
    pub function: DeclarationCopy,
    /// The module whose compile built it, in its type table: its own, or,
    /// for a copy, one whose bodies call it, each of which builds its own.
    pub module: ModuleId,
    pub thir: &'c thir::Body,
    /// Its facts (`Checker::function_facts`), whose locals `thir` declares,
    /// when the compile records facts (as for an editor); otherwise none.
    pub facts: &'c [thir::Fact],
    /// Its path-checked MIR, `None` when checking it found an error, and
    /// for the own body of a function with `const` parameters, which an
    /// editor's compile checks for its facts and never builds.
    pub mir: Option<mir::Body>,
    pub types: &'c Types, // `module`'s types so far, which the bodies name
    pub debug_types: &'c DebugTypes, // `module`'s so far, which `mir` names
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
    let modules = program.modules.as_slice();
    let mut bodies = HashMap::new();
    let results = run(
        program,
        target,
        Results::default(),
        Options {
            require_main: true,
            ..Options::default()
        },
        &mut |output| {
            if let Output::Function(checked) = output
                && let Some(body) = checked.mir
            {
                bodies.insert((checked.module, checked.function), body);
            }
        },
    );
    let Some((main, _)) = results.entry_point() else {
        return (results, None);
    };
    let main_function = DeclarationCopy {
        definition: main,
        arguments: ConstArguments::NONE,
    };
    // A function given nothing is built in its own module's table; a copy
    // in the table of the module whose body calls it (`CheckedFunction::module`).
    let mir_of = |caller, function: DeclarationCopy| {
        let table = match function.arguments {
            ConstArguments::NONE => function.definition.module,
            _ => caller,
        };
        bodies.get(&(table, function)).map(|body| (body, table))
    };
    let main_body = &bodies[&(main.module, main_function)];
    let outcome = eval::interpreter::program::run(main, main_body, target, &mir_of);
    let mut output = outcome.output;
    let exit_code = match outcome.ending {
        Ok(code) => code as u8,
        Err(Failure::Stopped {
            message,
            function,
            span,
        }) => {
            let file = &modules[function.module.index()].ast.file;
            let text = panic_text(&program.root, file, message.as_bytes(), span);
            output.push(Written {
                stream: Stream::Stderr,
                text,
            });
            PANIC_EXIT_CODE as u8
        }
        Err(Failure::NoMir { .. }) => unreachable!("each function of a checked program has MIR"),
    };
    let interpreted = Interpreted { output, exit_code };
    (results, Some(interpreted))
}

/// What a compile of `program` reports, loading's diagnostics first, then
/// the check's in `results`. A program that cannot be checked has only
/// loading's, whatever `results` an editor kept. While a module's tree has
/// a hole, the check's are left out too: most would follow from the hole,
/// and they come once it is filled; they stay in `results`, for the next
/// compile that reuses them.
pub fn reported<'a>(
    program: &'a model::program::Program,
    results: &'a Results,
) -> impl Iterator<Item = &'a Diagnostic> {
    let shown = program.checkable && program.modules.iter().all(|module| module.ast.complete);
    let checked = results.diagnostics().filter(move |_| shown);
    program.diagnostics.iter().chain(checked)
}

/// What a compile does beyond checking and lowering (`run`).
#[derive(Default)]
pub struct Options {
    /// A program with an entry file and no other error must declare there
    /// a `main` it can start at (`Results::entry_point`): it is to be built
    /// or run.
    pub require_main: bool,
    /// What checking finds about the text (`thir::Fact`) is recorded and
    /// handed on, for an editor (`Output::Facts`).
    pub record_facts: bool,
}

/// Checks every declaration of `program`, lowers each function to MIR and
/// gives what it found. A module of `previous` (a compile of the same program
/// for the same `target`, or `Results::default()`) whose text and
/// whose imports' interfaces are unchanged keeps its diagnostics, and its
/// bodies are not checked again. What it checks goes to `use_output` in
/// declaration order, module by module: each function with a body as soon as
/// it is built, with its own facts when `options.record_facts`, then
/// dropped except its MIR, which is `use_output`'s: nothing here holds every
/// function's bodies at once. Each module constant goes once checked, with
/// its type and value, and last the module's remaining facts, none unless
/// `options.record_facts`. Integers as wide as a pointer (`isize`, `usize`) have
/// `target`'s `pointer_bits` bits. A program with a missing module or an
/// import cycle (`Program::checkable`) is not checked: its errors would
/// follow from those, so it finds nothing. `use_output` is a `dyn`, so that this and
/// the checking and lowering it runs are built once, here, not again in each
/// crate that calls it with a closure of its own.
pub fn run(
    program: &model::program::Program,
    target: &'static Machine,
    previous: Results,
    options: Options,
    use_output: &mut dyn FnMut(Output),
) -> Results {
    if !program.checkable {
        return Results::default();
    }
    let modules = program.modules.as_slice();
    let mut checker = Checker::new(modules, target, options.record_facts);
    let mut results: Vec<ModuleResults> = modules
        .iter()
        .map(|module| ModuleResults::new(module.ast.file.clone()))
        .collect();
    let mut previous: HashMap<String, ModuleResults> = previous
        .modules
        .into_iter()
        .map(|cached| (cached.file.path.clone(), cached))
        .collect();
    // One THIR body for every function, so its memory is reused.
    let mut thir = thir::Body::default();
    for (index, module) in modules.iter().enumerate() {
        let id = ModuleId::from_index(index);
        checker.use_table(id);
        // A `*T` only names `T`, so each module's structs are complete before
        // any body or constant, reused or not, goes through a pointer to one.
        let tree = &module.ast;
        for (position, declaration) in tree.declarations().enumerate() {
            if let ast::Decl::Type(written) | ast::Decl::Alias(written) = tree.decls[declaration] {
                let definition = DefId {
                    module: id,
                    index: position as u32,
                };
                checker.declared_type(definition, written.name.span);
            }
        }
        // An import comes before its importer, so it is decided already.
        let imports_unchanged = module
            .imports
            .iter()
            .all(|import| !results[import.module.index()].changed);
        let cached = previous.remove(&module.ast.file.path);
        let previous_interface = cached.as_ref().map(|cached| cached.interface);
        // A constant's value depends on the bodies it ran, and a diagnostic
        // on the text of each file it points into, whose modules come before
        // (each was imported, by it or by one of those).
        let others_unchanged = |cached: &ModuleResults| {
            let reused = |path: &String| {
                *path == module.ast.file.path
                    || results
                        .iter()
                        .any(|done| done.file.path == *path && done.reused)
            };
            let pointed = cached.diagnostics.iter().flat_map(|diagnostic| {
                let fixes = diagnostic.notes.iter().flat_map(|note| note.fixes());
                let labels = diagnostic.labels.iter().map(|label| &label.file);
                labels.chain(fixes.map(|fix| &fix.file))
            });
            let pointed = pointed.map(|file| &file.path);
            cached.ran_modules.iter().chain(pointed).all(reused)
        };
        if let Some(cached) = cached
            && imports_unchanged
            && cached.file.text == module.ast.file.text
            && others_unchanged(&cached)
        {
            // What asking for its declarations found again is dropped.
            checker.module_checks[index].loan_summaries = cached.loan_summaries.clone();
            results[index] = ModuleResults {
                file: module.ast.file.clone(),
                reused: true,
                changed: false,
                ..cached
            };
            continue;
        }
        compile_module(
            &mut checker,
            id,
            &mut thir,
            options.record_facts,
            use_output,
        );
        let interface = interface(&checker, id, &results);
        let found = &mut results[index];
        found.interface = interface;
        found.changed = previous_interface != Some(interface);
        let checked = &mut checker.module_checks[index];
        found.diagnostics = std::mem::take(&mut checked.diagnostics);
        // A copy of another module's function finds again what that
        // function's own body reported there.
        let (earlier, found) = results.split_at_mut(index);
        let found = &mut found[0];
        let reported = |diagnostic: &Diagnostic| {
            let mut earlier = earlier.iter().flat_map(|module| &module.diagnostics);
            earlier.any(|earlier| earlier.reports_same(diagnostic))
        };
        found.diagnostics.retain(|diagnostic| !reported(diagnostic));
        let ran = checked.ran_modules.iter();
        found.ran_modules = ran
            .map(|ran| modules[ran.index()].ast.file.path.clone())
            .collect();
        found.loan_summaries = checked.loan_summaries.clone();
    }
    let mut entry_point = None;
    // A syntax error is the loader's, so the loader's errors count too.
    if let Some(entry) = program.entry.filter(|_| options.require_main)
        && !program.diagnostics.iter().any(Diagnostic::is_error)
        && !results
            .iter()
            .flat_map(|found| &found.diagnostics)
            .any(Diagnostic::is_error)
    {
        match find_entry_point(&mut checker, entry) {
            Ok(found) => entry_point = Some(found),
            Err(error) => results[entry.index()].diagnostics.push(error),
        }
    }
    Results {
        modules: results,
        entry_point,
    }
}

/// The `main` of the module `entry` and whether it returns the exit code, or
/// the error that it has none a program can start at.
fn find_entry_point(checker: &mut Checker, entry: ModuleId) -> Result<(DefId, bool), Diagnostic> {
    let module = &checker.modules[entry.index()];
    let tree = &module.ast;
    let main = tree
        .declarations()
        .enumerate()
        .find_map(|(index, declaration)| match tree.decls[declaration] {
            ast::Decl::Function(function)
                if function.owner.is_none()
                    && function.body.is_some()
                    && function.name.text(&tree.file) == "main" =>
            {
                Some((
                    DefId {
                        module: entry,
                        index: index as u32,
                    },
                    function.name.span,
                    // A type or `const T: type` parameter is not among its type's.
                    function.signature.parameters.is_empty()
                        && function.signature.type_parameters.is_empty(),
                ))
            }
            _ => None,
        });
    let no_entry_point = |span: Span| {
        Diagnostic::new(
            diagnostics::INVALID_ENTRY_POINT,
            "program entrypoint must be a local body-backed `fn main()` or `fn main() -> i32`",
        )
        .label(&tree.file, span, "")
    };
    let Some((main, name, takes_nothing)) = main else {
        return Err(no_entry_point(Span::at(0)));
    };
    checker.use_table(entry);
    let signature = checker.function_type(main, name);
    let exit_code = match &checker.types[signature] {
        Type::Function { result, .. } if takes_nothing => match checker.types.real(*result) {
            TypeId::VOID => Some(false),
            TypeId::I32 => Some(true),
            _ => None,
        },
        _ => None,
    };
    exit_code
        .map(|exit_code| (main, exit_code))
        .ok_or_else(|| no_entry_point(name))
}

/// Checks each function and constant of `module` where it is declared, used
/// or not, and gives each, with its MIR and its own facts for a
/// function, then the module's remaining facts, to `use_output`.
fn compile_module(
    checker: &mut Checker,
    module: ModuleId,
    thir: &mut thir::Body,
    record_facts: bool,
    use_output: &mut dyn FnMut(Output),
) {
    let tree = &checker.modules[module.index()].ast;
    for (index, declaration) in tree.declarations().enumerate() {
        let definition = DefId {
            module,
            index: index as u32,
        };
        match tree.decls[declaration] {
            // A call makes a copy, built below. Its own body is checked with
            // each type parameter standing for itself (`Type::Parameter`),
            // where what each copy decides reports nothing: what the body has
            // wrong whatever its types are is reported here, once, though no
            // call copies it, and an editor asks about its text.
            ast::Decl::Function(function)
                if check::generics::first_copy_parameter(tree, function.signature).is_some() =>
            {
                let name = function.name.span;
                checker.function_type(definition, name);
                let function = DeclarationCopy {
                    definition,
                    arguments: ConstArguments::NONE,
                };
                if checker.check_body(function, name, thir, true) && record_facts {
                    let facts = checker.function_facts(function);
                    use_output(Output::Function(CheckedFunction {
                        function,
                        module,
                        thir,
                        facts: &facts,
                        mir: None,
                        types: &checker.types,
                        debug_types: &checker.debug_types.table,
                    }));
                }
            }
            ast::Decl::Function(_) => {
                let function = DeclarationCopy {
                    definition,
                    arguments: ConstArguments::NONE,
                };
                build_function(checker, module, function, thir, use_output);
            }
            ast::Decl::Const { name, .. } => {
                let constant = checker.constant(definition, name.span);
                use_output(Output::Constant {
                    definition,
                    constant: constant.as_ref(),
                    types: &checker.types,
                });
            }
            ast::Decl::Type(_) | ast::Decl::Alias(_) => {} // checked by `run`
        }
    }
    // The copies the module's bodies made, and those their bodies made.
    while let Some(copy) = checker.next_copy() {
        build_function(checker, module, copy, thir, use_output);
    }
    checker.finish_loan_checks();
    let facts = checker.other_facts(module);
    use_output(Output::Facts {
        module,
        facts: &facts,
        types: &checker.types,
    });
}

/// Builds `function`, in the compile of `module`, and gives it with its MIR
/// and its facts to `use_output`; nothing when it has no body
/// or its signature has an error.
fn build_function(
    checker: &mut Checker,
    module: ModuleId,
    function: DeclarationCopy,
    thir: &mut thir::Body,
    use_output: &mut dyn FnMut(Output),
) {
    let span = model::program::declared_name(checker.modules, function.definition)
        .0
        .span;
    let Some(mir) = checker.build_function(function, span, thir, true) else {
        return;
    };
    let facts = checker.function_facts(function);
    use_output(Output::Function(CheckedFunction {
        function,
        module,
        thir,
        facts: &facts,
        mir,
        types: &checker.types,
        debug_types: &checker.debug_types.table,
    }));
}

/// Feeds `ty` to `hasher` by what it is (`Types::hash`): a declared type
/// by its module's path and its name. What it holds is in the interface of
/// the module declaring it (`interface`).
fn hash_type(checker: &Checker, ty: TypeId, hasher: &mut DefaultHasher) {
    let modules = checker.modules;
    checker.types.hash(ty, hasher, |definition, hasher| {
        modules[definition.module.index()].path.hash(hasher);
        let (name, file) = model::program::declared_name(modules, definition);
        name.text(file).hash(hasher);
    });
}

/// A hash of what other modules see of `module`, once its declarations are
/// checked: its imports, with their interfaces (`done`, by module) so a
/// change reaches every module that can see it through a type, and each
/// declaration's kind, name, and type, value or struct fields. Its bodies are
/// not part of it, but a function's loan summary, which its callers' checks
/// read, is.
fn interface(checker: &Checker, id: ModuleId, done: &[ModuleResults]) -> u64 {
    let modules = checker.modules;
    let checked = &checker.module_checks[id.index()];
    let module = &modules[id.index()];
    let tree = &module.ast;
    let mut hasher = DefaultHasher::new();
    for import in &module.imports {
        modules[import.module.index()].path.hash(&mut hasher);
        done[import.module.index()].interface.hash(&mut hasher);
        import.name().hash(&mut hasher);
    }
    for (index, declaration) in tree.declarations().enumerate() {
        let decl = &tree.decls[declaration];
        std::mem::discriminant(decl).hash(&mut hasher);
        decl.name().text(&tree.file).hash(&mut hasher);
        // Another module's use builds a copy of a generic function or type
        // from its text, so the text is what that module sees.
        if !module.entries[index].copy_parameters.is_empty() {
            tree.file
                .slice(tree.decls.span(declaration))
                .hash(&mut hasher);
        }
        if let ast::Decl::Function(function) = decl {
            function
                .owner
                .map(|owner| owner.text(&tree.file))
                .hash(&mut hasher);
            // Without a summary, as when the body has an error, callers lend
            // what the signature names; once it has one they may lend less,
            // so they are checked again.
            let summary = match &checked.loan_summaries[index] {
                State::Done(summary) => summary.as_ref(),
                State::NotStarted => None,
            };
            summary.hash(&mut hasher);
        }
        let definition = DefId {
            module: id,
            index: index as u32,
        };
        if let Some(ty) = checker.checked_type(definition) {
            hash_type(checker, ty, &mut hasher);
            // `hash_type` stops at the name, so a struct's fields and an
            // interface's methods are hashed here.
            match (decl, &checker.types[ty]) {
                (ast::Decl::Type(_), ty) if let Some(members) = ty.members() => {
                    for (name, &field) in
                        model::program::field_names(modules, members.definition).zip(members.fields)
                    {
                        name.hash(&mut hasher);
                        hash_type(checker, field, &mut hasher);
                    }
                }
                (
                    ast::Decl::Type(_),
                    Type::Interface {
                        definition,
                        methods,
                    },
                ) => {
                    let declared = model::program::method_names(modules, *definition)
                        .expect("an interface is declared with its methods");
                    for (name, &signature) in declared.zip(methods) {
                        name.hash(&mut hasher);
                        hash_type(checker, signature, &mut hasher);
                    }
                }
                _ => {}
            }
        }
        if let Some(Constant { ty, value }) = checker.checked_constant(definition) {
            hash_type(checker, *ty, &mut hasher);
            value.hash(&mut hasher);
        }
    }
    hasher.finish()
}

#[cfg(test)]
mod tests;
