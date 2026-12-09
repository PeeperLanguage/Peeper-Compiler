//! A function's entry: its owner, whether it takes `self`, how many `<T>`
//! it declares, what a call of it runs, and what a copy of it is made for.

use arena::Id;
use model::entries;
use source::Span;
use tree::ast;
use tree::ast::Tree;

/// The entry of `function`, of `tree`, and what a copy of it is made for.
pub(super) fn entry(
    tree: &Tree,
    function: &ast::Function,
) -> (entries::EntryKind, Box<[Option<Span>]>) {
    let parameters: Vec<ast::Param> = (tree.children.lists)
        .items(function.signature.parameters)
        .map(|parameter| tree.children.params[parameter])
        .collect();
    // A `const` one is never `...T`: its check refuses that.
    let kind = |parameter: &ast::Param| match tree.types[parameter.ty] {
        ast::Type::Type if parameter.constant => entries::ParameterKind::Type,
        _ if parameter.constant => entries::ParameterKind::Constant,
        ast::Type::Variadic { .. } => entries::ParameterKind::Variadic,
        _ => entries::ParameterKind::Value,
    };
    let entry = entries::FunctionEntry {
        owner: function.owner,
        runs: runs(tree, function),
        takes_self: parameters.first().is_some_and(|&first| tree.is_self(first)),
        parameters: parameters.iter().map(kind).collect(),
        owner_parameters: function.signature.owner_parameters.len(),
        type_parameters: function.signature.type_parameters.len(),
        marked_unsafe: function.marked_unsafe,
    };
    let copy_parameters = model::program::copy_parameters(tree, function.signature);
    (
        entries::EntryKind::Function(entry),
        copy_parameters.collect(),
    )
}

/// What a call of `function`, in `tree`, runs: C first, then the compiler,
/// then its body.
fn runs(tree: &Tree, function: &ast::Function) -> entries::Runs {
    let named = |name: &'static str| {
        (tree.children.lists.items(function.metadata.attributes)).filter(move |&attribute| {
            tree.children.attributes[attribute].name.text(&tree.file) == name
        })
    };
    if named(entries::EXTERN_ATTRIBUTE).next().is_some() {
        let symbol = extern_symbol(tree, named(entries::EXTERN_ATTRIBUTE));
        return entries::Runs::C { symbol };
    }
    if named(entries::BUILTIN_ATTRIBUTE).next().is_some() {
        return entries::Runs::Builtin;
    }
    if function.body.is_some() {
        return entries::Runs::Body;
    }
    entries::Runs::Nothing
}

/// The name in the `#[extern("name")]` of `attributes`, in `tree`, the
/// function's `extern` attributes. The error is where one of another
/// shape, a second one, or one whose name no symbol can have is written.
fn extern_symbol(
    tree: &Tree,
    mut attributes: impl Iterator<Item = Id<ast::Attribute>>,
) -> Result<Box<str>, Span> {
    let attribute = attributes.next().expect("a C function has an `extern`");
    let span = tree.children.attributes.span(attribute);
    let mut arguments = tree
        .children
        .lists
        .items(tree.children.attributes[attribute].arguments);
    let (Some(argument), None) = (arguments.next(), arguments.next()) else {
        return Err(span);
    };
    let ast::Expr::String(_) = tree.exprs[argument] else {
        return Err(span);
    };
    let text = tree.file.slice(tree.exprs.span(argument));
    let name = String::from_utf8_lossy(&literal::value(text)).into_owned();
    // No symbol has an empty name or one with a zero byte, which ends a C
    // name; `main` is the program's own, and `llvm.` names are LLVM's.
    if name.is_empty() || name.contains('\0') || name == "main" || name.starts_with("llvm.") {
        return Err(span);
    }
    if let Some(second) = attributes.next() {
        return Err(tree.children.attributes.span(second));
    }
    Ok(name.into_boxed_str())
}
