//! A module's names: its declarations by name, made when it is loaded and
//! kept with its tree. A name declared twice keeps its first meaning and is
//! reported. A type's functions come after the top-level names, since a type
//! may be declared below its functions; the type must be one this module
//! declares, so it has the same functions everywhere.

use diagnostics::Diagnostic;
use model::entries;
use model::semantic_types;
use tree::ast::Tree;

/// The names of the declarations of `tree`, which are `declarations`, with
/// the errors of names declared twice.
pub fn module_names(
    tree: &Tree,
    declarations: &entries::Declarations,
) -> (entries::Names, Vec<Diagnostic>) {
    let file = &tree.file;
    let mut names = entries::Names::default();
    let mut diagnostics = Vec::new();
    let is_function_of_type = |entry: &entries::Entry| match &entry.kind {
        entries::EntryKind::Function(function) => function.owner.is_some(),
        _ => false,
    };
    for (slot, entry) in declarations.in_order() {
        let text = entry.name.text(file);
        if is_function_of_type(entry) || text.is_empty() {
            continue; // a type's function below; a name missing after a syntax error
        }
        if let Some(&first) = names.declarations.get(text) {
            let first = declarations.entry(first).name.span;
            let diagnostic = Diagnostic::redeclared(file, text, "module", entry.name.span, first);
            diagnostics.push(diagnostic);
            continue;
        }
        // A built-in type's name always means the type (`Symbol::Builtin`).
        if semantic_types::builtin::names_a_builtin_type(text) {
            let what = "a declaration";
            let diagnostic = Diagnostic::type_name_taken(file, text, what, entry.name.span);
            diagnostics.push(diagnostic);
            continue;
        }
        names.declarations.insert(text.into(), slot);
    }
    for (slot, entry) in declarations.in_order() {
        let entries::EntryKind::Function(entries::FunctionEntry {
            owner: Some(owner), ..
        }) = &entry.kind
        else {
            continue;
        };
        let owner_type = (names.declarations.get(owner.text(file)).copied())
            .filter(|&declared| declarations.entry(declared).is_type());
        let Some(owner_type) = owner_type else {
            let message = format!(
                "`{}` is not a type declared in this module",
                owner.text(file)
            );
            diagnostics.push(
                Diagnostic::new(diagnostics::INVALID_DECLARATION, message)
                    .label(file, owner.span, "")
                    .note("a type's functions are declared in the module of the type"),
            );
            continue;
        };
        // A struct's fields, an interface's methods and an enum's cases are
        // its names too: `p.x`, a call through an interface and
        // `Shape::Circle` must each mean one thing.
        let text = entry.name.text(file);
        let members = match &declarations.entry(owner_type).kind {
            entries::EntryKind::Struct { fields } => &fields[..],
            entries::EntryKind::Interface { methods } => &methods[..],
            entries::EntryKind::Enum { cases } => &cases[..],
            _ => &[],
        };
        let first = (members.iter().map(|member| member.span))
            .find(|&member| file.slice(member) == text)
            .or_else(|| {
                let functions = names.functions.get(&owner_type)?;
                Some(declarations.entry(*functions.get(text)?).name.span)
            });
        if let Some(first) = first {
            let diagnostic = Diagnostic::redeclared(file, text, "type", entry.name.span, first);
            diagnostics.push(diagnostic);
            continue;
        }
        if !text.is_empty() {
            let functions = names.functions.entry(owner_type).or_default();
            functions.insert(text.into(), slot);
        }
    }
    (names, diagnostics)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use source::SourceFile;
    use tree::ast::Tree;

    use super::module_names;

    /// `text` parsed, with no syntax error.
    fn parsed(text: &str) -> Tree {
        let (tree, errors) = parser::parse(&Arc::new(SourceFile::new("main.peep", text)));
        assert!(errors.is_empty(), "{errors:?}");
        tree
    }

    #[test]
    fn declarations_are_named_by_their_places() {
        let tree = parsed(
            "fn main() { const K: i32 = 1; later(); }\n\
            fn later() {}\n\
            const Limit: i32 = 4;\n\
            struct Point { x: i32 }\n\
            fn Point::length(&self) -> i32 { return 0; }\n\
            fn Point::origin() -> Point { return .{ x = 0 }; }\n",
        );
        let entries = crate::entries::module_entries(&tree);
        let declarations = model::entries::Declarations::new(entries, &tree.file, None);
        let (names, errors) = module_names(&tree, &declarations);
        assert!(errors.is_empty());
        // A place counts top-level declarations only: `main`'s body `const`
        // does not move `later`.
        let declared = |name: &str| names.declarations.get(name).copied();
        assert_eq!(
            [
                declared("main"),
                declared("later"),
                declared("Limit"),
                declared("Point")
            ],
            [Some(0), Some(1), Some(2), Some(3)]
        );
        assert_eq!(
            declared("length"),
            None,
            "a type's function is not a module name"
        );
        assert_eq!(declared("origin"), None);
        assert_eq!(names.functions[&3].get("origin"), Some(&5));
        assert_eq!(names.functions[&3].get("length"), Some(&4));
    }

    #[test]
    fn a_name_declared_twice_keeps_its_first_meaning() {
        let tree = parsed("const A: i32 = 1;\nfn A() {}\n");
        let entries = crate::entries::module_entries(&tree);
        let declarations = model::entries::Declarations::new(entries, &tree.file, None);
        let (names, errors) = module_names(&tree, &declarations);
        assert_eq!(names.declarations.get("A"), Some(&0));
        let messages: Vec<_> = (errors.iter())
            .map(|d| (d.code.id, d.message.as_str(), d.labels.len()))
            .collect();
        assert_eq!(
            messages,
            [("T0003", "`A` is already declared in this module", 2)]
        );
    }

    #[test]
    fn a_type_function_needs_a_type_of_its_module() {
        // The owner may be declared below; anything but a type of this
        // module is refused, and a function declared twice in a type is
        // reported; the module's own `a` is another name.
        let tree = parsed(
            "fn Point::a() {}\nstruct Point { x: i32 }\nfn Point::a() {}\n\
            const Limit: i32 = 1;\nfn Limit::b() {}\nfn Missing::c() {}\n\
            type Other = Point;\nfn Other::d() {}\nfn i32::e() {}\nfn a() {}\n",
        );
        let entries = crate::entries::module_entries(&tree);
        let declarations = model::entries::Declarations::new(entries, &tree.file, None);
        let (names, errors) = module_names(&tree, &declarations);
        assert_eq!(names.functions[&1].get("a"), Some(&0));
        assert_eq!(names.declarations.get("a"), Some(&9));
        let messages: Vec<&str> = errors.iter().map(|d| d.message.as_str()).collect();
        assert_eq!(
            messages,
            [
                "`a` is already declared in this type",
                "`Limit` is not a type declared in this module",
                "`Missing` is not a type declared in this module",
                "`Other` is not a type declared in this module",
                "`i32` is not a type declared in this module",
            ]
        );
    }

    #[test]
    fn a_function_may_not_take_a_member_name() {
        let tree = parsed(
            "struct Point { x: i32, y: i32 }\n\
            struct Box<T> { value: T }\n\
            fn Point::x() {}\n\
            fn Point::y(&self) {}\n\
            fn Box::value(&self) {}\n\
            fn Point::sum(&self) {}\n",
        );
        let entries = crate::entries::module_entries(&tree);
        let declarations = model::entries::Declarations::new(entries, &tree.file, None);
        let (names, errors) = module_names(&tree, &declarations);
        let point = &names.functions[&0];
        assert_eq!((point.get("x"), point.get("y")), (None, None));
        assert_eq!(point.get("sum"), Some(&5));
        assert!(!names.functions.contains_key(&1), "`Box` has no function");
        // Each error points at the function, then at the field.
        let found: Vec<_> = errors
            .iter()
            .map(|d| {
                let lines = d
                    .labels
                    .iter()
                    .map(|label| tree.file.line(label.at.span.start as usize));
                (d.code.id, d.message.as_str(), lines.collect::<Vec<_>>())
            })
            .collect();
        assert_eq!(
            found,
            [
                ("T0003", "`x` is already declared in this type", vec![3, 1]),
                ("T0003", "`y` is already declared in this type", vec![4, 1]),
                (
                    "T0003",
                    "`value` is already declared in this type",
                    vec![5, 2]
                ),
            ]
        );
    }
}
