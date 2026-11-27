//! A struct's entry: its fields' names, in order.

use arena::List;
use model::entries::EntryKind;
use tree::ast;
use tree::ast::Tree;

/// The entry of a struct of `tree` declaring `fields`.
pub(super) fn entry(tree: &Tree, fields: List<ast::Field>) -> EntryKind {
    let fields = tree.children.lists.items(fields);
    EntryKind::Struct {
        fields: fields
            .map(|field| tree.children.fields[field].name)
            .collect(),
    }
}
