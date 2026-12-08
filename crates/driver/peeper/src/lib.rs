//! Building a program: what `peeper build` and `peeper run` do between
//! loading and linking. It is here, not in the command, so the compile
//! benchmark times the work a build does.

use ids::DeclarationCopy;
use llvm::BuildMode;
use machine::Machine;
use model::program::Program;
use model::semantic_types::Types;
use model::thir;

/// Checks and lowers `program` for `target` and writes each module's LLVM
/// text, in the program's order, built in `mode`. With `require_main`, the
/// entry file must declare a `main` (`compile::run_hosted`) and gets a C
/// `main` that starts it. Each function lowered with no
/// error goes to `each_function`, with its THIR and its MIR, before it is
/// written. Gives the modules, which leave out each function with an error,
/// and what the compile found.
pub fn write_program<'p>(
    program: &'p Program,
    target: &'static Machine,
    mode: BuildMode,
    require_main: bool,
    mut each_function: impl FnMut(DeclarationCopy, &thir::Body, &mir::Body, &Types),
) -> (Vec<llvm::Module<'p>>, compile::Results) {
    // Only a debug build's machine code holds what a debugger reads.
    let debug_info = mode == llvm::BuildMode::Debug;
    let (mut modules, (results, entry)) = llvm::write::write_modules(
        &program.root,
        &program.source_map(),
        target,
        mode,
        |queue| {
            let mut write = |checked: compile::CheckedFunction| {
                let compile::CheckedFunction {
                    function,
                    module,
                    thir,
                    mir,
                    types,
                    debug_types,
                } = checked;
                let Some(body) = mir else {
                    return; // it has errors
                };
                if let Some(thir) = thir {
                    each_function(function, thir, &body, types);
                }
                queue.add(
                    module,
                    function,
                    body,
                    |copy| model::program::copy_symbol(&program.modules, types, copy),
                    || {
                        let (name, _) =
                            model::program::declared_name(&program.modules, function.definition);
                        (
                            model::program::copy_name(&program.modules, types, function),
                            name.span,
                        )
                    },
                    debug_types,
                );
            };
            if require_main {
                compile::run_hosted(program, target, debug_info, &mut write)
            } else {
                (
                    compile::run(
                        program,
                        target,
                        compile::Results::default(),
                        debug_info,
                        &mut write,
                    ),
                    None,
                )
            }
        },
    );
    if let Some((main, exit_code)) = entry {
        let symbol = model::program::symbol(&program.modules, main);
        modules[main.module.index()].add_entry_point(&symbol, exit_code);
    }
    (modules, results)
}
