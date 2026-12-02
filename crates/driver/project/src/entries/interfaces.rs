//! An interface's entry: its methods' names, in order.

use arena::List;
use model::entries;
use tree::ast;
use tree::ast::Tree;

/// The entry of an interface of `tree` declaring `methods`.
pub(super) fn entry(tree: &Tree, methods: List<ast::Decl>) -> entries::EntryKind {
    let methods = tree.children.lists.items(methods);
    entries::EntryKind::Interface {
        methods: methods.map(|method| tree.decls[method].name()).collect(),
    }
}
