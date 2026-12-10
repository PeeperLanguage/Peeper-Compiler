//! An enum's entry: its cases' names, in order.

use arena::List;
use model::entries;
use tree::ast;
use tree::ast::Tree;

/// The entry of an enum of `tree` declaring `variants`.
pub(super) fn entry(tree: &Tree, variants: List<ast::Variant>) -> entries::EntryKind {
    let variants = tree.children.lists.items(variants);
    entries::EntryKind::Enum {
        cases: variants
            .map(|variant| tree.children.variants[variant].name)
            .collect(),
    }
}
