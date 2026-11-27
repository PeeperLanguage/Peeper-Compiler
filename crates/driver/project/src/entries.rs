//! The entry of each top-level declaration of a loaded module
//! (`model::entries::Entry`): what other modules and later phases read of
//! it. Each concept builds its own; this only dispatches.

mod functions;
mod interfaces;
mod structs;

use arena::List;
use model::entries::Entry;
use model::entries::EntryKind;
use source::Span;
use tree::ast;
use tree::ast::Tree;

/// The entry of each top-level declaration of `tree`, by its place.
pub fn module_entries(tree: &Tree) -> Vec<Entry> {
    let entry = |declaration| {
        let declared = tree.decls[declaration];
        let (kind, copy_parameters) = match declared {
            ast::Decl::Function(function) => functions::entry(tree, &function),
            ast::Decl::Type(written) => {
                let kind = match tree.types[written.ty] {
                    ast::Type::Struct { fields } => structs::entry(tree, fields),
                    ast::Type::Interface { methods } => interfaces::entry(tree, methods),
                    ast::Type::Enum { .. } => EntryKind::Enum,
                    _ => unreachable!("only `struct`, `iface` and `enum` begin a type declaration"),
                };
                (kind, type_parameters(tree, written.type_parameters))
            }
            ast::Decl::Alias(written) => (
                EntryKind::Alias,
                type_parameters(tree, written.type_parameters),
            ),
            ast::Decl::Const { .. } => (EntryKind::Constant, Box::default()),
        };
        Entry {
            name: declared.name(),
            copy_parameters,
            kind,
        }
    };
    tree.declarations().map(entry).collect()
}

/// Where each of a type's `<T>` is named: what a copy of it is made for.
fn type_parameters(tree: &Tree, parameters: List<ast::Name>) -> Box<[Option<Span>]> {
    let names = tree.children.lists.items(parameters);
    names
        .map(|parameter| Some(tree.children.names.span(parameter)))
        .collect()
}
