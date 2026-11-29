//! The checker's declaration, name-table and body checks over two modules,
//! one importing the other, written in Peeper and run through the checker's
//! public calls.

use std::sync::Arc;

use check::Checker;
use model::ConstArguments;
use model::DeclarationCopy;
use model::DefId;
use model::ModuleId;
use model::machine::Machine;
use model::program::Import;
use model::program::ImportKind;
use model::semantic_types::Type;
use model::semantic_types::TypeId;
use model::semantic_types::Types;
use model::thir::Body;
use source::SourceFile;
use tree::ast;

/// The module `path`, written as `text`, with `imports`; its text must parse
/// without errors.
fn module(path: &str, text: &str, imports: Vec<Import>) -> model::program::Module {
    let file = Arc::new(SourceFile::new("main.peep", text));
    let (ast, parse) = parser::parse(&file);
    assert!(parse.is_empty(), "{parse:?}");
    let entries = project::entries::module_entries(&ast);
    let (names, name_errors) = project::names::module_names(&ast, &entries);
    assert!(name_errors.is_empty(), "{name_errors:?}");
    model::program::Module {
        path: path.to_string(),
        names: Arc::new(names),
        stamp: None,
        entries: entries.into(),
        ast: Arc::new(ast),
        imports,
    }
}

/// A diagnostic as its code, message and the text of its first label.
type Reported = (&'static str, String, String);

/// Runs `work` on a checker of the module `app:main` written as `text`, given
/// its id, which imports `app:utils` as `utils` (an import added after
/// `text`, so the places in `text` stay as written), which declares `Shown`
/// and the private `hidden`. Gives what `work` gives, the types of `main`'s
/// table and the diagnostics.
fn with_checker<T>(
    text: &str,
    work: impl FnOnce(&mut Checker, ModuleId) -> T,
) -> (T, Types, Vec<Reported>) {
    let (utils_id, main_id) = (ModuleId::from_index(0), ModuleId::from_index(1));
    let imports = vec![Import {
        kind: ImportKind::Declared {
            index: 0,
            name: "utils".into(),
        },
        module: utils_id,
    }];
    let text = format!("{text}\nimport \"app:utils\";\n");
    let modules = [
        module("app:utils", "fn Shown() {}\nfn hidden() {}", Vec::new()),
        module("app:main", &text, imports),
    ];
    let file = modules[1].ast.file.clone();
    let mut checker = Checker::new(&modules, Machine::named("x86_64-linux").unwrap(), false);
    checker.use_table(main_id);
    let result = work(&mut checker, main_id);
    let reported = checker
        .module_checks
        .iter()
        .flat_map(|module| &module.diagnostics)
        .map(|diagnostic| {
            let text = file.slice(diagnostic.labels[0].span).to_string();
            (diagnostic.code.id, diagnostic.message.clone(), text)
        })
        .collect();
    (result, checker.types, reported)
}

/// `expected` as `Reported`s, to compare with what was reported.
fn reported(expected: &[(&'static str, &str, &str)]) -> Vec<Reported> {
    let owned = |&(code, message, text): &(&'static str, &str, &str)| {
        (code, message.to_string(), text.to_string())
    };
    expected.iter().map(owned).collect()
}

/// The type of every function and type declaration of `text`, as type
/// text, and the diagnostics.
fn declared_types(text: &str) -> (Vec<String>, Vec<Reported>) {
    let (found, types, reported) = with_checker(text, |checker, main| {
        let tree = &checker.modules[main.index()].ast;
        let found: Vec<TypeId> = tree
            .declarations()
            .enumerate()
            .map(|(index, declaration)| {
                let definition = DefId {
                    module: main,
                    index: index as u32,
                };
                // As a compile asks, so a use does not report it again.
                let written = tree.decls[declaration];
                let name_span = written.name().span;
                match written {
                    ast::Decl::Function(_) => checker.function_type(definition, name_span),
                    _ => checker.declared_type(definition, name_span),
                }
            })
            .collect();
        found
    });
    let text_of = |ty: TypeId| match &types[ty] {
        Type::Function {
            parameters, result, ..
        } => format!("fn{parameters:?} -> {result:?}"),
        other => format!("{other:?}"),
    };
    (found.into_iter().map(text_of).collect(), reported)
}

// Declarations.

#[test]
fn errors_are_located() {
    let (found, found_reported) = declared_types(
        "fn a(x: Missing) {}\nfn b(m: utils) {}\nfn c(r: &i32) -> &i32 in q {}\nfn e(x: i32 = 1) {}\nstruct P { x: i32 }\n#[extern(\"f\")]\nfn f(p: P);\nfn ok(p: P) -> P { return p; }\nfn g(x: a) {}\nfn h(s: string) {}\nfn i(&self) {}\nfn P::j(a: i32, mut self) {}\n",
    );
    let expected = reported(&[
        ("T0002", "unknown type `Missing`", "Missing"),
        ("T0021", "`utils` is a module, not a type", "utils"),
        ("T0002", "`q` is not a parameter", "q"),
        ("T0043", "default parameters are not supported", "1"),
        (
            "T0043",
            "struct, array, range, slice and `&str` parameters and results of `extern` functions are not supported",
            "P",
        ),
        ("T0021", "`a` is a value, not a type", "a"),
        ("T0002", "unknown type `string`", "string"),
        (
            "P0005",
            "only a type's function takes `self`: `fn Point::name(&self)`",
            "&self",
        ),
        ("P0005", "`self` must be the first parameter", "self"),
    ]);
    assert_eq!(found_reported, expected);
    let invalid = format!("{:?}", TypeId::INVALID);
    assert_eq!(
        found[0],
        format!("fn[{invalid}] -> {:?}", TypeId::VOID),
        "an error stays inside the signature"
    );
    assert_eq!(found[3], "Invalid");
}

/// `extern` on a function is the one attribute there is.
#[test]
fn other_attributes_are_reported() {
    let (_, found_reported) = declared_types("#[inline]\nfn f();\n#[extern(\"s\")]\nstruct S {}\n");
    assert_eq!(
        found_reported,
        reported(&[
            ("P0005", "unknown attribute `inline`", "#[inline]"),
            (
                "P0005",
                "a function needs a body, or `#[extern(\"name\")]` when C defines it",
                "f"
            ),
            (
                "P0005",
                "`extern` names a C function, so only a function has it",
                "#[extern(\"s\")]"
            ),
        ])
    );
}

/// An `extern` of another shape is reported, and its function still gets
/// the C rules.
#[test]
fn a_malformed_extern_is_reported() {
    let (_, found_reported) = declared_types(
        "struct P { x: i32 }\n#[extern(1)]\nfn a();\n#[extern(\"b\", 2)]\nfn b();\n#[extern(\"c\")]\n#[extern(\"d\")]\nfn c(p: P);\n",
    );
    let shape = "write `#[extern(\"name\")]` once, with the C function's name";
    let expected = reported(&[
        ("P0005", shape, "#[extern(1)]"),
        ("P0005", shape, "#[extern(\"b\", 2)]"),
        ("P0005", shape, "#[extern(\"d\")]"),
        (
            "T0043",
            "struct, array, range, slice and `&str` parameters and results of `extern` functions are not supported",
            "P",
        ),
    ]);
    assert_eq!(found_reported, expected);
}

// Function bodies.

/// The diagnostics of checking every function body of `text`.
fn body_reports(text: &str) -> Vec<Reported> {
    let ((), _, reported) = with_checker(text, |checker, main| {
        let tree = &checker.modules[main.index()].ast;
        for (index, declaration) in tree.declarations().enumerate() {
            let ast::Decl::Function(function) = tree.decls[declaration] else {
                continue;
            };
            let definition = DefId {
                module: main,
                index: index as u32,
            };
            checker.check_body(
                DeclarationCopy {
                    definition,
                    arguments: ConstArguments::NONE,
                },
                function.name.span,
                &mut Body::default(),
                true,
            );
        }
    });
    reported
}

#[test]
fn temporaries_cannot_be_written_or_addressed() {
    let found = body_reports(
        "fn make() -> [2]i32 { return [2]i32{1, 2}; }
            fn f() {
                make()[0] = 5;
                let p = @make()[0];
                let q = @5;
            }",
    );
    let expected = reported(&[
        ("T0007", "cannot assign to a temporary value", "make()[0]"),
        (
            "T0004",
            "cannot take address of a temporary value",
            "@make()[0]",
        ),
        ("T0004", "cannot take address of a temporary value", "@5"),
    ]);
    assert_eq!(found, expected);
}

/// A type another module's signature names before the type is checked is
/// brought in as a name only, and in whole once checked: `main`'s body,
/// checked first, passes a struct to `utils::Show`, whose `&Shape` is not
/// checked until the conversion asks for its methods.
#[test]
fn a_type_named_before_its_check_is_brought_in_whole() {
    let utils = "fn Show(shape: &Shape) {}\niface Shape { fn Area(&self) -> i32 }";
    let main = "struct Square { side: i32 }
fn Square::Area(&self) -> i32 { return self.side; }
fn main() { let square = Square::{ side = 2 }; utils::Show(&square); }
import \"app:utils\";";
    let imports = vec![Import {
        kind: ImportKind::Declared {
            index: 0,
            name: "utils".into(),
        },
        module: ModuleId::from_index(0),
    }];
    let modules = [
        module("app:utils", utils, Vec::new()),
        module("app:main", main, imports),
    ];
    let mut checker = Checker::new(&modules, Machine::named("x86_64-linux").unwrap(), false);
    let main = ModuleId::from_index(1);
    checker.use_table(main);
    let function = DeclarationCopy {
        definition: DefId {
            module: main,
            index: 2,
        },
        arguments: ConstArguments::NONE,
    };
    let tree = &modules[1].ast;
    let name = tree.decls[tree.declaration(2)].name().span;
    assert!(checker.check_body(function, name, &mut Body::default(), false));
    let reported: Vec<&str> = (checker.module_checks.iter())
        .flat_map(|module| &module.diagnostics)
        .map(|diagnostic| diagnostic.message.as_str())
        .collect();
    assert!(reported.is_empty(), "{reported:?}");
}
