use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use ids::ModuleId;
use machine::Machine;

use super::Found;

/// The file of the module `app:main` in `load`'s program.
const MAIN: &str = "/peeper-editor-test/src/main.peep";

/// The program whose module `app:main` is written as `text`, loaded from
/// the editor's text alone, with any `imports` by file name; it can be
/// checked.
fn load(text: &str, imports: &[(&str, &str)]) -> model::program::Program {
    let program = load_any(text, imports);
    assert!(program.checkable);
    program
}

/// `load`'s program, whether it can be checked or not.
fn load_any(text: &str, imports: &[(&str, &str)]) -> model::program::Program {
    let folder = PathBuf::from("/peeper-editor-test/src");
    let project = project::Project {
        packages: HashMap::from([("app".to_string(), folder.clone())]),
        entry: Some(PathBuf::from(MAIN)),
        root: PathBuf::from("/peeper-editor-test"),
        name: "app".to_string(),
    };
    let mut open_files = HashMap::from([(PathBuf::from(MAIN), text)]);
    open_files.extend(
        imports
            .iter()
            .map(|&(path, text)| (folder.join(path), text)),
    );
    project::load(&project, &open_files, project::Load::Fresh)
}

/// Each declaration of the module `app:main`, written as `text`, by name,
/// with the text of each fact its check for hover records, in order.
fn facts_by_declaration(text: &str) -> Vec<(String, Vec<String>)> {
    let program = load(text, &[]);
    let index = (program.modules.iter()).position(|module| module.path == "app:main");
    let module = ModuleId::from_index(index.unwrap());
    let tree = &program.modules[module.index()].ast;
    let target = Machine::named("x86_64-linux").unwrap();
    let checks = tree.declarations().map(|declaration| {
        let offset = tree.decls.span(declaration).start;
        let found = Found::check(&program, module, offset, target);
        let facts = found.facts.iter();
        let facts = facts.map(|fact| tree.file.slice(fact.span).to_string());
        let name = tree.decls[declaration].name().text(&tree.file);
        (name.to_string(), facts.collect())
    });
    checks.collect()
}

/// A function's check gives the facts of its signature and body, though
/// it calls another, whose signature keeps its own; a constant's starts
/// with its own, though its value runs a function.
#[test]
fn a_declaration_gives_its_own_facts() {
    let checks = facts_by_declaration(
        "const BIG = twice(2);
            fn twice(n: i32) -> i32 { let doubled = inner(n) * 2; return doubled; }
            fn inner(n: i32) -> i32 { return n; }",
    );
    let [(_, big), (_, twice), (_, inner)] = checks.as_slice() else {
        panic!("three declarations: {checks:?}")
    };
    assert_eq!(big[..2], ["twice", "2"]);
    let twice_facts = ["i32", "n", "i32", "inner", "n", "2", "doubled", "doubled"];
    assert_eq!(twice, &twice_facts);
    assert_eq!(inner, &["i32", "n", "i32", "n"]);
}

/// A function with `const` parameters gives the facts of its own signature
/// once, though each call reads a value parameter's type again; a call
/// gives none of the copy it makes.
#[test]
fn a_function_with_const_parameters_gives_its_signature_once() {
    let checks = facts_by_declaration(
        "fn main() { let x = Pick(i32, 2, 3); let y = Pick(i32, 4, 5); }
            fn Pick(const T: type, const n: i64, x: T) -> T { return x; }",
    );
    let main = ["Pick", "i32", "2", "3", "x", "Pick", "i32", "4", "5", "y"];
    // `T` where it is declared, then each parameter's type before its name,
    // and the result's; then the body.
    let pick = ["T", "i64", "T", "x", "T", "n", "x"];
    let expected = [("main", &main[..]), ("Pick", &pick[..])];
    let expected = expected.map(|(name, facts)| {
        let facts = facts.iter().map(|fact| fact.to_string());
        (name.to_string(), facts.collect::<Vec<_>>())
    });
    assert_eq!(checks, expected);
}

/// A function's `where` check declares its parameters again, in a body of
/// its own, and records only the names after `where`: each place of the
/// text has one fact.
#[test]
fn a_where_check_records_no_parameter_again() {
    let text = "fn main() { let a = 1; let r = Keep(2, &a); }
            fn Positive(const N: usize) -> bool { return N > 0; }
            fn Keep(const N: usize, kept: &i32) -> &i32 in kept
            where
                N: Positive
            { return kept; }";
    let checks = facts_by_declaration(text);
    // `N` at `const N` and after `where`, `kept` as a parameter, after `in`
    // and returned.
    let keep = [
        "usize", "i32", "kept", "i32", "Positive", "N", "N", "kept", "kept",
    ];
    assert_eq!(
        checks[2],
        ("Keep".to_string(), keep.map(str::to_string).to_vec())
    );
}

/// Going to a constant named in a bad bound finds it without evaluating
/// it: the check `definition` reads evaluates nothing, so a constant whose
/// evaluation fails reports nothing there.
#[test]
fn definition_does_not_evaluate_a_constant_for_hover() {
    let text = "const Answer = Twice(21);
fn Twice(n: i32) -> i32 {
    if n > 20 {
        panic \"too big\";
    }
    return n * 2;
}
fn Keep(n: i32)
where
    n: Answer
{}";
    let program = load(text, &[]);
    let target = Machine::named("x86_64-linux").unwrap();
    let file = Path::new(MAIN);
    let checks: Vec<_> = super::checks_at(&[&program], file, 10, 8, target).collect();
    let (index, fact) = super::name_at(&checks).expect("the invalid bound still names Answer");
    let found = &checks[index];
    let model::editor_facts::FactKind::Name(super::thir::Symbol::Constant(_)) = fact.kind else {
        panic!("expected a constant, got {fact:?}");
    };
    let module_checks = found.tables.module_checks.iter();
    let mut reported = module_checks.flat_map(|checks| &checks.findings);
    assert!(!reported.any(|finding| finding.diagnostic.code == diagnostics::EVALUATION_FAILED));
    let (source, span) = found.definition_of(fact).expect("Answer has a definition");
    assert_eq!(
        super::definition(&[&program], file, 10, 8, target).map(|(file, span)| (&file.path, span)),
        Some((&source.path, span))
    );
    assert_eq!(Path::new(&source.path), file);
    assert_eq!(source.utf16_position(span.start as usize), (1, 7));
    assert_eq!(source.slice(span), "Answer");
}

/// A local is offered once its statement ends: not in its own value, and
/// not after a statement cut short, whose value ends where one is missing.
#[test]
fn completion_offers_a_local_once_its_statement_ends() {
    let target = Machine::named("x86_64-linux").unwrap();
    let file = Path::new(MAIN);
    // Each place is after `place`, the first of its text in the body.
    for (body, place, name, offered) in [
        ("const Size = 1 + Si;", "+ Si", "Size", false),
        ("let total = 5 + to;", "+ to", "total", false),
        ("let total = ", "= ", "total", false),
        ("let total = 5 + ", "+ ", "total", false),
        ("const Size = 1 + ", "+ ", "Size", false),
        ("let a = 1;", ";", "a", true),
        ("let a = 1;\n    let b = ;", "b = ", "a", true),
        ("const A = 1;\n    let b = ;", "b = ", "A", true),
        // A hole that does not end the statement does not cut it short.
        ("let x = (1 + ) * 2;\n    let b = ;", "b = ", "x", true),
    ] {
        let text = format!("fn main() {{\n    {body}\n}}");
        let program = load(&text, &[]);
        let source = &program.module_of(file).unwrap().ast.file;
        let (line, column) = source.utf16_position(text.find(place).unwrap() + place.len());
        let names = super::completion(&[&program], file, line, column, target, false)
            .unwrap()
            .items;
        let found = names.iter().any(|item| item.name == name);
        assert_eq!(found, offered, "`{name}` in `{body}`");
    }
}

/// After `.`, a tuple offers its parts with their types: with nothing typed
/// yet, with a part's number typed, through a reference, and in a part.
#[test]
fn completion_offers_a_tuples_parts() {
    let target = Machine::named("x86_64-linux").unwrap();
    let file = Path::new(MAIN);
    let parts = ["0: i32", "1: bool"];
    for (body, place) in [
        ("let x = t.;", "t."),
        ("let x = t.1;", "t.1"),
        ("let r = &t;\n    let x = r.;", "r."),
        ("let n = (t, 2u8);\n    let x = n.0.;", "n.0."),
    ] {
        let text = format!("fn main() {{\n    let t = (1, true);\n    {body}\n}}");
        let program = load_any(&text, &[]);
        let source = &program.module_of(file).unwrap().ast.file;
        let (line, column) = source.utf16_position(text.find(place).unwrap() + place.len());
        let names = super::completion(&[&program], file, line, column, target, false)
            .unwrap()
            .items;
        let offered: Vec<_> = (names.iter())
            .filter_map(|item| item.declared.as_deref())
            .collect();
        assert_eq!(offered, parts, "after `{place}` in `{body}`");
    }
}

#[test]
fn completion_keeps_plain_call_snippets_with_a_missing_import() {
    let text = "import \"app:missing\";
fn Help(x: i32) -> i32 { return x; }
fn Pick<T>(x: i32) -> i32 { return x; }
fn main() { He; }";
    let program = load_any(text, &[]);
    assert!(!program.checkable);
    let target = Machine::named("x86_64-linux").unwrap();
    let file = Path::new(MAIN);
    let source = &program.module_of(file).unwrap().ast.file;
    let (line, column) = source.utf16_position(text.rfind("He;").unwrap() + 2);
    let result = super::completion(&[&program], file, line, column, target, true).unwrap();
    for (name, expected) in [("Pick", None), ("Help", Some("Help(${1:x})$0"))] {
        let item = result.items.iter().find(|item| item.name == name).unwrap();
        assert_eq!(
            item.snippet.as_ref().map(|snippet| snippet.text.as_str()),
            expected,
            "{name}"
        );
    }
}

#[test]
fn completion_finds_path_owners_across_spaces_and_comments() {
    let text = "struct Box<T> { value: T }
fn Box<T>::Tag() -> i32 { return 9; }
fn main() { Box ::Ta; Box::<u8> /* owner */ ::Ta; Missing /* owner */ ::Ta; }";
    let program = load(text, &[]);
    let target = Machine::named("x86_64-linux").unwrap();
    let file = Path::new(MAIN);
    let source = &program.module_of(file).unwrap().ast.file;
    for (typed, expected) in [
        ("Box ::Ta", Some(("::<${1:T}>::Tag()$0", Some(4)))),
        ("Box::<u8> /* owner */ ::Ta", Some(("Tag()$0", None))),
        ("Missing /* owner */ ::Ta", None),
    ] {
        let offset = text.find(typed).unwrap();
        let (line, column) = source.utf16_position(offset + typed.len());
        let result = super::completion(&[&program], file, line, column, target, true);
        let Some((expected, start)) = expected else {
            assert!(result.is_none(), "{typed}");
            continue;
        };
        let result = result.unwrap_or_else(|| panic!("no completion at `{typed}`"));
        let item = result.items.iter().find(|item| item.name == "Tag").unwrap();
        let snippet = item.snippet.as_ref().unwrap();
        assert_eq!(snippet.text, expected, "{typed}");
        assert_eq!(
            snippet.prefix,
            start.map(|start| ((offset + start) as u32, "::Tag".into())),
            "{typed}"
        );
    }
}

/// A reused result's facts move with its declaration: after lines are
/// added above it, references from a compile that reuses its results are
/// where a fresh compile finds them.
#[test]
fn references_follow_a_reused_declaration() {
    let target = Machine::named("x86_64-linux").unwrap();
    let text = "fn Twice(n: i32) -> i32 { return n * 2; }
fn main() { let a = Twice(1); let b = Twice(a); }";
    let first = load(text, &[]);
    let kept = compile::run(
        &first,
        target,
        compile::Results::reusable(),
        false,
        &mut |_| {},
    );
    let moved = format!("// a note\n// another\n{text}");
    let program = load(&moved, &[]);
    let reused = compile::run(&program, target, kept, false, &mut |_| {});
    let fresh = compile::run(
        &program,
        target,
        compile::Results::reusable(),
        false,
        &mut |_| {},
    );
    assert!(reused.reused().next().is_some(), "the edit reuses results");
    let places = |results: &compile::Results| {
        let found = super::references(&program, results, Path::new(MAIN), 3, 4);
        found.into_iter().map(|(_, span)| span).collect::<Vec<_>>()
    };
    assert_eq!(places(&reused).len(), 3, "the declaration and two calls");
    assert_eq!(places(&reused), places(&fresh));
}
