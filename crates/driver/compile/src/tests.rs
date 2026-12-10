use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use super::CheckedFunction;
use super::Results;
use super::reported;
use super::run;
use check::ModuleChecks;
use diagnostics::Diagnostic;
use ids::ModuleId;
use source::Owner;
use source::Span;
use tree::ast;

/// The machine the tests check for, but where they test another.
fn x86_64() -> &'static machine::Machine {
    machine::Machine::named("x86_64-linux").unwrap()
}

/// The program of `modules`, each an import path and its text, loaded as
/// `peeper check` loads it from `app:main`, with every file given as open
/// editor text so nothing is read from disk. Loading must find no error.
fn load(modules: &[(&str, &str)]) -> model::program::Program {
    let program = load_after(modules, project::Load::Fresh);
    let reported: Vec<&str> = program
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.message.as_str())
        .collect();
    assert!(program.checkable, "{reported:?}");
    program
}

/// The program of `modules` as `load` makes it, loaded as `load` says: as
/// an editor loads it, after the program before, it keeps that program's
/// declaration slots. It may have errors.
fn load_after(modules: &[(&str, &str)], load: project::Load) -> model::program::Program {
    let folder = |package: &str| match package {
        "core" => PathBuf::from("/peeper-build-test/libs/core/src"),
        _ => PathBuf::from("/peeper-build-test/src"),
    };
    let packages = HashMap::from([
        ("app".to_string(), folder("app")),
        ("core".to_string(), folder("core")),
    ]);
    let open_files = modules
        .iter()
        .map(|&(path, text)| {
            let (package, file) = path.split_once(':').unwrap();
            (
                folder(package).join(format!("{file}.peep")),
                text.to_string(),
            )
        })
        .collect();
    let project = project::Project {
        packages,
        entry: Some(folder("app").join("main.peep")),
        root: PathBuf::from("/peeper-build-test"),
        name: "app".to_string(),
    };
    project::load(&project, &open_files, load)
}

/// A prelude with what `print` calls, for a program that prints.
const PRINTING: (&str, &str) = (
    "core:global",
    "#[extern(\"print_text\")] fn PrintText(text: &cstr);
#[extern(\"print_bytes\")] fn PrintBytes(bytes: rawptr, length: usize);
#[extern(\"print_int\")] fn PrintInt(signed: i32, limbs: i32, number: rawptr);
#[extern(\"print_float\")] fn PrintFloat(value: f64, bits: i32);
#[extern(\"print_pointer\")] fn PrintPointer(pointer: rawptr);
#[extern(\"flush\")] fn Flush();",
);

/// Checks the program of `modules` (see `load`) and gives each
/// diagnostic as its code, message and the text of its first label.
fn diagnostics(modules: &[(&str, &str)]) -> Vec<(&'static str, String, String)> {
    let program = load(modules);
    let found = run(&program, x86_64(), Results::reusable(), false, &mut |_| {});
    let map = program.source_map();
    reported(&program, &found)
        .into_iter()
        .map(|diagnostic| {
            let label = &diagnostic.labels[0];
            let text = map.locate(&label.at).0.slice(label.at.span).to_string();
            (diagnostic.code.id, diagnostic.message, text)
        })
        .collect()
}

fn expected(expected: &[(&'static str, &str, &str)]) -> Vec<(&'static str, String, String)> {
    let owned = |&(code, message, text): &(&'static str, &str, &str)| {
        (code, message.to_string(), text.to_string())
    };
    expected.iter().map(owned).collect()
}

#[test]
fn calls() {
    let found = diagnostics(&[(
        "app:main",
        "fn main() {
                let sum: i64 = add(1, 2u8);
                let wrong = add(1);
                let extra = add(1, 2, true);
                let mismatched = add(true, 2);
                let nothing = main();
                let local = 1;
                local();
                Point(1);
                add(missing, 2);
            }
            fn add(a: i64, b: i16) -> i64 { return a + b; }
            struct Point { x: i32 }",
    )]);
    assert_eq!(
        found,
        expected(&[
            (
                "T0006",
                "`add` takes 2 arguments, but 1 was given",
                "add(1)"
            ),
            (
                "T0006",
                "`add` takes 2 arguments, but 3 were given",
                "add(1, 2, true)"
            ),
            (
                "T0001",
                "mismatched types: expected `i64`, found `bool`",
                "true"
            ),
            ("T0004", "this expression has no value to bind", "main()"),
            ("T0005", "`local` is not a function", "local"),
            ("T0005", "`Point` is not a function", "Point"),
            ("T0002", "unknown name `missing`", "missing"),
        ])
    );
}

#[test]
fn other_modules() {
    let found = diagnostics(&[
        (
            "app:utils",
            "fn Add(a: i32, b: i32) -> i32 { return a + b; }
                fn hidden() {}
                const Limit: u8 = 200;",
        ),
        (
            "app:main",
            "import \"app:utils\";
                fn main() {
                    let sum = utils::Add(1, 2);
                    let wide: i16 = utils::Limit;
                    utils::hidden();
                    utils::Missing();
                    let bad: u8 = utils::Add(1, 2);
                    utils();
                }",
        ),
    ]);
    assert_eq!(
        found,
        expected(&[
            ("M0004", "`hidden` is not exported from `utils`", "hidden"),
            (
                "T0002",
                "unknown name `Missing` in module `utils`",
                "Missing"
            ),
            (
                "T0001",
                "mismatched types: expected `u8`, found `i32`",
                "utils::Add(1, 2)"
            ),
            ("T0005", "`utils` is not a function", "utils"),
        ])
    );
}

#[test]
fn module_constants() {
    let found = diagnostics(&[(
        "app:main",
        "const Three = One + 2;
            const One = 1;
            const Wide: i64 = Three;
            const Narrow: u8 = Three;
            const Zero = Three - 3;
            fn main() {
                let a = 10 / Zero;
                let b: i64 = Wide;
                let c = Missing;
            }",
    )]);
    assert_eq!(
        found,
        expected(&[
            (
                "T0001",
                "mismatched types: expected `u8`, found `i32`",
                "Three"
            ),
            ("T0004", "division by zero", "Zero"),
            ("T0002", "unknown name `Missing`", "Missing"),
        ])
    );
}

/// A constant's `false && x` and `true || x` do not run `x`, as the
/// program would not; `x` is still checked.
#[test]
fn constants_short_circuit() {
    let found = diagnostics(&[(
        "app:main",
        "fn bad() -> bool { panic \"bad\"; }
            const Skipped = false && bad() || true || bad();
            const Checked = false && 1;
            const Run = true && bad();
            fn main() {}",
    )]);
    assert_eq!(
        found,
        expected(&[
            (
                "T0001",
                "mismatched types: expected `bool`, found `i32`",
                "1"
            ),
            (
                "T0044",
                "this expression cannot be evaluated at compile time",
                "true && bad()"
            ),
        ])
    );
}

/// A long chain of constants, each naming the next, is checked, not a
/// stack overflow.
/// `print` is calls of the prelude's functions: one that lacks a function,
/// or declares it another way, is one error for the print, and the
/// program's own function of the name is not taken.
#[test]
fn print_needs_what_the_prelude_declares() {
    let text = "fn Flush() {}\nfn main() { println(1, true); }";
    assert_eq!(diagnostics(&[PRINTING, ("app:main", text)]), []);
    let lacking = PRINTING.1.rsplit_once('\n').unwrap().0;
    let differing = PRINTING
        .1
        .replace("fn PrintText(text: &cstr)", "fn PrintText(text: i32)");
    for (prelude, name) in [(lacking, "Flush"), (&*differing, "PrintText")] {
        assert_eq!(
            diagnostics(&[("core:global", prelude), ("app:main", text)]),
            expected(&[(
                "T0002",
                &format!("the `core` library does not declare `{name}` as `print` calls it"),
                "println(1, true)"
            )])
        );
    }
}

/// A `#[builtin]` function is one the compiler has, declared as the
/// compiler answers it and with no body; each other one is an error where it
/// is declared. Every module sees the prelude's, and a module's own function
/// of the name hides it.
#[test]
fn builtin_functions_are_declared_as_the_compiler_answers_them() {
    let declared = "#[builtin] fn bits_of(const T: type) -> usize;
#[builtin] fn is_signed(const T: type) -> bool;";
    let uses = "const BITS: usize = bits_of(u7);\nfn main() { let signed: bool = is_signed(i8); }";
    assert_eq!(
        diagnostics(&[("core:global", declared), ("app:main", uses)]),
        []
    );
    let own = "fn bits_of(value: i32) -> i32 { return value; }\nfn main() { let bits: i32 = bits_of(7); }";
    assert_eq!(
        diagnostics(&[("core:global", declared), ("app:main", own)]),
        []
    );
    for (prelude, message, label) in [
        (
            "#[builtin] fn kind_of(const T: type) -> usize;",
            "the compiler has no built-in function `kind_of`",
            "kind_of",
        ),
        (
            "#[builtin] fn bits_of(const T: type) -> bool;",
            "the compiler's `bits_of` is `fn bits_of(const T: type) -> usize`",
            "bits_of",
        ),
        (
            "#[builtin] fn is_signed(const T: type) -> usize;",
            "the compiler's `is_signed` is `fn is_signed(const T: type) -> bool`",
            "is_signed",
        ),
        (
            "#[builtin] fn is_int(const T: type) -> usize;",
            "the compiler's `is_int` is `fn is_int(const T: type) -> bool`",
            "is_int",
        ),
        (
            "#[builtin] fn size_of(value: i32) -> usize;",
            "the compiler's `size_of` is `fn size_of(const T: type) -> usize`",
            "size_of",
        ),
        (
            "#[builtin] fn size_of(const T: type, const U: type) -> usize;",
            "the compiler's `size_of` is `fn size_of(const T: type) -> usize`",
            "size_of",
        ),
        (
            "#[builtin] fn align_of(const T: type) -> usize { return 1; }",
            "a `#[builtin]` function has no body: the compiler gives its code",
            "align_of",
        ),
    ] {
        assert_eq!(
            diagnostics(&[("core:global", prelude), ("app:main", "fn main() {}")]),
            expected(&[("P0005", message, label)]),
            "{prelude}"
        );
    }
}

#[test]
fn checks_a_long_chain_of_constants() {
    const DEPTH: usize = 5000;
    let text: String = (0..DEPTH)
        .map(|i| format!("const C{i} = C{};\n", i + 1))
        .chain([format!("const C{DEPTH} = 1;\nfn main() {{}}")])
        .collect();
    assert_eq!(diagnostics(&[("app:main", &text)]), []);
}

/// An expression nested far deeper than a thread's stack would hold is
/// checked and lowered: each walk moves to new stack segments as it needs
/// them, as the parser does.
#[test]
fn checks_deeply_nested_expressions() {
    const DEPTH: usize = 50_000;
    let operators = format!("x{}", " + x".repeat(DEPTH));
    let calls = format!("{}x{}", "id(".repeat(DEPTH), ")".repeat(DEPTH));
    let parentheses = format!("{}x{}", "(".repeat(DEPTH), " + 1)".repeat(DEPTH));
    let negations = format!("{}true", "! ".repeat(DEPTH));
    let text = format!(
        "fn id(n: i32) -> i32 {{ return n; }}
fn main() {{
    let x = 1;
    let a = {operators};
    let b = {calls};
    let c = {parentheses};
    let d = {negations};
}}"
    );
    assert_eq!(diagnostics(&[("app:main", &text)]), []);
}

/// Statements and types nested far deeper than a thread's stack would hold,
/// as the parser takes them, are checked and lowered: blocks in blocks, a
/// long `else if` chain, a long `||` chain in a condition, and references
/// and arrays written in themselves.
#[test]
fn checks_deeply_nested_statements() {
    const DEPTH: usize = 50_000;
    let blocks = format!("{}x = x + 1;{}", "{ ".repeat(DEPTH), " }".repeat(DEPTH));
    let branches = format!(
        "if x == 0 {{ }}{}",
        " else if x == 1 { x = 2; }".repeat(DEPTH)
    );
    let conditions = format!("if x == 0{} {{ x = 3; }}", " || x == 1".repeat(DEPTH));
    let text = format!(
        "fn main() {{
    let mut x = 1;
    {blocks}
    {branches}
    {conditions}
}}"
    );
    assert_eq!(diagnostics(&[("app:main", &text)]), []);
    // References and slices nest as deep as the source does; an error's type
    // text and the module's hash walk all of them.
    let types = format!(
        "fn f(a: {}i32) {{ let b: bool = a; }}\nfn main() {{}}",
        "& &[]".repeat(DEPTH / 2)
    );
    let found = diagnostics(&[("app:main", &types)]);
    let codes: Vec<&str> = found.iter().map(|&(code, ..)| code).collect();
    assert_eq!(codes, ["T0001"], "{found:?}");
    let arrays = format!(
        "fn f(a: {}i32) {{ println(a{}); }}\nfn main() {{}}",
        "[1]".repeat(DEPTH),
        "[0]".repeat(DEPTH)
    );
    assert_eq!(diagnostics(&[PRINTING, ("app:main", &arrays)]), []);
    // A pointer breaks a flat array, so an error's type text recurses.
    let pointers = format!(
        "fn f(a: {}i32) {{ let b: bool = a; }}\nfn main() {{}}",
        "[1]*".repeat(DEPTH)
    );
    let found = diagnostics(&[("app:main", &pointers)]);
    let codes: Vec<&str> = found.iter().map(|&(code, ..)| code).collect();
    assert_eq!(codes, ["T0001"], "{found:?}");
    let plain = format!(
        "fn f(a: {}i32) {{ let b: bool = a; }}\nfn main() {{}}",
        "*".repeat(DEPTH)
    );
    let found = diagnostics(&[("app:main", &plain)]);
    let codes: Vec<&str> = found.iter().map(|&(code, ..)| code).collect();
    assert_eq!(codes, ["T0001"], "{found:?}");
    // Structs in structs: `layout` once walked all of them for each one.
    let chain: String = (1..DEPTH)
        .map(|i| format!("struct S{i} {{ s: S{} }}\n", i - 1))
        .collect();
    let structs = format!("struct S0 {{ n: i32 }}\n{chain}fn main() {{}}");
    assert_eq!(diagnostics(&[("app:main", &structs)]), []);
}

/// Each struct holds the last twice, so a walk of the fields, not of the
/// structs, takes 2^40 steps. This is a short program.
#[test]
fn checks_structs_holding_structs_twice() {
    let chain: String = (1..40)
        .map(|i| format!("struct S{i} {{ a: S{0}, b: S{0} }}\n", i - 1))
        .collect();
    let leaf = ".a".repeat(39);
    let text = format!(
        "struct S0 {{ n: i32 }}\n{chain}fn show(s: &S39) {{ println(s{leaf}.n); }}
        fn same(s: S39) -> S39 {{ return s; }}
        fn replace(to: &mut S39, s: S39) {{ to.* = s; }}
        fn borrowing(s: S39) -> S39 {{ let n = 1; let r = &n; println(r); return s; }}"
    );
    assert_eq!(diagnostics(&[PRINTING, ("app:main", &text)]), []);
}

/// Each struct holds the last twice, and the first a reference, so the loan
/// check would keep 2^n of them apart. `MOST_HOLDERS` is 2^12: one more level
/// is refused, once, and those that hold it are not reported again.
#[test]
fn structs_hold_a_limited_number_of_references() {
    let chain = |levels: usize| -> String {
        (1..levels)
            .map(|i| format!("struct S{i} {{ a: S{0}, b: S{0} }}\n", i - 1))
            .collect()
    };
    let last = |levels: usize| {
        let chain = chain(levels);
        format!(
            "struct S0 {{ to: &i32 }}\n{chain}fn f(s: S{0}) -> S{0} {{ return s; }}",
            levels - 1
        )
    };
    assert_eq!(diagnostics(&[("app:main", &last(13))]), []);
    let found = diagnostics(&[("app:main", &last(40))]);
    let codes: Vec<&str> = found.iter().map(|&(code, ..)| code).collect();
    assert_eq!(codes, ["P0011"], "{found:?}");
}

/// No slice is longer than the largest `usize`, `u32::MAX` on a 32-bit
/// target: a constant end past it is outside every slice, though it
/// fits a `u64`, which lowering would cut to the target's width.
#[test]
fn slice_ends_fit_the_target_usize() {
    let program = load(&[(
        "app:main",
        "fn f(s: &[]i32) {
                let fits = &s[4294967295u64..];
                let past = &s[4294967296u64..];
            }
            fn main() {}",
    )]);
    let found = run(
        &program,
        machine::Machine::named("i686-linux").unwrap(),
        Results::reusable(),
        false,
        &mut |_| {},
    );
    assert_eq!(
        messages(&program, &found),
        ["slice `4294967296u64..` is outside every `&[]i32`"]
    );
}

/// Asked for `main`, a program with no other error needs in its entry file a
/// `fn main()` or `fn main() -> i32` with a body, and says whether it gives
/// the exit code; an error elsewhere is reported alone.
#[test]
fn the_entry_module_needs_a_main_to_start() {
    let entry_point = |text: &str| {
        let program = load(&[("app:main", text)]);
        let (found, entry) = super::run_hosted(&program, x86_64(), false, &mut |_| {});
        let reported = reported(&program, &found).into_iter();
        let codes: Vec<&str> = reported.map(|d| d.code.id).collect();
        (entry.map(|(_, exit_code)| exit_code), codes)
    };
    assert_eq!(entry_point("fn main() {}"), (Some(false), vec![]));
    assert_eq!(
        entry_point("fn main() -> i32 { return 0; }"),
        (Some(true), vec![])
    );
    assert_eq!(
        entry_point("type ExitCode = i32; fn main() -> ExitCode { return 0; }"),
        (Some(true), vec![])
    );
    for text in [
        "fn helper() {}",
        "fn main(x: i32) {}",
        "fn main() -> i64 { return 0; }",
        "#[extern(\"start\")]\nfn main();",
        "struct App { x: i32 }\nfn App::main() {}",
    ] {
        assert_eq!(entry_point(text), (None, vec!["M0006"]), "{text}");
    }
    let (found, codes) = entry_point("fn helper() { let x: i32 = true; }");
    assert!(found.is_none() && !codes.is_empty() && !codes.contains(&"M0006"));
}

#[test]
fn hosted_entry_validation_is_separate_from_lowering_and_reuse() {
    let mut program = load(&[("app:main", "fn helper() {}")]);
    let mut lowered = 0;
    // As `run_hosted` does, in a session that keeps its results.
    let mut first = run(
        &program,
        x86_64(),
        Results::reusable(),
        false,
        &mut |checked| {
            lowered += usize::from(checked.mir.is_some());
        },
    );
    let entry = super::hosted_entry(&program, &mut first);
    assert_eq!(lowered, 1);
    assert!(entry.is_none());
    let codes: Vec<&str> = (reported(&program, &first).into_iter())
        .map(|d| d.code.id)
        .collect();
    assert_eq!(codes, ["M0006"]);
    program.entry = None;
    let second = run(&program, x86_64(), first, false, &mut |_| {});
    assert_eq!(reused_files(&second).len(), 1);
    assert!(messages(&program, &second).is_empty());
    let (library, entry) = super::run_hosted(&program, x86_64(), false, &mut |_| {});
    assert!(entry.is_none());
    assert!(messages(&program, &library).is_empty());
}

#[test]
fn hosted_compile_builds_main_after_its_module_moves() {
    let main = ("app:main", "fn main() -> i32 { return 7; }");
    let before = load(&[main]);
    let previous = run(&before, x86_64(), Results::reusable(), false, &mut |_| {});
    let program = load_after(
        &[("app:aaa", "fn Extra() {}"), main],
        project::Load::Reuse(&before),
    );
    // `main`'s module keeps its id, though another comes before it now.
    assert_eq!(program.entry, before.entry);
    assert_ne!(program.order.first(), program.entry.as_ref());
    let incremental = run(&program, x86_64(), previous, false, &mut |_| {});
    assert!(
        reused_files(&incremental)
            .iter()
            .any(|path| path.ends_with("/main.peep"))
    );
    assert!(messages(&program, &incremental).is_empty());

    let mut lowered_main = None;
    let (hosted, entry) = super::run_hosted(&program, x86_64(), false, &mut |checked| {
        if Some(checked.module) == program.entry && checked.mir.is_some() {
            lowered_main = Some(checked.function.definition);
        }
    });
    assert!(messages(&program, &hosted).is_empty());
    let (definition, exit_code) = entry.expect("the hosted build found main");
    assert_eq!(Some(definition), lowered_main);
    assert!(exit_code);
}

/// A program whose tree has a hole is checked, so an editor can ask about
/// it, but only the syntax error is reported until the hole is filled.
#[test]
fn a_tree_with_a_hole_is_checked_but_reports_only_its_syntax_error() {
    let text = "fn Half( {\n}\n\nfn main() {\n    let x: i32 = true;\n}\n";
    let program = load(&[("app:main", text)]);
    let results = run(&program, x86_64(), Results::reusable(), false, &mut |_| {});
    let mut found = (results.order.iter()).flat_map(|&id| &results.checks(id).findings);
    assert!(found.any(|finding| finding.diagnostic.code.id == "T0001"));
    let reported = reported(&program, &results);
    let codes: Vec<&str> = reported.iter().map(|d| d.code.id).collect();
    assert!(codes.iter().all(|code| code.starts_with('P')), "{codes:?}");
}

/// A syntax error the parser read past is the loader's, not the checker's,
/// and still leaves the program with no entry point.
#[test]
fn a_loading_error_leaves_no_entry_point() {
    let program = load(&[("app:main", "fn main() {\n    let x: i32 = 1\n}")]);
    assert!(program.diagnostics.iter().any(Diagnostic::is_error));
    let (found, entry) = super::run_hosted(&program, x86_64(), false, &mut |_| {});
    let shown = reported(&program, &found);
    assert_eq!(
        shown.len(),
        program.diagnostics.len(),
        "the checker found nothing"
    );
    assert!(entry.is_none());
}

#[test]
fn a_function_whose_path_checks_fail_gives_no_mir() {
    let program = load(&[(
        "app:main",
        "fn broken() {
            let mut x = 0;
            let r = &mut x;
            x = 1;
            r.* = 2;
        }
        fn main() {}",
    )]);
    let mut lowered = Vec::new();
    let results = run(
        &program,
        x86_64(),
        Results::reusable(),
        false,
        &mut |checked| {
            lowered.push(checked.mir.is_some());
        },
    );
    let shown = messages(&program, &results);
    assert_eq!(shown.len(), 1, "{shown:?}");
    lowered.sort();
    assert_eq!(lowered, [false, true]); // `broken` has none, `main` has one
}

/// A cycle gets one error with a place for each step, however often it
/// is closed (`A + A` closes it twice); a figure 8 is two cycles.
#[test]
fn a_cycle_is_reported_once_with_its_path() {
    let program = load(&[(
        "app:main",
        "const A = A + A;
            const B = C + D;
            const C = B;
            const D = B;
            struct Point { x: i32 }
            const E = Point::E();
            fn Point::E() -> i32 { return E; }
            fn main() { let x = A + B + E; }",
    )]);
    let found = run(&program, x86_64(), Results::reusable(), false, &mut |_| {});
    let map = program.source_map();
    let errors: Vec<(String, Vec<(String, String)>)> = reported(&program, &found)
        .iter()
        .map(|diagnostic| {
            let labels = diagnostic.labels.iter();
            let label = |label: &diagnostics::Label| {
                (
                    map.locate(&label.at).0.slice(label.at.span).to_string(),
                    label.message.clone(),
                )
            };
            (diagnostic.message.clone(), labels.map(label).collect())
        })
        .collect();
    let error = |message: &str, labels: &[(&str, &str)]| {
        let labels = labels
            .iter()
            .map(|&(text, label)| (text.to_string(), label.to_string()));
        (message.to_string(), labels.collect::<Vec<_>>())
    };
    assert_eq!(
        errors,
        [
            error(
                "`A` depends on itself",
                &[
                    ("A", "`A` is defined here"),
                    ("A", "`A` uses `A`, closing the cycle"),
                ]
            ),
            error(
                "`B` depends on itself",
                &[
                    ("B", "`B` is defined here"),
                    ("C", "`B` uses `C`"),
                    ("B", "`C` uses `B`, closing the cycle"),
                ]
            ),
            error(
                "`B` depends on itself",
                &[
                    ("B", "`B` is defined here"),
                    ("D", "`B` uses `D`"),
                    ("B", "`D` uses `B`, closing the cycle"),
                ]
            ),
            // A type's function is named with its type.
            error(
                "`E` depends on itself",
                &[
                    ("E", "`E` is defined here"),
                    ("Point::E()", "`E` uses `Point::E`"),
                    ("E", "`Point::E` uses `E`, closing the cycle"),
                ]
            ),
        ]
    );
}

#[test]
fn module_constants_cannot_be_assigned() {
    let modules = [
        ("core:global", "const Stdout: i32 = 1;"),
        (
            "app:main",
            "const Limit: i32 = 1;\nfn main() { Limit = 2; Stdout = 3; main = 4; }",
        ),
    ];
    // Each constant is shown where it is declared, in its own module.
    let program = load(&modules);
    let found = run(&program, x86_64(), Results::reusable(), false, &mut |_| {});
    let map = program.source_map();
    let reported = reported(&program, &found);
    let declared: Vec<(&str, &str)> = (reported.iter())
        .filter_map(|diagnostic| diagnostic.labels.get(1))
        .map(|label| {
            (
                map.locate(&label.at).0.slice(label.at.span),
                label.message.as_str(),
            )
        })
        .collect();
    assert_eq!(
        declared,
        [
            ("Limit", "declared as a constant here"),
            ("Stdout", "declared as a constant here"),
        ]
    );
    let found = diagnostics(&modules);
    assert_eq!(
        found,
        expected(&[
            ("T0018", "cannot assign to constant `Limit`", "Limit"),
            ("T0018", "cannot assign to constant `Stdout`", "Stdout"),
            (
                "T0007",
                "cannot assign to `main`, which is not a variable",
                "main"
            ),
        ])
    );
}

/// The prelude's exported names are in every module's scope; its private
/// names are not, unqualified or through an import.
#[test]
fn the_prelude_exports_only_upper_case_names() {
    let found = diagnostics(&[
            (
                "core:global",
                "const Stdout: i32 = 1;
                const hidden: i32 = 2;
                #[extern(\"peeper_rt_v1_exit\")]
                fn Exit(code: i32);",
            ),
            (
                "app:main",
                "import \"core:global\";
                fn main() { unsafe Exit(Stdout); unsafe global::Exit(global::Stdout); let Exit = hidden; global::hidden; }",
            ),
        ]);
    assert_eq!(
        found,
        expected(&[
            (
                "S0004",
                "`core:global` is imported automatically",
                "import \"core:global\";"
            ),
            ("T0002", "unknown name `hidden`", "hidden"),
            ("M0004", "`hidden` is not exported from `global`", "hidden"),
        ])
    );
}

/// A struct declared in another module, here the prelude, has the field
/// names of its own module's tree.
#[test]
fn a_prelude_struct_has_its_own_fields() {
    let found = diagnostics(&[
        (
            "core:global",
            "const Stdout: i32 = 1;\nstruct Pair { first: i32, second: i64 }",
        ),
        (
            "app:main",
            "fn main() {
                    let pair = Pair::{ second = 2, first = 1 };
                    let second: i64 = pair.second;
                    let wrong = pair.secnd;
                }",
        ),
    ]);
    assert_eq!(
        found,
        expected(&[("T0010", "`Pair` has no field `secnd`", "secnd")])
    );
}

/// A struct with a field of no type, and a function with a malformed
/// `extern`, are invalid, so no function using them is lowered for a
/// backend to lay out or name.
#[test]
fn an_invalid_declaration_lowers_nothing_using_it() {
    let program = load(&[(
        "app:main",
        "struct S { x: Missing }
            fn f(s: S) {}
            #[extern(1)]
            fn Puts(code: i32) -> i32;
            fn g() -> i32 { return Puts(1); }
            fn main() {}",
    )]);
    let mut lowered = 0;
    let found = run(
        &program,
        x86_64(),
        Results::reusable(),
        false,
        &mut |checked| {
            lowered += usize::from(checked.mir.is_some());
        },
    );
    let extern_shape = "write `#[extern(\"name\")]` once, with the C function's name";
    assert_eq!(
        messages(&program, &found),
        ["unknown type `Missing`", extern_shape]
    );
    assert_eq!(lowered, 1, "only `main` is lowered");
}

/// Compiles the program of `modules` (see `load`) after `previous`;
/// gives what it found and the paths of the modules whose bodies were
/// checked, which every module of these tests has.
fn recompile(modules: &[(&str, &str)], previous: Results) -> (Results, Vec<String>) {
    checked_modules(&load(modules), previous)
}

/// Compiles `loaded` after `previous`, as `recompile` does.
fn checked_modules(loaded: &model::program::Program, previous: Results) -> (Results, Vec<String>) {
    let mut checked: Vec<String> = Vec::new();
    let results = run(
        loaded,
        x86_64(),
        previous,
        false,
        &mut |CheckedFunction { module, .. }| {
            let path = &loaded.modules[module.index()].path;
            if !checked.contains(path) {
                checked.push(path.clone());
            }
        },
    );
    (results, checked)
}

/// The files holding a result `results` reused, each once, in module order.
fn reused_files(results: &Results) -> Vec<String> {
    let mut modules: Vec<ModuleId> = results
        .reused()
        .map(|definition| definition.module)
        .collect();
    modules.sort_by_key(|module| module.index());
    modules.dedup();
    (modules.iter())
        .map(|&module| results.checks(module).file.path.clone())
        .collect()
}

/// The message of each diagnostic a compile of `program` with `results`
/// reports, in order.
fn messages(program: &model::program::Program, results: &Results) -> Vec<String> {
    let message = |diagnostic: Diagnostic| diagnostic.message;
    reported(program, results)
        .into_iter()
        .map(message)
        .collect()
}

/// The messages of a first compile of `program` for the machine named
/// `target`.
fn messages_on(program: &model::program::Program, target: &str) -> Vec<String> {
    let target = machine::Machine::named(target).unwrap();
    let found = run(program, target, Results::reusable(), false, &mut |_| {});
    messages(program, &found)
}

const UTILS: (&str, &str) = (
    "app:utils",
    "fn Add(a: i32, b: i32) -> i32 { return a + b; }",
);
const OTHER: (&str, &str) = ("app:other", "fn Other() {}");
const MAIN: (&str, &str) = (
    "app:main",
    "import \"app:utils\";
        import \"app:other\";
        fn main() { let sum = utils::Add(1, 2); }
        fn wrong() { let flag: bool = 1; }",
);

/// A checker error inside a declaration is owned by it, so it can follow
/// the declaration when the file changes around it; its place is the same.
#[test]
fn an_error_in_a_declaration_is_owned_by_it() {
    let text = "fn helper() {}\nfn main() { let flag: bool = 1; }";
    let program = load(&[("app:main", text)]);
    let results = run(&program, x86_64(), Results::reusable(), false, &mut |_| {});
    let reported = reported(&program, &results);
    let label = &reported.first().expect("one error").labels[0];
    let Owner::Declaration(definition) = label.at.owner else {
        panic!("owned by its file: {label:?}");
    };
    assert_eq!(
        model::program::declared_path(&program.modules, definition),
        "main"
    );
    let map = program.source_map();
    let (file, span) = map.locate(&label.at);
    assert_eq!(file.slice(span), "1");
}

#[test]
fn an_unchanged_program_is_not_checked_again() {
    let (first, checked) = recompile(&[UTILS, OTHER, MAIN], Results::reusable());
    assert_eq!(checked, ["app:other", "app:utils", "app:main"]);
    let program = load(&[UTILS, OTHER, MAIN]);
    let found = messages(&program, &first);
    assert_eq!(found, ["mismatched types: expected `bool`, found `i32`"]);
    let (second, checked) = recompile(&[UTILS, OTHER, MAIN], first);
    assert!(checked.is_empty(), "{checked:?}");
    assert_eq!(messages(&program, &second), found);
}

#[test]
fn a_body_edit_checks_only_its_module() {
    let (first, _) = recompile(&[UTILS, OTHER, MAIN], Results::reusable());
    let utils = (
        "app:utils",
        "fn Add(a: i32, b: i32) -> i32 { return b + a; }",
    );
    let (second, checked) = recompile(&[utils, OTHER, MAIN], first);
    assert_eq!(checked, ["app:utils"]);
    let reused: Vec<String> = reused_files(&second);
    assert_eq!(
        reused,
        [
            "/peeper-build-test/src/other.peep",
            "/peeper-build-test/src/main.peep"
        ]
    );
}

/// Compiles `modules` after `previous`, as `recompile` does, and gives the
/// functions it checked again, by name.
fn rechecked_functions(modules: &[(&str, &str)], previous: Results) -> (Results, Vec<String>) {
    let program = load(modules);
    let mut checked: Vec<String> = Vec::new();
    let results = run(
        &program,
        x86_64(),
        previous,
        false,
        &mut |CheckedFunction { function, .. }| {
            checked.push(model::program::declared_path(
                &program.modules,
                function.definition,
            ));
        },
    );
    (results, checked)
}

/// The functions of the per-declaration tests: three independent bodies.
fn three_functions(add: &str, between: &str, sub: &str) -> String {
    format!(
        "fn Add(a: i32, b: i32) -> i32 {{ {add} }}\n{between}fn Sub(a: i32, b: i32) -> i32 {{ {sub} }}\nfn Mul(a: i32, b: i32) -> i32 {{ return a * b; }}"
    )
}

#[test]
fn a_body_edit_checks_only_its_declaration() {
    let first = three_functions("return a + b;", "", "return a - b;");
    let (results, _) = rechecked_functions(&[("app:main", &first)], Results::reusable());
    let edited = three_functions("return b + a;", "", "return a - b;");
    let (_, checked) = rechecked_functions(&[("app:main", &edited)], results);
    assert_eq!(checked, ["Add"]);
}

#[test]
fn a_comment_between_declarations_checks_none() {
    let first = three_functions("return a + b;", "", "return a - b;");
    let (results, _) = rechecked_functions(&[("app:main", &first)], Results::reusable());
    let edited = three_functions("return a + b;", "// a note\n", "return a - b;");
    let (_, checked) = rechecked_functions(&[("app:main", &edited)], results);
    assert!(checked.is_empty(), "{checked:?}");
}

#[test]
fn a_comment_inside_a_body_checks_that_declaration() {
    let first = three_functions("return a + b;", "", "return a - b;");
    let (results, _) = rechecked_functions(&[("app:main", &first)], Results::reusable());
    let edited = three_functions("return a + b;", "", "// a note\n return a - b;");
    let (_, checked) = rechecked_functions(&[("app:main", &edited)], results);
    assert_eq!(checked, ["Sub"]);
}

/// A reused declaration's error moves with it: a line added above shows it
/// on its new line, where a fresh compile shows it.
#[test]
fn a_moved_declarations_error_is_shown_where_it_now_is() {
    let first = three_functions("return a + b;", "", "let wrong: bool = 1; return a - b;");
    let (results, _) = rechecked_functions(&[("app:main", &first)], Results::reusable());
    let edited = format!("// a line above\n{first}");
    let program = load(&[("app:main", &edited)]);
    let (reused, checked) = rechecked_functions(&[("app:main", &edited)], results);
    assert!(checked.is_empty(), "{checked:?}");
    let fresh = run(&program, x86_64(), Results::reusable(), false, &mut |_| {});
    let map = program.source_map();
    let place = |results: &Results| -> Vec<(usize, usize)> {
        (reported(&program, results).iter())
            .map(|diagnostic| {
                let (file, span) = map.locate(&diagnostic.labels[0].at);
                file.position(span.start as usize)
            })
            .collect()
    };
    // `Sub` was on line 2; the line added above moves it to line 3.
    assert_eq!(place(&reused)[0].0, 3);
    assert_eq!(place(&reused), place(&fresh));
}

/// The modules of the copy tests: `left` and `right` both call `Wrap(300)`.
fn wrapping(wrap_body: &str) -> [(&'static str, String); 3] {
    [
        (
            "app:boxes",
            format!(
                "struct Box<T> {{ value: T }}\nfn Wrap<T>(value: T) -> Box<T> {{ {wrap_body} }}"
            ),
        ),
        (
            "app:left",
            "import \"app:boxes\";\nfn Left() -> i32 { return boxes::Wrap(300).value; }"
                .to_string(),
        ),
        (
            "app:right",
            "import \"app:boxes\";\nfn Right() -> i32 { return boxes::Wrap(300).value; }"
                .to_string(),
        ),
    ]
}

/// Two modules call one copy: it is checked and built once, and its body is
/// given to the other module too, which writes it without checking it.
#[test]
fn a_copy_used_by_two_modules_is_made_once() {
    let modules = wrapping("return .{ value = value };");
    let modules: Vec<(&str, &str)> = modules
        .iter()
        .map(|(path, text)| (*path, text.as_str()))
        .collect();
    let program = load(&modules);
    let (mut checked, mut handed) = (0, Vec::new());
    run(
        &program,
        x86_64(),
        Results::reusable(),
        false,
        &mut |function: CheckedFunction| {
            if function.function.arguments == ids::ConstArguments::NONE {
                return;
            }
            match function.thir {
                Some(_) => checked += 1,
                None => handed.push(function.module),
            }
        },
    );
    assert_eq!(checked, 1, "`Wrap<i32>` is checked once");
    assert_eq!(
        handed.len(),
        1,
        "and given to the second module that calls it"
    );
}

/// Editing a generic's body checks its copy again, not the modules that
/// call it, whose reads of the copy's type are the same, but for the first:
/// settling makes no copy, so the first caller is checked again and makes
/// it, which the second then reuses.
#[test]
fn a_generic_body_edit_checks_its_copies_not_their_users() {
    let first = wrapping("return .{ value = value };");
    let first: Vec<(&str, &str)> = first
        .iter()
        .map(|(path, text)| (*path, text.as_str()))
        .collect();
    let (results, _) = rechecked_functions(&first, Results::reusable());
    let edited = wrapping("let kept = value; return .{ value = kept };");
    let edited: Vec<(&str, &str)> = edited
        .iter()
        .map(|(path, text)| (*path, text.as_str()))
        .collect();
    let (_, checked) = rechecked_functions(&edited, results);
    assert_eq!(
        checked,
        ["Left", "Wrap"],
        "the first caller, then `Wrap<i32>`"
    );
}

/// A run at compile time of a function whose body result is reused uses its
/// kept MIR: checking the body again would trip `Session::build`'s check,
/// and the value is what a fresh compile works out.
#[test]
fn a_run_of_a_reused_body_checks_nothing_again() {
    let utils = ("app:utils", "fn Twice(n: i32) -> i32 { return n * 2; }");
    let main = |given: i32| {
        format!(
            "import \"app:utils\";\nconst Width: i32 = utils::Twice({given});\nfn main() {{ let w: [6]u8 = [Width]u8{{}}; }}"
        )
    };
    let first = main(3);
    let (results, _) = rechecked_functions(&[utils, ("app:main", &first)], Results::reusable());
    // `Width` is checked again and runs `Twice`, whose body is reused.
    let edited = main(4);
    let (reused, checked) = rechecked_functions(&[utils, ("app:main", &edited)], results);
    assert!(!checked.contains(&"Twice".to_string()), "{checked:?}");
    let (fresh, _) = rechecked_functions(&[utils, ("app:main", &edited)], Results::reusable());
    let program = load(&[utils, ("app:main", &edited)]);
    let shown = messages(&program, &reused);
    assert_eq!(shown, messages(&program, &fresh));
    assert!(!shown.is_empty(), "`[8]u8` is not `[6]u8`");
}

/// The modules of the slot tests: `user` reads `lib::Two` alone.
const LIB: (&str, &str) = (
    "app:lib",
    "fn Ten() -> i32 { return 10; }\nfn Two() -> i32 { return 2; }",
);
const USER: (&str, &str) = (
    "app:user",
    "import \"app:lib\";\nfn Use() -> i32 { return lib::Two(); }",
);
const USES: (&str, &str) = (
    "app:main",
    "import \"app:user\";\nfn main() { let x = user::Use(); }",
);

/// A declaration keeps its slot when another is written above it, so a
/// module that reads it is not checked again: only its own module is.
#[test]
fn a_declaration_moved_down_keeps_its_readers() {
    let first = load(&[LIB, USER, USES]);
    let (results, _) = checked_modules(&first, Results::reusable());
    let lib = (
        "app:lib",
        "fn Zero() -> i32 { return 0; }\nfn Ten() -> i32 { return 10; }\nfn Two() -> i32 { return 2; }",
    );
    let second = load_after(&[lib, USER, USES], project::Load::Reuse(&first));
    let (results, checked) = checked_modules(&second, results);
    assert_eq!(checked, ["app:lib"]);
    let shown = messages(&second, &results);
    assert!(shown.is_empty(), "{shown:?}");
}

/// A declaration removed, across a load that is not checked, and written
/// again takes its slot back: what was found before still holds, so the
/// program, as it was, is not checked again.
#[test]
fn a_declaration_written_again_keeps_its_slot() {
    let first = load(&[LIB, USER, USES]);
    let (results, _) = checked_modules(&first, Results::reusable());
    let lib = (
        "app:lib",
        "import \"app:missing\";\nfn Ten() -> i32 { return 10; }",
    );
    let unchecked = load_after(&[lib, USER, USES], project::Load::Reuse(&first));
    assert!(!unchecked.checkable);
    let third = load_after(&[LIB, USER, USES], project::Load::Reuse(&unchecked));
    let (results, checked) = checked_modules(&third, results);
    assert!(checked.is_empty(), "{checked:?}");
    let shown = messages(&third, &results);
    assert!(shown.is_empty(), "{shown:?}");
}

/// A name declared twice keeps its first declaration, so a module that
/// reads it is not checked again when a second one is written: only the
/// module that declares both is, and reports it.
#[test]
fn a_second_declaration_of_a_name_keeps_its_readers() {
    let first = load(&[LIB, USER, USES]);
    let (results, _) = checked_modules(&first, Results::reusable());
    let lib = (
        "app:lib",
        "fn Ten() -> i32 { return 10; }\nfn Two() -> i32 { return 2; }\nfn Two() -> i32 { return 3; }",
    );
    let second = load_after(&[lib, USER, USES], project::Load::Reuse(&first));
    let (results, checked) = checked_modules(&second, results);
    assert_eq!(checked, ["app:lib"]);
    let reused: Vec<String> = reused_files(&results);
    assert!(
        reused.iter().any(|path| path.ends_with("user.peep")),
        "{reused:?}"
    );
    let (fresh, _) = checked_modules(&second, Results::reusable());
    assert_eq!(messages(&second, &results), messages(&second, &fresh));
}

/// An alias given another type checks again a module that reads a
/// signature naming it, though the signature's text is the same, as a
/// fresh compile does.
#[test]
fn an_alias_edit_checks_readers_of_a_signature_naming_it() {
    let lib = ("app:lib", "type M = i32;\nfn F() -> M { return 1; }");
    let main = (
        "app:main",
        "import \"app:lib\";\nfn main() { let a: i32 = lib::F(); }",
    );
    let (first, _) = recompile(&[lib, main], Results::reusable());
    assert_eq!(messages(&load(&[lib, main]), &first), Vec::<String>::new());
    let edited = ("app:lib", "type M = i64;\nfn F() -> M { return 1; }");
    let (second, checked) = recompile(&[edited, main], first);
    assert_eq!(checked, ["app:lib", "app:main"]);
    let (fresh, _) = recompile(&[edited, main], Results::reusable());
    let program = load(&[edited, main]);
    assert_eq!(messages(&program, &second), messages(&program, &fresh));
}

/// A compile for another target reuses nothing of one before: its type
/// table lays types out for the target it was made for.
#[test]
fn a_compile_for_another_target_reuses_nothing() {
    let main = (
        "app:main",
        "struct P { x: usize }\nfn main() { let p = P::{ x = 1 }; }",
    );
    let loaded = load(&[main]);
    let (first, _) = checked_modules(&loaded, Results::reusable());
    let i686 = machine::Machine::named("i686-linux").unwrap();
    let mut checked = Vec::new();
    run(
        &loaded,
        i686,
        first,
        false,
        &mut |CheckedFunction { module, .. }| {
            checked.push(loaded.modules[module.index()].path.clone());
        },
    );
    assert_eq!(checked, ["app:main"]);
}

#[test]
fn a_signature_edit_checks_its_importers() {
    let (first, _) = recompile(&[UTILS, OTHER, MAIN], Results::reusable());
    let utils = (
        "app:utils",
        "fn Add(a: i64, b: i64) -> i64 { return a + b; }",
    );
    let (_, checked) = recompile(&[utils, OTHER, MAIN], first);
    assert_eq!(checked, ["app:utils", "app:main"]);
}

/// A type's function moved to another type is a new name for its importers.
#[test]
fn a_function_moved_to_another_type_checks_its_importers() {
    let utils = |owner: &str| {
        format!("struct Point {{ x: i32 }}\nstruct Line {{ x: i32 }}\nfn {owner}::Make() {{}}")
    };
    let (point, line) = (utils("Point"), utils("Line"));
    let main = (
        "app:main",
        "import \"app:utils\";\nfn main() { utils::Point::Make(); }",
    );
    let (first, _) = recompile(&[("app:utils", &point), main], Results::reusable());
    let (second, checked) = recompile(&[("app:utils", &line), main], first);
    assert_eq!(checked, ["app:utils", "app:main"]);
    let program = load(&[("app:utils", &line), main]);
    assert_eq!(
        messages(&program, &second),
        ["unknown name `Make` in type `Point`"]
    );
}

#[test]
fn a_struct_field_edit_checks_its_importers() {
    let utils = |point: &str| format!("fn Add(a: i32, b: i32) -> i32 {{ return a + b; }}\n{point}");
    let (start, retyped, renamed) = (
        utils("struct Point { x: i32 }"),
        utils("struct Point { x: i64 }"),
        utils("struct Point { y: i64 }"),
    );
    let main = (
        "app:main",
        "import \"app:utils\";\nfn main(point: utils::Point) {}",
    );
    let (first, _) = recompile(&[("app:utils", &start), main], Results::reusable());
    let (second, checked) = recompile(&[("app:utils", &retyped), main], first);
    // `Add` reads nothing of `Point`, so it is reused.
    assert_eq!(checked, ["app:main"], "a field's type");
    let (_, checked) = recompile(&[("app:utils", &renamed), main], second);
    assert_eq!(checked, ["app:main"], "a field's name");
}

/// A `match` over an imported enum is checked again when a case is added,
/// as it no longer handles every case, and when cases change order, as
/// each case's number does.
#[test]
fn an_enum_case_edit_checks_its_importers() {
    let main = (
        "app:main",
        "import \"app:utils\";
fn Number(shape: utils::Shape) -> i32 {
    match shape {
        utils::Shape::Empty => {
            return 0;
        }
        utils::Shape::Circle::(radius) => {
            return radius;
        }
    }
}",
    );
    let start = ("app:utils", "enum Shape { Empty, Circle: i32 }");
    let added = (
        "app:utils",
        "enum Shape { Empty, Circle: i32, Square: i32 }",
    );
    let reordered = ("app:utils", "enum Shape { Circle: i32, Empty }");
    let (first, _) = recompile(&[start, main], Results::reusable());
    let (second, checked) = recompile(&[added, main], first);
    assert_eq!(checked, ["app:main"], "a case added");
    let fresh = recompile(&[added, main], Results::reusable()).0;
    let program = load(&[added, main]);
    assert_eq!(messages(&program, &second), messages(&program, &fresh));
    assert_eq!(
        messages(&program, &second),
        ["`match` does not handle `Shape::Square`"]
    );
    let (third, checked) = recompile(&[reordered, main], second);
    assert_eq!(checked, ["app:main"], "cases reordered");
    assert!(messages(&load(&[reordered, main]), &third).is_empty());
}

/// `main` names `utils` nowhere, but holds its struct through `other`'s, so
/// a field's edit reaches it; an edit of a body does not.
#[test]
fn a_struct_field_edit_reaches_importers_through_a_struct() {
    let utils =
        |field: &str, body: &str| format!("struct Item {{ {field} }}\nfn Used() {{ {body} }}");
    let (start, retyped, rebuilt) = (
        utils("x: i32", ""),
        utils("x: i64", ""),
        utils("x: i64", "let a = 1;"),
    );
    let other = (
        "app:other",
        "import \"app:utils\";
        struct Holder { item: utils::Item }
        fn Other() {}",
    );
    let main = (
        "app:main",
        "import \"app:other\";
        fn main(held: other::Holder) {}",
    );
    let (first, _) = recompile(&[("app:utils", &start), other, main], Results::reusable());
    let (second, checked) = recompile(&[("app:utils", &retyped), other, main], first);
    assert_eq!(checked, ["app:main"]);
    let (_, checked) = recompile(&[("app:utils", &rebuilt), other, main], second);
    assert_eq!(checked, ["app:utils"]);
}

/// Marking a function `unsafe` makes each call of it outside `unsafe` code
/// an error, in a module that imports it too, after an edit as well.
#[test]
fn marking_a_function_unsafe_reaches_its_callers() {
    let utils = |mark: &str| format!("{mark}fn Run() {{}}");
    let (safe, marked) = (utils(""), utils("unsafe "));
    let main = (
        "app:main",
        "import \"app:utils\";\nfn main() { utils::Run(); unsafe utils::Run(); }",
    );
    let (first, _) = recompile(&[("app:utils", &safe), main], Results::reusable());
    let program = load(&[("app:utils", &safe), main]);
    assert_eq!(messages(&program, &first), [] as [&str; 0]);
    let (second, checked) = recompile(&[("app:utils", &marked), main], first);
    assert_eq!(checked, ["app:utils", "app:main"]);
    let program = load(&[("app:utils", &marked), main]);
    assert_eq!(
        messages(&program, &second),
        ["calling `utils::Run` is allowed only in `unsafe` code"]
    );
}

/// `main` reads a field of a struct it never names, which points to itself,
/// through the pointer `other`'s function gives, so a field's edit reaches
/// it: a new type, and a new name, which is an error in `main`.
#[test]
fn a_struct_field_edit_reaches_importers_through_a_pointer() {
    let utils = |field: &str| format!("struct Item {{ next: *Item, {field} }}\nfn Used() {{}}");
    let (start, retyped, renamed) = (utils("x: i32"), utils("x: i64"), utils("y: i64"));
    let other = (
        "app:other",
        "import \"app:utils\";
        fn First() -> *utils::Item { return none; }",
    );
    let main = (
        "app:main",
        "import \"app:other\";
        fn main() { unsafe println(other::First().*.x); }",
    );
    let (first, _) = recompile(
        &[PRINTING, ("app:utils", &start), other, main],
        Results::reusable(),
    );
    let program = load(&[PRINTING, ("app:utils", &start), other, main]);
    assert_eq!(messages(&program, &first), [] as [&str; 0]);
    let (second, checked) = recompile(&[PRINTING, ("app:utils", &retyped), other, main], first);
    assert_eq!(checked, ["app:other", "app:main"]);
    let (third, checked) = recompile(&[PRINTING, ("app:utils", &renamed), other, main], second);
    assert_eq!(checked, ["app:other", "app:main"]);
    let program = load(&[PRINTING, ("app:utils", &renamed), other, main]);
    assert_eq!(messages(&program, &third), ["`Item` has no field `x`"]);
}

/// `main` reads the struct `maker::Make()` gives, which `point` declares and
/// `main` never names, and its field and method. An edit of `point` that
/// changes none of what a module read reuses that module; one that does
/// checks it again, finding what a fresh compile finds.
#[test]
fn an_importer_is_checked_again_only_for_what_it_read() {
    let point = |fields: &str, made: &str, get: &str, extra: &str| {
        format!(
            "struct Point {{ {fields} }}
            fn New() -> Point {{ return Point::{{ {made} }}; }}
            {get}
            {extra}"
        )
    };
    let get = "fn Point::Get(&self) -> i32 { return self.y; }";
    let start = point("x: i32, y: i32", "x = 1, y = 2", get, "");
    let added = point("x: i32, y: i32", "x = 1, y = 2", get, "fn Unused() {}");
    let retyped = point("x: i64, y: i32", "x = 1, y = 2", get, "");
    let deleted = point("y: i32", "y = 2", get, "");
    let static_get = "fn Point::Get(p: &Point) -> i32 { return p.y; }";
    let made_static = point("x: i32, y: i32", "x = 1, y = 2", static_get, "");
    let maker = (
        "app:maker",
        "import \"app:point\";\nfn Make() -> point::Point { return point::New(); }",
    );
    let main = (
        "app:main",
        "import \"app:maker\";\nfn main() { let p = maker::Make(); let x = p.x; let got = p.Get(); }",
    );
    let edits = [
        (&added, vec!["app:point"]),
        (&retyped, vec!["app:point", "app:maker", "app:main"]),
        (&deleted, vec!["app:point", "app:maker", "app:main"]),
        (&made_static, vec!["app:point", "app:main"]),
    ];
    for (edited, expected) in edits {
        let (first, _) = recompile(&[("app:point", &start), maker, main], Results::reusable());
        let program = [("app:point", edited.as_str()), maker, main];
        let (second, checked) = recompile(&program, first);
        assert_eq!(checked, expected, "{edited}");
        let (fresh, _) = recompile(&program, Results::reusable());
        assert_eq!(
            messages(&load(&program), &second),
            messages(&load(&program), &fresh),
            "{edited}"
        );
    }
}

/// A module keeps another module's declarations by their slots (a `DefId`
/// in its type table, an editor's facts). A program loaded afresh gives
/// slots in source order, so a module is checked again when a declaration
/// it read moves, though nothing else of it changed; a body edit or a
/// declaration added after it keeps the slots. A load after the program
/// before keeps them anyway (`a_declaration_moved_down_keeps_its_readers`).
#[test]
fn a_module_is_checked_again_when_a_declaration_it_read_moves() {
    let main = (
        "app:main",
        "import \"app:utils\";\nfn main(point: utils::Point) {}",
    );
    let start = ("app:utils", "struct Point { x: i32 }\nfn Other() {}");
    let body = (
        "app:utils",
        "struct Point { x: i32 }\nfn Other() { let a = 1; }",
    );
    let before = (
        "app:utils",
        "fn Added() {}\nstruct Point { x: i32 }\nfn Other() {}",
    );
    let after = (
        "app:utils",
        "struct Point { x: i32 }\nfn Other() {}\nfn Added() {}",
    );
    for (edited, expected) in [
        (before, vec!["app:utils", "app:main"]),
        (body, vec!["app:utils"]),
        (after, vec!["app:utils"]),
    ] {
        let (first, _) = recompile(&[start, main], Results::reusable());
        let (_, checked) = recompile(&[edited, main], first);
        assert_eq!(checked, expected, "{edited:?}");
    }
}

/// A name another module looks up and misses, and the list of names its
/// "did you mean" reads, are what it read too: a name added checks it again.
#[test]
fn a_name_added_checks_the_modules_that_missed_it() {
    let main = (
        "app:main",
        "import \"app:utils\";\nfn main() { utils::Later(); utils::Zzzzzzzz(); }",
    );
    let start = ("app:utils", "fn Other() {}");
    let added = (
        "app:utils",
        "fn Other() {}\nfn Later() {}\nfn Zzzzzzzy() {}",
    );
    let (first, _) = recompile(&[start, main], Results::reusable());
    let (second, checked) = recompile(&[added, main], first);
    assert_eq!(checked, ["app:utils", "app:main"]);
    let (fresh, _) = recompile(&[added, main], Results::reusable());
    let program = load(&[added, main]);
    let shown = |results: &Results| -> Vec<String> {
        let reported = reported(&program, results);
        reported.iter().map(Diagnostic::full_message).collect()
    };
    assert_eq!(shown(&second), shown(&fresh));
}

#[test]
fn errors_come_and_go_with_edits() {
    let (first, _) = recompile(&[UTILS, OTHER, MAIN], Results::reusable());
    let broken = (
        "app:utils",
        "fn Add(a: i32, b: i32) -> i32 { let c: bool = a; return a + b; }",
    );
    // `utils` is checked and `Add` has an error, so it has no loan summary
    // and `main`, which calls it, is checked again and keeps its own error.
    let (second, checked) = recompile(&[broken, OTHER, MAIN], first);
    assert_eq!(checked, ["app:utils", "app:main"]);
    let mismatch = |found: &str| format!("mismatched types: expected `bool`, found `{found}`");
    assert_eq!(
        messages(&load(&[broken, OTHER, MAIN]), &second),
        [mismatch("i32"), mismatch("i32")]
    );
    let (third, checked) = recompile(&[UTILS, OTHER, MAIN], second);
    assert_eq!(checked, ["app:utils", "app:main"]);
    assert_eq!(
        messages(&load(&[UTILS, OTHER, MAIN]), &third),
        [mismatch("i32")]
    );
}

/// A constant's value from a call depends on the called body, which no
/// interface holds: an edit of it checks the constant's module again.
#[test]
fn a_body_edit_checks_the_modules_whose_constants_ran_it() {
    let main = (
        "app:main",
        "import \"app:utils\";
            const DIVISOR = utils::Divisor();
            fn main() { let half = 1 / DIVISOR; }",
    );
    let zero = ("app:utils", "fn Divisor() -> i32 { return 0; }");
    let (first, _) = recompile(&[zero, main], Results::reusable());
    assert_eq!(messages(&load(&[zero, main]), &first), ["division by zero"]);
    let two = ("app:utils", "fn Divisor() -> i32 { return 2; }");
    let (second, checked) = recompile(&[two, main], first);
    assert_eq!(checked, ["app:utils", "app:main"]);
    assert!(
        messages(&load(&[two, main]), &second).is_empty(),
        "{:?}",
        messages(&load(&[two, main]), &second)
    );
}

/// The same through a function of another module that the call reaches.
#[test]
fn a_body_edit_checks_constants_that_reach_it_through_others() {
    let utils = (
        "app:utils",
        "import \"app:other\";\nfn Divisor() -> i32 { return other::Value(); }",
    );
    let main = (
        "app:main",
        "import \"app:utils\";
            const DIVISOR = utils::Divisor();
            fn main() { let half = 1 / DIVISOR; }",
    );
    let zero = ("app:other", "fn Value() -> i32 { return 0; }");
    let (first, _) = recompile(&[zero, utils, main], Results::reusable());
    assert_eq!(
        messages(&load(&[zero, utils, main]), &first),
        ["division by zero"]
    );
    let two = ("app:other", "fn Value() -> i32 { return 2; }");
    let (second, checked) = recompile(&[two, utils, main], first);
    assert_eq!(checked, ["app:other", "app:main"]);
    assert!(
        messages(&load(&[two, utils, main]), &second).is_empty(),
        "{:?}",
        messages(&load(&[two, utils, main]), &second)
    );
}

#[test]
fn an_edited_callee_changes_the_runtime_value_of_an_aggregate_constant() {
    let main = (
        "app:main",
        "import \"app:utils\";
         const Values = utils::Values();
         fn main() -> i32 { return Values[1]; }",
    );
    let before = (
        "app:utils",
        "fn Values() -> [2]i32 { return [2]i32{1, 2}; }",
    );
    let after = (
        "app:utils",
        "fn Values() -> [2]i32 { return [2]i32{1, 7}; }",
    );
    let compile_and_run = |provider, previous| {
        let program = load(&[provider, main]);
        let mut mir = None;
        let results = run(&program, x86_64(), previous, false, &mut |checked| {
            if model::program::declared_path(&program.modules, checked.function.definition)
                == "main"
            {
                mir = checked.mir.map(|body| (checked.function.definition, body));
            }
        });
        assert!(
            messages(&program, &results).is_empty(),
            "{:?}",
            messages(&program, &results)
        );
        let (definition, mir) = mir.expect("the changed constant invalidates main's MIR");
        let outcome = eval::interpreter::program::run(definition, &mir, x86_64(), &|_| None);
        (
            results,
            outcome.ending.expect("main returns its projected value"),
        )
    };
    let (previous, old) = compile_and_run(before, Results::reusable());
    let (_, incremental) = compile_and_run(after, previous);
    let (_, fresh) = compile_and_run(after, Results::reusable());
    assert_eq!((old, incremental, fresh), (2, 7, 7));
}

#[test]
fn an_edited_const_callee_invalidates_the_table_that_built_the_generic_copy() {
    let generic = (
        "app:generic",
        "import \"app:provider\";
         fn Divide(const N: i32) -> i32 {
             const D = provider::Values(N)[1];
             return 10 / D;
         }",
    );
    let main = (
        "app:main",
        "import \"app:generic\";\nfn main() { generic::Divide(2); }",
    );
    let before = (
        "app:provider",
        "fn Values(n: i32) -> [2]i32 { return [2]i32{n, 2}; }",
    );
    let after = (
        "app:provider",
        "fn Values(n: i32) -> [2]i32 { return [2]i32{n, 0}; }",
    );
    let (previous, _) = recompile(&[before, generic, main], Results::reusable());
    assert_eq!(
        messages(&load(&[before, generic, main]), &previous),
        Vec::<String>::new()
    );
    let (incremental, _) = recompile(&[after, generic, main], previous);
    let (fresh, _) = recompile(&[after, generic, main], Results::reusable());
    assert_eq!(
        messages(&load(&[after, generic, main]), &fresh),
        ["division by zero"]
    );
    assert_eq!(
        messages(&load(&[after, generic, main]), &incremental),
        messages(&load(&[after, generic, main]), &fresh)
    );
}

/// A length is any number, so it must not read as the kind of the type after
/// it: one of these lengths is `Type::Range`'s place in the enum, which
/// `[2][length]i32` and `[2]range[i32]` would then share.
#[test]
fn an_array_length_does_not_read_as_a_type() {
    let main = (
        "app:main",
        "import \"app:utils\";\nfn main() { }\nfn Use(a: [2]range[i32]) { utils::Take(a); }",
    );
    let range = ("app:utils", "fn Take(a: [2]range[i32]) { }");
    for length in 0..32 {
        let lengths = format!("fn Take(a: [2][{length}]i32) {{ }}");
        let (first, _) = recompile(&[("app:utils", &lengths), main], Results::reusable());
        let (second, checked) = recompile(&[range, main], first);
        assert_eq!(checked, ["app:utils", "app:main"], "{length}");
        assert!(
            messages(&load(&[range, main]), &second).is_empty(),
            "{:?}",
            messages(&load(&[range, main]), &second)
        );
    }
}

#[test]
fn a_reused_module_reports_its_errors_once() {
    let utils = (
        "app:utils",
        "fn Bad(x: Missing) {}
            fn Good() {}",
    );
    let main = (
        "app:main",
        "import \"app:utils\";\nfn main() { utils::Bad(1); }\nfn clean() {}",
    );
    let (first, _) = recompile(&[utils, main], Results::reusable());
    let found = messages(&load(&[utils, main]), &first);
    assert_eq!(found, ["unknown type `Missing`"]);
    let edited = (
        "app:main",
        "import \"app:utils\";\nfn main() { utils::Bad(2); }\nfn clean() {}",
    );
    let (second, checked) = recompile(&[utils, edited], first);
    assert_eq!(checked, ["app:main"]);
    assert_eq!(messages(&load(&[utils, edited]), &second), found);
}

const STORE_CALLER: (&str, &str) = (
    "app:main",
    "import \"app:utils\";
        fn main() { let z = 0; let mut y = 2; let mut r = &z; utils::Store(&mut r, &y); y = 3; let read = r.*; }",
);

const STORE_CHANGED: &str = "`y` is changed while a reference to it is still in use";

/// A body that starts storing a reference through a parameter changes its
/// loan summary, so its unchanged callers are checked again.
#[test]
fn a_store_added_to_a_body_checks_its_callers() {
    let keeps = ("app:utils", "fn Store(r: &mut &i32, v: &i32) {}");
    let (first, _) = recompile(&[keeps, STORE_CALLER], Results::reusable());
    assert!(
        messages(&load(&[keeps, STORE_CALLER]), &first).is_empty(),
        "{:?}",
        messages(&load(&[keeps, STORE_CALLER]), &first)
    );
    let stores = ("app:utils", "fn Store(r: &mut &i32, v: &i32) { r.* = v; }");
    let (second, checked) = recompile(&[stores, STORE_CALLER], first);
    assert_eq!(checked, ["app:utils", "app:main"]);
    assert_eq!(
        messages(&load(&[stores, STORE_CALLER]), &second),
        [STORE_CHANGED]
    );
}

/// A reused module's bodies are not checked, so the loan summaries of its
/// functions come from the compile that checked them.
#[test]
fn a_reused_module_keeps_its_loan_summaries() {
    let stores = ("app:utils", "fn Store(r: &mut &i32, v: &i32) { r.* = v; }");
    let (first, _) = recompile(&[stores, STORE_CALLER], Results::reusable());
    assert_eq!(
        messages(&load(&[stores, STORE_CALLER]), &first),
        [STORE_CHANGED]
    );
    let edited = (
        "app:main",
        "import \"app:utils\";
        fn main() { let z = 0; let mut y = 2; let mut r = &z; utils::Store(&mut r, &y); y = 4; let read = r.*; }",
    );
    let (second, checked) = recompile(&[stores, edited], first);
    assert_eq!(checked, ["app:main"]);
    assert_eq!(messages(&load(&[stores, edited]), &second), [STORE_CHANGED]);
}

/// An array's length must fit the target's `usize`, which its `len` is:
/// 2^32 does on a 64-bit target, not on a 32-bit one, where 2^32 - 1
/// still does.
#[test]
fn array_lengths_fit_the_target_usize() {
    let program = load(&[(
        "app:main",
        // Of values that take no bytes, so only the length is too big.
        "struct Empty {}
            fn main() { let a: [4294967296]Empty; let b: [4294967295]Empty; }",
    )]);
    let at = |target| messages_on(&program, target);
    assert_eq!(
        at("i686-linux"),
        ["an array length must fit `usize`, of 32 bits"]
    );
    assert!(at("x86_64-linux").is_empty(), "{:?}", at("x86_64-linux"));
}

/// A value must take at most `isize::MAX` bytes of the target, as LLVM
/// counts the bytes of a copy as signed.
#[test]
fn values_fit_the_target() {
    let program = load(&[(
        "app:main",
        "struct Halves { a: [1073741824]u8, b: [1073741824]u8 }
            fn main() { let fits: [2147483647]u8; let over: [2147483648]u8; }",
    )]);
    let at = |target| messages_on(&program, target);
    let too_big = |text| {
        format!("`{text}` is too big for i686-linux, where a value takes at most 2147483647 bytes")
    };
    assert_eq!(
        at("i686-linux"),
        [too_big("Halves"), too_big("[2147483648]u8")]
    );
    assert!(at("x86_64-linux").is_empty(), "{:?}", at("x86_64-linux"));
}

/// An `extern` integer must be one C has on the target: at most 128 bits
/// on AArch64.
#[test]
fn extern_integers_are_ones_c_has() {
    let program = load(&[(
        "app:main",
        "#[extern(\"c_wide\")]\nfn wide(a: i128, b: i129) -> i200;",
    )]);
    let at = |target| messages_on(&program, target);
    let none =
        |text| format!("C has no `{text}` on aarch64-linux, whose integers have at most 128 bits");
    assert_eq!(at("aarch64-linux"), [none("i129"), none("i200")]);
    assert!(at("x86_64-linux").is_empty(), "{:?}", at("x86_64-linux"));
}

/// A diagnostic may point into another module's file, here where the type
/// a local is named after is declared. A comment that moves that
/// declaration changes nothing either reads, so nothing is checked again,
/// and the label moves with the type.
#[test]
fn a_label_in_another_file_follows_its_edit() {
    let main = ("app:main", "fn main() { let Point = 1; }");
    let prelude = ("core:global", "struct Point {}");
    let (first, _) = recompile(&[prelude, main], Results::reusable());
    let moved = ("core:global", "// moved down\nstruct Point {}");
    let program = load(&[moved, main]);
    let (second, checked) = checked_modules(&program, first);
    let map = program.source_map();
    assert!(checked.is_empty(), "{checked:?}");
    let reported = reported(&program, &second);
    let labels: Vec<(String, u32)> = (reported.iter())
        .flat_map(|diagnostic| &diagnostic.labels)
        .map(|label| (map.locate(&label.at).0.path.clone(), label.at.span.start))
        .collect();
    let declared = (
        "/peeper-build-test/libs/core/src/global.peep".to_owned(),
        21,
    );
    assert!(labels.contains(&declared), "{labels:?}");
}

#[test]
fn a_prelude_edit_checks_what_it_changes() {
    let prelude = ("core:global", "const Stdout: i32 = 1;\nfn Helper() {}");
    let main = ("app:main", "fn main() { let out = Stdout; }");
    let (first, _) = recompile(&[prelude, main], Results::reusable());
    let body = (
        "core:global",
        "const Stdout: i32 = 1;\nfn Helper() { let a = 1; }",
    );
    let (second, checked) = recompile(&[body, main], first);
    assert_eq!(checked, ["core:global"]);
    let value = (
        "core:global",
        "const Stdout: i32 = 2;\nfn Helper() { let a = 1; }",
    );
    let (third, checked) = recompile(&[value, main], second);
    assert_eq!(checked, ["app:main"]);
    assert!(
        messages(&load(&[value, main]), &third).is_empty(),
        "{:?}",
        messages(&load(&[value, main]), &third)
    );
}

/// What each name stands for is part of a module's list of names: the
/// suggestion for an unknown type reads only the types in it, so a
/// function that becomes a type of the same name is suggested after the
/// edit as by a fresh compile.
#[test]
fn a_name_that_changes_kind_changes_the_suggestions() {
    let function = ("core:global", "fn Pointy() {}");
    let main = ("app:main", "fn main() { let p: Pointx = 1; }");
    let (first, _) = recompile(&[function, main], Results::reusable());
    assert_eq!(
        messages(&load(&[function, main]), &first),
        ["unknown type `Pointx`"]
    );
    let type_named = ("core:global", "struct Pointy {}");
    let (second, _) = recompile(&[type_named, main], first);
    let (fresh, _) = recompile(&[type_named, main], Results::reusable());
    let program = load(&[type_named, main]);
    let full = |results: &Results| -> Vec<String> {
        let reported = reported(&program, results);
        reported.iter().map(Diagnostic::full_message).collect()
    };
    assert!(full(&fresh)[0].contains("`Pointy`"), "{:?}", full(&fresh));
    assert_eq!(full(&second), full(&fresh));
}

/// A reused module's kept table names declarations by their places, so one
/// that moved is not read through it: `maker` is checked again, and
/// `user`, checked again for its own edit, finds `Point`, not what took
/// `Point`'s place.
#[test]
fn a_kept_table_names_no_declaration_that_moved() {
    let point = ("app:point", "struct Point { x: i32 }");
    let maker = (
        "app:maker",
        "import \"app:point\";\nfn Make() -> point::Point { return point::Point::{ x = 1 }; }",
    );
    let user = |text: &'static str| ("app:user", text);
    let main = ("app:main", "import \"app:user\";\nfn main() {}");
    let using = "import \"app:maker\";\nfn Use() { let wrong: i32 = maker::Make(); }";
    let (first, _) = recompile(&[point, maker, user(using), main], Results::reusable());
    let moved = (
        "app:point",
        "struct Other { y: bool }\nstruct Point { x: i32 }",
    );
    let edited = "import \"app:maker\";\nfn Use() { let wrong: i32 = maker::Make();  }";
    let program = [moved, maker, user(edited), main];
    let (second, checked) = recompile(&program, first);
    assert_eq!(checked, ["app:maker", "app:user"]);
    let (fresh, _) = recompile(&program, Results::reusable());
    assert_eq!(
        messages(&load(&program), &second),
        messages(&load(&program), &fresh)
    );
    assert!(
        messages(&load(&program), &second)[0].contains("Point"),
        "{:?}",
        messages(&load(&program), &second)
    );
}

/// A module an import adds before others takes a new id, so the others
/// keep theirs and their tables: `maker` is reused, and so is `main`'s
/// function, which the new import line moves but does not change.
#[test]
fn a_module_added_before_others_keeps_their_tables() {
    let point = ("app:point", "struct Point { x: i32 }");
    let maker = (
        "app:maker",
        "import \"app:point\";\nfn Make() -> point::Point { return point::Point::{ x = 1 }; }",
    );
    let main = (
        "app:main",
        "import \"app:maker\";\nfn main() { let wrong: i32 = maker::Make(); }",
    );
    let before = load(&[point, maker, main]);
    let (first, _) = checked_modules(&before, Results::reusable());
    let added = ("app:added", "struct Other { y: bool }");
    let importing = (
        "app:main",
        "import \"app:added\";\nimport \"app:maker\";\nfn main() { let wrong: i32 = maker::Make(); }",
    );
    let program = [added, point, maker, importing];
    let after = load_after(&program, project::Load::Reuse(&before));
    let (second, checked) = checked_modules(&after, first);
    assert!(checked.is_empty(), "{checked:?}");
    let reused: Vec<String> = reused_files(&second);
    assert_eq!(
        reused,
        [
            "/peeper-build-test/src/point.peep",
            "/peeper-build-test/src/maker.peep",
            "/peeper-build-test/src/main.peep"
        ]
    );
    let (fresh, _) = recompile(&program, Results::reusable());
    assert_eq!(messages(&after, &second), messages(&load(&program), &fresh));
    assert!(
        messages(&after, &second)[0].contains("Point"),
        "{:?}",
        messages(&after, &second)
    );
}

/// A program loaded afresh, whose ids are not the ones a previous compile
/// named modules by, reuses none of that compile's results: here `a` and `b`
/// swap ids, and `main`, whose text is as it was, would read one as the other.
#[test]
fn a_program_loaded_afresh_with_other_ids_reuses_nothing() {
    let a = ("app:a", "struct A { x: i32 }");
    let b = ("app:b", "struct B { y: bool }");
    let main = (
        "app:main",
        "import \"app:a\";\nimport \"app:b\";\nfn main(first: a::A, second: b::B) {}",
    );
    let (first, _) = recompile(&[a, b, main], Results::reusable());
    let a_imports_b = ("app:a", "import \"app:b\";\nstruct A { x: i32 }");
    let program = [a_imports_b, b, main];
    let (second, _) = recompile(&program, first);
    assert_eq!(reused_files(&second).len(), 0);
    let (fresh, _) = recompile(&program, Results::reusable());
    assert_eq!(
        messages(&load(&program), &second),
        messages(&load(&program), &fresh)
    );
}

/// A module the load no longer reaches keeps its id but is not checked, so
/// nothing reports from it; imported again, it has that id.
#[test]
fn a_module_no_longer_imported_keeps_its_id() {
    let side = ("app:side", "fn Side() { let wrong: bool = 1; }");
    let with_side = ("app:main", "import \"app:side\";\nfn main() {}");
    let first = load(&[side, with_side]);
    let (results, _) = checked_modules(&first, Results::reusable());
    assert_eq!(
        messages(&first, &results),
        ["mismatched types: expected `bool`, found `i32`"]
    );
    let alone = ("app:main", "fn main() {}");
    let second = load_after(&[alone], project::Load::Reuse(&first));
    assert_eq!((second.modules.len(), second.order.len()), (2, 1));
    let (results, _) = checked_modules(&second, results);
    assert!(
        messages(&second, &results).is_empty(),
        "{:?}",
        messages(&second, &results)
    );
    let third = load_after(&[side, with_side], project::Load::Reuse(&second));
    let id_of = |program: &model::program::Program| {
        let found = program
            .order
            .iter()
            .find(|id| program.modules[id.index()].path == "app:side");
        found.copied()
    };
    assert_eq!(id_of(&third), id_of(&first));
    let (results, _) = checked_modules(&third, results);
    assert_eq!(
        messages(&third, &results),
        ["mismatched types: expected `bool`, found `i32`"]
    );
}

/// A reused module keeps its checks when a module is added before it, and
/// what it reported is not reported a second time.
#[test]
fn a_module_added_before_a_reused_one_reports_nothing_again() {
    let point = ("app:point", "struct Point { x: Missing }");
    let main = (
        "app:main",
        "import \"app:point\";\nfn main(point: point::Point) {}",
    );
    let before = load(&[point, main]);
    let (first, _) = checked_modules(&before, Results::reusable());
    let added = ("app:added", "struct Other { y: bool }");
    let importing = (
        "app:main",
        "import \"app:added\";\nimport \"app:point\";\nfn main(point: point::Point) {}",
    );
    let program = [added, point, importing];
    let after = load_after(&program, project::Load::Reuse(&before));
    let (second, _) = checked_modules(&after, first);
    let reused: Vec<String> = reused_files(&second);
    assert_eq!(
        reused,
        [
            "/peeper-build-test/src/point.peep",
            "/peeper-build-test/src/main.peep"
        ]
    );
    let (fresh, _) = recompile(&program, Results::reusable());
    assert_eq!(messages(&after, &second), messages(&load(&program), &fresh));
}

/// Whether every module sees a lowercase prelude function reads its
/// `#[builtin]`, so marking it checks again a module that missed it.
#[test]
fn a_prelude_function_made_builtin_checks_its_callers() {
    let plain = ("core:global", "fn size_of(const T: type) -> usize;");
    let main = ("app:main", "fn main() { let size = size_of(i32); }");
    let (first, _) = recompile(&[plain, main], Results::reusable());
    let builtin = (
        "core:global",
        "#[builtin]\nfn size_of(const T: type) -> usize;",
    );
    let (second, checked) = recompile(&[builtin, main], first);
    // A prelude without bodies puts out no function of its own.
    assert_eq!(checked, ["app:main"]);
    let (fresh, _) = recompile(&[builtin, main], Results::reusable());
    assert_eq!(
        messages(&load(&[builtin, main]), &second),
        messages(&load(&[builtin, main]), &fresh)
    );
}

/// What a copy's check finds goes to the module that called for it, with
/// that call marked, also from a copy made inside another copy; an error
/// every copy finds in the function's text is shown once, as the
/// function's own body reports it in its module, also after an error of
/// the calling module's own.
#[test]
fn copies_report_once_to_the_calling_module() {
    let program = load(&[
        (
            "app:list",
            "fn Twice(const T: type, x: T) -> T { let wrong: i32 = true; return add(T, x); }
            fn add(const T: type, x: T) -> T { return x + x; }",
        ),
        (
            "app:main",
            "import \"app:list\";
            fn main() { let own: bool = 1; list::Twice(i32, 1); list::Twice(bool, true); list::Twice(i64, 2); }",
        ),
    ]);
    let results = run(&program, x86_64(), Results::reusable(), false, &mut |_| {});
    let map = program.source_map();
    let found = |diagnostics: &mut dyn Iterator<Item = &Diagnostic>| {
        let labels = |diagnostic: &Diagnostic| {
            let label = |label: &diagnostics::Label| {
                format!(
                    "{} {}",
                    map.locate(&label.at).0.slice(label.at.span),
                    label.message
                )
            };
            diagnostic.labels.iter().map(label).collect()
        };
        diagnostics
            .map(|diagnostic| (diagnostic.message.clone(), labels(diagnostic)))
            .collect::<Vec<(String, Vec<String>)>>()
    };
    let wrong_whatever_its_types = (
        "mismatched types: expected `i32`, found `bool`".to_string(),
        vec!["true ".to_string()],
    );
    let own = found(
        &mut results
            .checks(ModuleId::from_index(0))
            .findings
            .iter()
            .map(|finding| &finding.diagnostic),
    );
    assert_eq!(own, std::slice::from_ref(&wrong_whatever_its_types));
    assert_eq!(
        found(&mut reported(&program, &results).iter()),
        [
            wrong_whatever_its_types,
            (
                "operator `+` cannot be applied to `bool`".to_string(),
                vec![
                    "x + x ".to_string(),
                    "add(T, x) in `add<bool>`, the copy made here".to_string(),
                ]
            ),
            (
                "mismatched types: expected `bool`, found `i32`".to_string(),
                vec!["1 ".to_string()],
            ),
        ]
    );
}

/// Two modules make one copy whose body has an error, which the first
/// reports. An edit that takes the first one's call away leaves the
/// error to the second, reused, as a fresh compile reports it.
#[test]
fn a_copy_error_stays_when_its_first_caller_stops_calling() {
    let list = (
        "app:list",
        "fn Add(const T: type, x: T) -> T { return x + x; }",
    );
    let first_caller = (
        "app:a",
        "import \"app:list\";\nfn A() { list::Add(bool, true); }",
    );
    let second_caller = (
        "app:b",
        "import \"app:list\";\nfn B() { list::Add(bool, false); }",
    );
    let main = (
        "app:main",
        "import \"app:a\";\nimport \"app:b\";\nfn main() { a::A(); b::B(); }",
    );
    let (first, _) = recompile(
        &[list, first_caller, second_caller, main],
        Results::reusable(),
    );
    let found = messages(&load(&[list, first_caller, second_caller, main]), &first);
    assert_eq!(found, ["operator `+` cannot be applied to `bool`"]);
    let edited = ("app:a", "import \"app:list\";\nfn A() {}");
    let (second, checked) = recompile(&[list, edited, second_caller, main], first);
    assert_eq!(checked, ["app:a"]);
    assert_eq!(
        messages(&load(&[list, edited, second_caller, main]), &second),
        found
    );
}

/// A copy finds again what its function's own body reports, and leaves it
/// out, though that function's module is reused and its file loaded again.
#[test]
fn a_copy_repeats_no_error_of_a_reused_function() {
    let list = (
        "app:list",
        "fn Add(const T: type, x: T) -> T { let wrong: i32 = true; return x; }",
    );
    let main = (
        "app:main",
        "import \"app:list\";\nfn main() { list::Add(i32, 1); }",
    );
    let (first, _) = recompile(&[list, main], Results::reusable());
    let found = messages(&load(&[list, main]), &first);
    assert_eq!(found, ["mismatched types: expected `i32`, found `bool`"]);
    let edited = (
        "app:main",
        "import \"app:list\";\nfn main() { list::Add(i32, 2); }",
    );
    let (second, _) = recompile(&[list, edited], first);
    let reused: Vec<String> = reused_files(&second);
    assert_eq!(reused, ["/peeper-build-test/src/list.peep"]);
    assert_eq!(messages(&load(&[list, edited]), &second), found);
}

/// A constraint false for what a call gives is the error of each such call,
/// marked at the call, with the constraint marked in its function's module;
/// the function's own module reports nothing.
#[test]
fn a_false_constraint_is_reported_at_each_call() {
    let program = load(&[
        (
            "app:list",
            "#[builtin]
            fn is_int(const T: type) -> bool;
            fn Number(const T: type) -> bool { return is_int(T); }
            fn Largest<T>(a: T, b: T) -> T where T: Number { return a; }",
        ),
        (
            "app:main",
            "import \"app:list\";
            fn main() { list::Largest(true, false); list::Largest(1, 2); list::Largest(false, true); }",
        ),
    ]);
    let results = run(&program, x86_64(), Results::reusable(), false, &mut |_| {});
    let map = program.source_map();
    let found = |module: &ModuleChecks| -> Vec<(String, Vec<String>)> {
        let label = |label: &diagnostics::Label| {
            let module = map
                .locate(&label.at)
                .0
                .path
                .rsplit('/')
                .next()
                .unwrap_or_default();
            format!(
                "{module}: {} {}",
                map.locate(&label.at).0.slice(label.at.span),
                label.message
            )
        };
        let diagnostics = module.findings.iter().map(|finding| &finding.diagnostic);
        diagnostics
            .map(|diagnostic| {
                (
                    diagnostic.message.clone(),
                    diagnostic.labels.iter().map(label).collect(),
                )
            })
            .collect()
    };
    assert_eq!(found(results.checks(ModuleId::from_index(0))), []);
    let shown: Vec<(String, Vec<String>)> = (reported(&program, &results).iter())
        .map(|diagnostic| {
            let labels = diagnostic.labels.iter().map(|label| {
                let (file, span) = map.locate(&label.at);
                let module = file.path.rsplit('/').next().unwrap_or_default();
                format!("{module}: {} {}", file.slice(span), label.message)
            });
            (diagnostic.message.clone(), labels.collect())
        })
        .collect();
    let at = |call: &str| {
        (
            "`T: Number` is false for `Largest<bool>`".to_string(),
            vec![
                format!("main.peep: list::Largest({call}) "),
                "list.peep: T: Number ".to_string(),
            ],
        )
    };
    assert_eq!(shown, [at("true, false"), at("false, true")]);
}

/// An importer's call builds a copy of a function with `const T: type`
/// parameters, so an edit of its body checks the importer again.
#[test]
fn a_type_parameter_body_edit_checks_its_importers() {
    let utils = |body: &str| format!("fn Size(const T: type) -> usize {{ return {body}; }}");
    let main = (
        "app:main",
        "import \"app:utils\";\nfn main() { utils::Size(i32); }",
    );
    let before = utils("size_of(T)");
    let (first, _) = recompile(&[("app:utils", &before), main], Results::reusable());
    let after = utils("align_of(T)");
    let (_, checked) = recompile(&[("app:utils", &after), main], first);
    assert_eq!(checked, ["app:main"]);
}

/// The own body of a function with `const` parameters, which no call
/// copies, is checked with no type for its `T`: it reports what is wrong
/// whatever `T` is, here an unknown name, nothing of what has `T`'s type,
/// and nothing of a copy only that body would make, here one whose error
/// is in the copy alone. It is not built: only `main` is.
#[test]
fn an_own_body_reports_what_no_type_changes_and_makes_no_copy() {
    let utils = "fn Half(const T: type) -> T { return 1.5; }
fn Unused(const T: type, given: T) -> i32 { return Half(i32) + missing + given; }";
    let main = "import \"app:utils\";\nfn main() {}";
    let program = load(&[("app:utils", utils), ("app:main", main)]);
    let mut built = Vec::new();
    let found = run(
        &program,
        x86_64(),
        Results::reusable(),
        false,
        &mut |CheckedFunction { function, .. }| {
            built.push(model::program::declared_path(
                &program.modules,
                function.definition,
            ));
        },
    );
    assert_eq!(messages(&program, &found), ["unknown name `missing`"]);
    assert_eq!(built, ["main"]);
}

#[test]
fn distinct_generic_copies_have_a_separate_nesting_limit() {
    use std::fmt::Write;

    let check = |count| {
        let mut text = "fn main() { step_0(0); }\n".to_string();
        for step in 0..count - 1 {
            writeln!(
                text,
                "fn step_{step}<T>(value: T) {{ step_{}(value); }}",
                step + 1
            )
            .unwrap();
        }
        writeln!(text, "fn step_{}<T>(value: T) {{}}", count - 1).unwrap();
        diagnostics(&[("app:main", &text)])
    };
    let accepted = check(256);
    assert!(accepted.is_empty(), "{accepted:?}");
    assert_eq!(check(257), [(
        "T0043",
        "generic copy nesting exceeds the compiler limit of 256 while making a copy of `step_256`".into(),
        "step_256(value)".into(),
    )]);
}

/// Each element of an array keeps its own loans: a constant index reads,
/// replaces and borrows only its element, nested and inside structs, and ends
/// what was borrowed through it; an index known only when the program runs
/// may be any element.
#[test]
fn array_elements_keep_their_own_loans() {
    let check = |function: &str| -> Vec<(&'static str, String)> {
        let text =
            format!("struct Pair {{ first: &i32, second: &i32 }}\n{function}\nfn main() {{}}");
        let found = diagnostics(&[PRINTING, ("app:main", &text)]);
        found
            .into_iter()
            .map(|(code, message, _)| (code, message))
            .collect()
    };
    let accepted = [
        // `pairs[1].second` is the fourth holder, not the second.
        "fn f() {
            let mut a = 1; let b = 2; let c = 3;
            let mut pairs = [2]Pair{ Pair::{ first = &c, second = &b }, Pair::{ first = &b, second = &a } };
            pairs[1].second = &c;
            a = 4;
            let all = &pairs;
            println(all.*[0].first.*);
        }",
        "fn f() {
            let mut a = 1; let b = 2;
            let mut grid = [2][2]&i32{ [2]&i32{ &b, &b }, [2]&i32{ &a, &b } };
            grid[1][0] = &b;
            a = 7;
            let rows = &grid;
            println(rows.*[0][0].*);
        }",
        // Repointing `muts[1]` ends the loan of what it pointed to.
        "fn f() {
            let mut a = 1; let mut b = 2; let mut c = 3;
            let mut muts = [2]&mut i32{ &mut a, &mut b };
            let r = &muts[1].*;
            muts[1] = &mut c;
            muts[1].* = 5;
            println(r.*);
        }",
        "fn f() {
            let mut numbers = [2]i32{ 1, 2 };
            let first = &mut numbers[0];
            let second = &mut numbers[1];
            first.* = 3;
            second.* = 4;
        }",
    ];
    for function in accepted {
        assert_eq!(check(function), [], "{function}");
    }
    let changed =
        |name: &str| format!("`{name}` is changed while a reference to it is still in use");
    let lent_twice =
        "`numbers` is borrowed as `&mut` while a `&mut` reference to it is still in use".to_owned();
    let refused = [
        (
            "fn f() {
                let mut a = 1; let mut b = 2; let mut c = 3;
                let mut muts = [2]&mut i32{ &mut a, &mut b };
                let r = &muts[1].*;
                muts[0] = &mut c;
                muts[1].* = 5;
                println(r.*);
            }",
            changed("muts"),
        ),
        (
            "fn f(i: usize) {
                let mut a = 1; let b = 2; let c = 3;
                let mut refs = [2]&i32{ &b, &c };
                refs[i] = &a;
                a = 5;
                println(refs[1].*);
            }",
            changed("a"),
        ),
        (
            "fn f(i: usize) {
                let mut a = 1; let b = 2;
                let refs = [2]&i32{ &a, &b };
                a = 5;
                println(refs[i].*);
            }",
            changed("a"),
        ),
        (
            "fn f() {
                let mut numbers = [2]i32{ 1, 2 };
                let first = &mut numbers[1];
                let again = &mut numbers[1];
                first.* = 3;
            }",
            lent_twice.clone(),
        ),
        (
            "fn f(i: usize) {
                let mut numbers = [2]i32{ 1, 2 };
                let first = &mut numbers[i];
                let again = &mut numbers[0];
                first.* = 3;
            }",
            lent_twice,
        ),
    ];
    for (function, message) in refused {
        assert_eq!(check(function), [("T0037", message)], "{function}");
    }
}

/// A move in code that never runs moves nothing: it is not named, and the
/// use before it in the loop was not moved by an earlier pass.
#[test]
fn a_move_that_never_runs_is_not_named() {
    let program = load(&[(
        "app:main",
        "struct Pair { left: i32, right: &i32 }
        fn consume(p: Pair) {}
        fn f(flag: bool, n: &i32) {
            let p = Pair::{ left = 1, right = n };
            if flag { consume(p); }
            for {
                consume(p);
                return;
                consume(p);
            }
        }
        fn main() {}",
    )]);
    let found = run(&program, x86_64(), Results::reusable(), false, &mut |_| {});
    let reported = reported(&program, &found);
    let moved: Vec<&Diagnostic> = (reported.iter())
        .filter(|diagnostic| diagnostic.message == "`p` is used after it was moved")
        .collect();
    let [moved] = moved[..] else {
        panic!("one use after a move: {moved:?}")
    };
    let labels: Vec<&str> = moved
        .labels
        .iter()
        .map(|label| label.message.as_str())
        .collect();
    assert_eq!(labels, ["`p` is used here", "`p` is moved here"]);
    let notes: Vec<&str> = moved.notes.iter().map(|note| note.text.as_str()).collect();
    assert!(
        !notes.contains(&"it was moved in an earlier pass of the loop"),
        "{notes:?}"
    );
}

/// A move inside the use, such as in the value an assignment sets, ran just
/// before it, not in an earlier pass; the same move seen again does come
/// from one.
#[test]
fn only_a_move_from_a_loop_pass_says_so() {
    let program = load(&[(
        "app:main",
        "struct Pair { left: i32, right: &i32 }
        fn consume(p: Pair) -> i32 { return 1; }
        fn set_from_move(n: &i32) {
            let mut p = Pair::{ left = 1, right = n };
            p.left = consume(p);
        }
        fn move_each_pass(n: &i32) {
            let q = Pair::{ left = 1, right = n };
            for { consume(q); }
        }
        fn main() {}",
    )]);
    let found = run(&program, x86_64(), Results::reusable(), false, &mut |_| {});
    let reported = reported(&program, &found);
    let loop_notes: Vec<(&str, bool)> = (reported.iter())
        .map(|diagnostic| {
            let from_a_pass = diagnostic
                .notes
                .iter()
                .any(|note| note.text == "it was moved in an earlier pass of the loop");
            (diagnostic.message.as_str(), from_a_pass)
        })
        .collect();
    assert_eq!(
        loop_notes,
        [
            ("cannot set a field of `p` after `p` was moved", false),
            ("`q` is used after it was moved", true),
        ]
    );
}

/// A body with an error has no loan summary, so its callers lend what its
/// signature names; once fixed, its summary may lend less, and the callers
/// are checked again.
#[test]
fn a_fixed_body_checks_its_callers_again() {
    let broken = (
        "app:utils",
        "fn Stub(a: &i32) -> &i32 in a { let c: bool = 1; panic \"todo\"; }",
    );
    let main = (
        "app:main",
        "import \"app:utils\";
        fn main() { let mut x = 1; let r = utils::Stub(&x); x = 2; let read = r.*; }",
    );
    let (first, _) = recompile(&[broken, main], Results::reusable());
    let changed = "`x` is changed while a reference to it is still in use";
    let mismatch = "mismatched types: expected `bool`, found `i32`";
    assert_eq!(
        messages(&load(&[broken, main]), &first),
        [changed, mismatch]
    );
    let fixed = (
        "app:utils",
        "fn Stub(a: &i32) -> &i32 in a { panic \"todo\"; }",
    );
    let (second, checked) = recompile(&[fixed, main], first);
    assert_eq!(checked, ["app:utils", "app:main"]);
    assert!(
        messages(&load(&[fixed, main]), &second).is_empty(),
        "{:?}",
        messages(&load(&[fixed, main]), &second)
    );
}

/// Each edit of a module another module of a test program may import,
/// compiled after the compile before it, reports what a fresh compile of
/// the edited program does: deleting a declaration, a struct field or an
/// interface method brings its error into each importer that used it, and
/// adding an unused function changes nothing else. The edits come from the
/// tree, so they name no feature.
#[test]
fn an_edit_reuses_only_what_a_fresh_compile_agrees_with() {
    let projects =
        std::env::temp_dir().join(format!("peeper-compile-edits-{}", std::process::id()));
    let libraries = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../_builtin_library");
    let none = HashMap::<PathBuf, String>::new();
    let compile = |program: &model::program::Program, previous: Results| {
        run(program, x86_64(), previous, false, &mut |_| {})
    };
    // Each diagnostic with every place it points at.
    let shown = |program: &model::program::Program, results: &Results| {
        let map = program.source_map();
        let shown = reported(program, results).into_iter().map(|diagnostic| {
            let labels = diagnostic.labels.iter();
            let places: Vec<String> = labels
                .map(|label| format!("{}:{:?}", map.locate(&label.at).0.path, label.at.span))
                .collect();
            let message = diagnostic.full_message();
            format!("{} {message} at {places:?}", diagnostic.code.id)
        });
        shown.collect::<Vec<String>>()
    };
    let mut edits = 0;
    for program in test_programs::all() {
        if program.sources.len() < 2 {
            continue;
        }
        let folder = projects.join(&program.name);
        program.write_project(&folder);
        let project = project::find(&folder, &libraries).unwrap().unwrap();
        let first = project::load(&project, &none, project::Load::Fresh);
        for (file, _) in &program.sources {
            let path = project::canonical_path(&folder.join("src").join(file)).unwrap();
            let Some(module) =
                (first.modules.iter()).find(|module| Path::new(&module.ast.file.path) == path)
            else {
                continue; // a file no module loads
            };
            let tree = &module.ast;
            let text = &tree.file.text;
            let mut deleted: Vec<Span> = Vec::new();
            for declaration in tree.declarations() {
                deleted.push(tree.decls.span(declaration));
                let ast::Decl::Type(written) = tree.decls[declaration] else {
                    continue;
                };
                let lists = &tree.children.lists;
                if let ast::Type::Struct { fields } = tree.types[written.ty] {
                    let fields = lists.items(fields);
                    deleted.extend(fields.map(|field| tree.children.fields.span(field)));
                }
                if let ast::Type::Interface { methods } = tree.types[written.ty] {
                    let methods = lists.items(methods);
                    deleted.extend(methods.map(|method| tree.decls.span(method)));
                }
            }
            // A deleted field or method takes the `,` or `;` after it.
            let without = |span: Span| {
                let after = text[span.end as usize..].trim_start();
                let end = text.len() - after.len() + usize::from(after.starts_with([',', ';']));
                format!("{}{}", &text[..span.start as usize], &text[end..])
            };
            let mut texts: Vec<String> = deleted.into_iter().map(without).collect();
            texts.push(format!(
                "{text}\nfn AddedByTheTest() -> i32 {{\n    return 1;\n}}\n"
            ));
            for edited_text in texts {
                let open = HashMap::from([(path.clone(), edited_text)]);
                let edited = project::load(&project, &open, project::Load::Reuse(&first));
                let reused = compile(&edited, compile(&first, Results::reusable()));
                let fresh = compile(&edited, Results::reusable());
                let name = &program.name;
                assert_eq!(
                    shown(&edited, &reused),
                    shown(&edited, &fresh),
                    "{name}, an edit of {file}"
                );
                edits += 1;
            }
        }
    }
    _ = std::fs::remove_dir_all(&projects);
    assert!(edits > 100, "only {edits} edits");
    println!("{edits} edits");
}

/// An import hides a declaration of its name, so `lib::Thing` is the
/// import: when it names another module and the declaration stays, `main`
/// is checked again.
#[test]
fn a_name_read_through_an_import_follows_the_import() {
    let one = ("app:one", "fn Run() {}");
    let two = ("app:two", "fn Walk() {}");
    let lib = |text: &'static str| ("app:lib", text);
    let main = (
        "app:main",
        "import \"app:lib\";\nfn main() { lib::Thing::Run(); }",
    );
    let before = "import \"app:one\" as Thing;\nimport \"app:two\" as Other;\nfn Thing() {}";
    let (first, _) = recompile(&[one, two, lib(before), main], Results::reusable());
    // Loading reports the name taken twice; the check finds nothing.
    let taken = "`Thing` is already declared in this module";
    assert_eq!(
        messages(&load(&[one, two, lib(before), main]), &first),
        [taken]
    );
    // The same modules in the same order, so only the names changed.
    let after = "import \"app:one\" as Other;\nimport \"app:two\" as Thing;\nfn Thing() {}";
    let (second, _) = recompile(&[one, two, lib(after), main], first);
    assert_eq!(
        messages(&load(&[one, two, lib(after), main]), &second),
        [taken, "unknown name `Run` in module `Thing`"]
    );
}

/// A module reused after an import adds a module before it reports its
/// type parameters' errors once, as a fresh compile reports them.
#[test]
fn a_reused_module_after_an_added_one_reports_its_type_parameters_once() {
    let lib = ("app:lib", "struct Pair<bool> { first: bool }");
    let extra = ("app:extra", "fn Extra() {}");
    let main = |text: &'static str| ("app:main", text);
    let before = "import \"app:lib\";\nfn main() {}";
    let loaded = load(&[lib, main(before)]);
    let (first, _) = checked_modules(&loaded, Results::reusable());
    let taken = "`bool` is a type; a type parameter can't take its name";
    assert_eq!(messages(&loaded, &first), [taken]);
    let after = "import \"app:extra\";\nimport \"app:lib\";\nfn main() {}";
    let program = [extra, lib, main(after)];
    let (second, _) = checked_modules(&load_after(&program, project::Load::Reuse(&loaded)), first);
    let reused: Vec<String> = reused_files(&second);
    assert!(
        reused.iter().any(|path| path.ends_with("lib.peep")),
        "{reused:?}"
    );
    let (fresh, _) = recompile(&program, Results::reusable());
    assert_eq!(
        messages(
            &load_after(&program, project::Load::Reuse(&loaded)),
            &second
        ),
        messages(&load(&program), &fresh)
    );
}

#[test]
fn incremental_check_follows_remapped_packages() {
    let root = PathBuf::from("/peeper-build-test/remapping");
    let app = root.join("app");
    let first_dep = root.join("first");
    let second_dep = root.join("second");
    let main = app.join("main.peep");
    let open = HashMap::from([
        (
            main.clone(),
            "import \"dep:api\"; fn main() { api::Stay(); api::Run(); }",
        ),
        (first_dep.join("api.peep"), "fn Stay() {} fn Run() {}"),
        (second_dep.join("api.peep"), "fn Stay() {}"),
    ]);
    let mut project = project::Project {
        packages: HashMap::from([
            ("workspace".to_string(), app),
            ("dep".to_string(), first_dep.clone()),
        ]),
        entry: Some(main),
        root,
        name: "workspace".to_string(),
    };
    let compile = |program, previous| run(program, x86_64(), previous, false, &mut |_| {});
    let before = project::load(&project, &open, project::Load::Fresh);
    assert!(before.checkable);
    let first = compile(&before, Results::reusable());
    let shown = messages(&before, &first);
    assert!(shown.is_empty(), "{shown:?}");

    // `old:api` sorts before `workspace:main`, so it can still satisfy old reads.
    project.packages.insert("old".to_string(), first_dep);
    project.packages.insert("dep".to_string(), second_dep);
    let after = project::load(&project, &open, project::Load::Reuse(&before));
    assert!(after.checkable);
    let place = |id: ModuleId| after.order.iter().position(|&placed| placed == id);
    let old = (after.order.iter()).find(|id| after.modules[id.index()].path == "old:api");
    assert!(place(*old.unwrap()) < place(after.entry.unwrap()));
    let incremental = compile(&after, first);
    let fresh = compile(&after, Results::reusable());
    let shown = messages(&after, &fresh);
    assert_eq!(shown, ["unknown name `Run` in module `api`"]);
    assert_eq!(messages(&after, &incremental), shown);
}

#[test]
fn incremental_check_uses_a_new_prelude() {
    let main = ("app:main", "fn main() { Run(); }");
    let (first, _) = recompile(&[main], Results::reusable());
    assert_eq!(messages(&load(&[main]), &first), ["unknown name `Run`"]);
    let (second, _) = recompile(&[main, ("core:global", "fn Run() {}")], first);
    assert!(
        messages(&load(&[main, ("core:global", "fn Run() {}")]), &second).is_empty(),
        "{:?}",
        messages(&load(&[main, ("core:global", "fn Run() {}")]), &second)
    );
    let (third, _) = recompile(&[main], second);
    assert_eq!(messages(&load(&[main]), &third), ["unknown name `Run`"]);
}

/// The THIR text of each function of the one module `text`, in order, and
/// what the compile reported. The bodies name no function.
fn checked_bodies(text: &str) -> (Vec<String>, Vec<String>) {
    let program = load(&[("app:main", text)]);
    let main = program.entry.expect("`app:main` is the entry module");
    let mut bodies = Vec::new();
    let results = run(
        &program,
        x86_64(),
        Results::reusable(),
        false,
        &mut |checked| {
            if checked.module == main
                && let Some(thir) = checked.thir
            {
                let unnamed = |_| -> &str { unreachable!("the bodies name no function") };
                bodies.push(thir.text(checked.types, unnamed));
            }
        },
    );
    (bodies, messages(&program, &results))
}

/// A constant indexed by a constant reads the value the run gives, with
/// no temporary.
#[test]
fn a_constant_index_reads_a_value_without_a_temporary() {
    let (bodies, reported) =
        checked_bodies("fn f() { const a = [2]i32{1, 2}; const last = a[1]; let kept = last; }");
    assert!(reported.is_empty(), "{reported:?}");
    assert_eq!(bodies, ["    let kept.0 = 2:i32\n"]);
}

/// A C string a compile-time run gives back is its text, read up to the
/// zero byte that ends it, as C reads it.
#[test]
fn a_run_gives_back_a_c_string_without_its_end() {
    let (bodies, reported) = checked_bodies(
        "fn hello() -> &cstr { return c\"hello\"; }
         fn g() {
             const Greeting = hello();
             let greeting = Greeting;
         }",
    );
    assert!(reported.is_empty(), "{reported:?}");
    assert_eq!(bodies[1], "    let greeting.0 = c\"hello\"\n");
}

/// A function that another module's constant runs is built once, by its
/// own module, so what its body has wrong is reported once.
#[test]
fn a_function_another_module_runs_reports_once() {
    let found = diagnostics(&[
        (
            "app:lib",
            "fn F() -> usize { return 1; let unreached = 2; }",
        ),
        (
            "app:main",
            "import \"app:lib\";
             const N: usize = lib::F();
             fn main() {}",
        ),
    ]);
    let unreachable = (found.iter()).filter(|(_, message, _)| message == "unreachable code");
    assert_eq!(unreachable.count(), 1, "{found:?}");
}

/// The MIR text and the MIR of `main` of the one module `text`, which must
/// compile without errors.
fn main_mir(text: &str) -> (String, std::sync::Arc<mir::Body>) {
    let program = load(&[("app:main", text)]);
    let mut main = None;
    let results = run(
        &program,
        x86_64(),
        Results::reusable(),
        false,
        &mut |checked| {
            let path = model::program::declared_path(&program.modules, checked.function.definition);
            if path == "main" {
                main = checked.mir;
            }
        },
    );
    assert!(
        messages(&program, &results).is_empty(),
        "{:?}",
        messages(&program, &results)
    );
    let mir = main.expect("`main` lowers");
    let name_of = |function: ids::DeclarationCopy| {
        model::program::declared_path(&program.modules, function.definition)
    };
    (mir.text(name_of), mir)
}

#[test]
fn a_const_call_result_field_does_not_move_from_an_enclosing_slot() {
    let (text, _) = main_mir(include_str!(
        "../../../../test_programs/constants/run_const_call_result_field.peep"
    ));
    assert!(text.contains("return 37"), "{text}");
}

#[test]
fn a_constant_projection_reads_only_the_selected_value() {
    let (text, mir) = main_mir(
        "struct Point { x: i32, y: i32 }
         const Points = [2]Point{.{ x = 1, y = 2 }, .{ x = 37, y = 4 }};
         fn main() -> i32 { return Points[1].x; }",
    );
    assert_eq!(mir.slots.len(), 1, "{text}");
    assert_eq!(mir.slots[mir.slots.ids().next().unwrap()].size, 4, "{text}");
    assert!(text.contains("store i32 .0, 37\n"), "{text}");
}

/// A function of a reused module that an edited module's constant runs is
/// checked again for the run, and finds what its module's kept results
/// already hold: each compile after an edit reports as a fresh one does.
#[test]
fn a_reused_function_run_by_an_edited_module_reports_once() {
    let lib = (
        "app:lib",
        "fn F() -> usize { return 1; let unreached = 2; }
         fn G() -> u8 { let x: u8 = 300; return 1; }
         fn Add<T>(value: T) -> T { return value + 1; }
         fn H() -> usize { let b = Add(true); return 2; }
         fn P() -> usize { const Q: usize = F(); return Q; }",
    );
    let runs = "import \"app:lib\";
        const N: usize = lib::F();
        const M: u8 = lib::G();
        const K: usize = lib::H();
        const R: usize = lib::P();";
    let edits = [
        format!("{runs}\nfn main() {{}}"),
        format!("{runs}\nfn main() {{ let a = 1; }}"),
        format!("{runs}\nfn main() {{ let b = 2; }}"),
    ];
    let mut previous = Results::reusable();
    for (index, main) in edits.into_iter().enumerate() {
        let main = ("app:main", main.as_str());
        let (results, checked) = recompile(&[lib, main], previous);
        let expected: &[&str] = if index == 0 {
            &["app:lib", "app:main"]
        } else {
            &["app:main"]
        };
        assert_eq!(checked, expected);
        let (fresh, _) = recompile(&[lib, main], Results::reusable());
        assert_eq!(
            messages(&load(&[lib, main]), &results),
            messages(&load(&[lib, main]), &fresh),
            "after edit {index}"
        );
        previous = results;
    }
}
