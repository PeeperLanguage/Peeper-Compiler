//! What hover shows, as Markdown: what a name declares, and the docs of a
//! keyword or built-in.

use std::fmt::Write;

use arena::Id;
use source::SourceFile;
use source::Span;
use tree::ast;

use crate::facts;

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
    constant: Option<&facts::ConstantText>,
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
            Some(facts::ConstantText { ty, value: checked }),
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
        (ast::Decl::Type(declared), _)
            if matches!(tree.types[declared.ty], ast::Type::Struct { .. }) =>
        {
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
/// Writes to `facts` each function of the struct named `owner` in `tree`,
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
