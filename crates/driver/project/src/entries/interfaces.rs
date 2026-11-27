//! An interface's entry: its methods' names, in order.

use arena::List;
use model::entries::EntryKind;
use tree::ast;
use tree::ast::Tree;

/// The entry of an interface of `tree` declaring `methods`.
pub(super) fn entry(tree: &Tree, methods: List<ast::Decl>) -> EntryKind {
    let methods = tree.children.lists.items(methods);
    EntryKind::Interface {
        methods: methods.map(|method| tree.decls[method].name()).collect(),
    }
}
