//! What hover shows, as Markdown: what a name declares, and the docs of a
//! keyword or built-in.

use std::fmt::Write;

use arena::Id;
use model::DeclarationCopy;
use model::semantic_types;
use source::SourceFile;
use source::Span;
use tree::ast;

/// What hover writes in place of what it leaves out, as a function's body.
const HIDDEN: &str = "/* ... */";

/// What hover shows for `declaration` of the module at `module`
/// (`hover_text`), its attributes first: a constant as its name, type and
/// value, from `constant`, worked out from its initializer; a function up to
/// its body, which is `HIDDEN`, under `copy`, the signature of the copy a
/// call made of it, when hovered at one; a struct whole, then its functions (`write_functions`), only
/// the exported ones when hovered `from_elsewhere`, another module; another
/// declaration, or a constant with an error, whole.
pub(crate) fn declaration_hover(
    tree: &ast::Tree,
    declaration: Id<ast::Decl>,
    module: &str,
    constant: Option<&ConstantText>,
    copy: Option<&str>,
    from_elsewhere: bool,
) -> String {
    let span = tree.decls.span(declaration);
    let decl = &tree.decls[declaration];
    let metadata = decl.metadata();
    // The attributes are written before the declaration's span.
    let start = tree
        .children
        .lists
        .items(metadata.attributes)
        .next()
        .map_or(span.start, |first| {
            tree.children.attributes.span(first).start
        });
    let written = |end: u32| tree.file.text[start as usize..end as usize].trim();
    let (facts, from) = match (decl, constant) {
        (
            ast::Decl::Const {
                name,
                value: Some(value),
                ..
            },
            Some(ConstantText { ty, value: checked }),
        ) => {
            let mut facts = written(span.start).to_string(); // the attributes
            if !facts.is_empty() {
                facts.push('\n');
            }
            _ = write!(facts, "const {}: {ty} = {checked}", name.text(&tree.file));
            let initializer = tree.file.slice(tree.exprs.span(*value));
            (facts, (initializer != checked).then_some(initializer))
        }
        (
            ast::Decl::Function(ast::Function {
                body: Some(body), ..
            }),
            _,
        ) => {
            let signature = written(tree.blocks.span(*body).start);
            (format!("{signature} {{ {HIDDEN} }}"), None)
        }
        (ast::Decl::Type(declared), _) => {
            let mut facts = written(span.end).to_string();
            write_functions(tree, declared.name, from_elsewhere, &mut facts);
            (facts, None)
        }
        _ => (written(span.end).to_string(), None),
    };
    // A call's copy, worked out from the function as written.
    let (facts, from) = match copy {
        Some(copy) => (copy, Some(facts.as_str())),
        None => (facts.as_str(), from),
    };
    let declared = decl.name().span;
    hover_text(
        &tree.file,
        module,
        declared,
        facts,
        from,
        metadata.doc_comment,
    )
}
/// Writes to `facts` each function of the type named `owner` in `tree`,
/// its body as `HIDDEN`, after a blank line; only the exported ones when
/// `exported_only`. A type's functions are declared in the type's module,
/// where its name names one declaration, so the written name finds them.
fn write_functions(tree: &ast::Tree, owner: ast::Ident, exported_only: bool, facts: &mut String) {
    let owner = owner.text(&tree.file);
    let mut separator = "\n\n";
    for declaration in tree.decls.ids() {
        let ast::Decl::Function(function) = &tree.decls[declaration] else {
            continue;
        };
        let name = function.name.text(&tree.file);
        let owned = function
            .owner
            .is_some_and(|written| written.text(&tree.file) == owner);
        if !owned || (exported_only && !model::program::is_exported(name)) {
            continue;
        }
        let span = tree.decls.span(declaration);
        let end = function
            .body
            .map_or(span.end, |body| tree.blocks.span(body).start);
        facts.push_str(separator);
        facts.push_str(tree.file.text[span.start as usize..end as usize].trim());
        if function.body.is_some() {
            _ = write!(facts, " {{ {HIDDEN} }}");
        }
        separator = "\n";
    }
}
/// What hover shows, in Markdown: `facts`, what the compiler knows of a name,
/// as a Peeper block, ending with the text they were worked out `from`, as an
/// expansion shows its macro; then where the name `declared` is, in the module
/// `module` read from `file`, and its doc comment `doc_comment` as prose.
pub(crate) fn hover_text(
    file: &SourceFile,
    module: &str,
    declared: Span,
    facts: &str,
    from: Option<&str>,
    doc_comment: Option<Span>,
) -> String {
    let mut hover = String::from("```peeper\n");
    hover.push_str(facts);
    if let Some(from) = from {
        hover.push_str("\n\n// from\n");
        hover.push_str(from);
    }
    hover.push_str("\n```\n\n---\n\n");
    // Not in the block: a highlighter would read a path's `06_x` as a number.
    let line = file.line(declared.start as usize);
    _ = writeln!(hover, "*in* `{module}` *· line {line}*");
    if let Some(doc_comment) = doc_comment {
        hover.push('\n');
        for line in file.slice(doc_comment).lines() {
            let line = line.trim_start();
            let line = line.strip_prefix("///").unwrap_or(line);
            hover.push_str(line.strip_prefix(' ').unwrap_or(line));
            hover.push('\n');
        }
    }
    hover
}
/// What hover shows for a word the language gives, `word`, such as a
/// keyword or a built-in type: the word as a Peeper block, then `doc`,
/// Markdown.
pub(crate) fn doc_hover(word: &str, doc: &str) -> String {
    format!("```peeper\n{word}\n```\n\n---\n\n{doc}\n")
}

/// The signature of `copy`, a function of `modules` whose function type is
/// `ty` of `types`, as its declaration writes it, but each parameter with
/// the type the copy takes, a `const` one with what it is given, and no
/// type parameters.
pub(crate) fn copy_signature(
    modules: &[model::program::Module],
    copy: DeclarationCopy,
    ty: semantic_types::TypeId,
    types: &semantic_types::Types,
) -> String {
    let tree = &modules[copy.definition.module.index()].ast;
    let ast::Decl::Function(function) = model::program::declaration(modules, copy.definition)
    else {
        unreachable!("a copy is of a function")
    };
    let semantic_types::Type::Function {
        parameters, result, ..
    } = &types[ty]
    else {
        unreachable!("a copy has a function type")
    };
    let text = |ty: semantic_types::TypeId| model::program::type_text(modules, types, ty);
    // The types its type parameters, its type's (`fn Box<T>::name`) and
    // its own (`<T>`), are given come first (`copy_parameters`).
    let type_parameters = function.signature.type_parameter_count();
    let mut given = types.arguments(copy.arguments)[type_parameters..].iter();
    let mut taken = parameters.iter();
    let mut signature = String::from("fn ");
    if let Some(owner) = function.owner {
        _ = write!(signature, "{}::", owner.text(&tree.file));
    }
    signature.push_str(function.name.text(&tree.file));
    signature.push('(');
    for (place, parameter) in tree
        .children
        .lists
        .items(function.signature.parameters)
        .enumerate()
    {
        if place > 0 {
            signature.push_str(", ");
        }
        let written = tree.file.slice(tree.children.params.span(parameter));
        let parameter = tree.children.params[parameter];
        let name = parameter.name.map_or("_", |name| name.text(&tree.file));
        if parameter.constant {
            match given
                .next()
                .expect("a copy is given each `const` parameter")
            {
                semantic_types::ConstArgument::Type(ty) => {
                    _ = write!(signature, "const {name}: type = {}", text(*ty));
                }
                // Of the type this copy gives it: `i32`, not the `T` written.
                semantic_types::ConstArgument::Value(semantic_types::CheckedConstant::Known(
                    constant,
                )) => {
                    let value = semantic_types::value_text(&constant.value, &types[constant.ty]);
                    _ = write!(signature, "const {name}: {} = {value}", text(constant.ty));
                }
                // As `Types::argument_text` writes it: each copy gives it.
                semantic_types::ConstArgument::Value(semantic_types::CheckedConstant::PerCopy(
                    ty,
                )) => {
                    _ = write!(signature, "const {name}: {} = _", text(*ty));
                }
            }
            continue;
        }
        let ty = *taken.next().expect("a copy's type has each parameter");
        match (&tree.types[parameter.ty], &types[ty]) {
            _ if tree.is_self(parameter) => signature.push_str(written),
            (ast::Type::Variadic { .. }, semantic_types::Type::Slice { mutable, element }) => {
                let mutable = if *mutable { "mut " } else { "" };
                _ = write!(signature, "{name}: ...{mutable}{}", text(*element));
            }
            _ => {
                let mutable = if parameter.mutable { "mut " } else { "" };
                _ = write!(signature, "{mutable}{name}: {}", text(ty));
            }
        }
    }
    signature.push(')');
    if *result != semantic_types::TypeId::VOID {
        _ = write!(signature, " -> {}", text(*result));
    }
    let mut separator = " in ";
    for origin in tree.children.lists.items(function.signature.origins) {
        signature.push_str(separator);
        signature.push_str(tree.file.slice(tree.children.names.span(origin)));
        separator = ", ";
    }
    signature
}
/// A constant's checked type and value, as hover shows them.
pub(crate) struct ConstantText {
    pub(crate) ty: String,
    pub(crate) value: String,
}
impl ConstantText {
    /// `constant`, of `modules`, whose type is in `types`.
    pub(crate) fn new(
        modules: &[model::program::Module],
        constant: &semantic_types::Constant,
        types: &semantic_types::Types,
    ) -> ConstantText {
        ConstantText {
            ty: model::program::type_text(modules, types, constant.ty),
            value: semantic_types::value_text(&constant.value, &types[constant.ty]).to_string(),
        }
    }
}
