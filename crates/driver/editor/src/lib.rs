//! What an editor asks of a check, answered the same way for the language
//! server and for the web page: what hover shows at a place, and where the
//! name there is declared. Each driver gives the modules read from the
//! file asked about and turns the answer into its own format.

pub mod facts;
mod markdown;

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use model::semantic_types;
use source::SourceFile;
use source::Span;
use tree::ast;

/// What a check of a program found that hover and go to definition read:
/// the program as compiled, and the facts of each of its modules' text and
/// the names of its constants, by file (`facts::output_facts`).
#[derive(Default)]
pub struct Found {
    pub program: Option<model::program::Program>,
    pub facts: HashMap<PathBuf, Vec<facts::CachedFact>>,
}

/// What hover shows at the 1-based `line` and UTF-16 `column` of the file
/// `modules` are read from, in Markdown; each module comes with what the
/// check of its program found, in the order they are searched: what the keyword, operator or
/// literal there is, else what the name there stands for (`name_at`). A
/// built-in name's doc is for a target whose pointers take `pointer_bits`.
pub fn hover(
    modules: &[(&Found, &model::program::Module)],
    line: usize,
    column: usize,
    pointer_bits: u32,
) -> Option<String> {
    // A keyword, an operator or a literal is a token, not a name: asked
    // first, so `/` in `a/2` is not read as the end of `a`.
    let &(found, module) = modules.first()?;
    if let Some(hover) = token_doc(found, module, line, column) {
        return Some(hover);
    }
    let (found, module, name) = name_at(modules, line, column)?;
    if let facts::CachedKind::Builtin = name.kind {
        let written = module.ast.file.slice(name.span);
        let doc = semantic_types::builtin::builtin_doc(written, pointer_bits)?;
        return Some(markdown::doc_hover(written, &doc));
    }
    declaration_of(found, module, name).map(|(_, _, hover)| hover)
}

/// The file and span where the name at the 1-based `line` and UTF-16
/// `column` of the file `modules` are read from is declared (`name_at`). A
/// built-in name is declared nowhere.
pub fn definition<'a>(
    modules: &[(&'a Found, &'a model::program::Module)],
    line: usize,
    column: usize,
) -> Option<(&'a Arc<SourceFile>, Span)> {
    let (found, module, name) = name_at(modules, line, column)?;
    if let facts::CachedKind::Builtin = name.kind {
        return None;
    }
    declaration_of(found, module, name).map(|(file, declared, _)| (file, declared))
}

/// What hover shows for the keyword, operator or literal at the 1-based
/// `line` and UTF-16 `column` of `module`, if one is there: its text, or a
/// literal's type, as a Peeper block, then what it is.
fn token_doc(
    found: &Found,
    module: &model::program::Module,
    line: usize,
    column: usize,
) -> Option<String> {
    let tree = &module.ast;
    let offset = tree.file.utf16_offset(line, column) as u32;
    // Only the lexer tells a keyword from the same word in a comment or
    // a string.
    let (tokens, _) = lexer::scan(&tree.file);
    let mut tokens = tokens.iter();
    let token = tokens.find(|token| token.span.start <= offset && offset < token.span.end)?;
    // Which operator a token is (`-` subtracts or negates) the tree
    // tells: a binary one sits between its operands, a unary one starts
    // its expression. It wins over the token's own doc, which is for its
    // other uses (`&` is a bit-and or a reference).
    let (start, end) = (token.span.start, token.span.end);
    let operator = |expression| match tree.exprs[expression] {
        ast::Expr::Binary { op, left, right }
            if tree.exprs.span(left).end <= start && end <= tree.exprs.span(right).start =>
        {
            Some((op.symbol(), op.doc()))
        }
        ast::Expr::Unary { op, .. } if tree.exprs.span(expression).start == start => {
            Some((op.symbol(), op.doc()))
        }
        _ => None,
    };
    let mut operators = tree.exprs.ids().filter_map(operator);
    if let Some((shown, doc)) = operators.find(|&(symbol, _)| symbol == token.kind.text()) {
        return Some(markdown::doc_hover(shown, doc));
    }
    let doc = token.kind.doc()?;
    // A literal shows the type its check gave it; `self`, which is a
    // variable, its binding, from its declaration when this is a use.
    let facts = found.facts.get(Path::new(&tree.file.path));
    let facts = facts.map_or(&[][..], Vec::as_slice);
    let kind_at = |span: Span| {
        let found = facts.iter().find(|fact| fact.span == span);
        found.map(|fact| &fact.kind)
    };
    let declared = match kind_at(token.span) {
        Some(&facts::CachedKind::Local { declared }) => kind_at(declared),
        kind => kind,
    };
    let shown = match declared {
        Some(facts::CachedKind::Literal { ty }) => ty.clone(),
        Some(facts::CachedKind::Variable { mutable, ty }) => {
            binding(*mutable, token.kind.text(), ty.as_deref())
        }
        _ => token.kind.text().to_string(),
    };
    Some(markdown::doc_hover(&shown, doc))
}

/// The name at the 1-based `line` and UTF-16 `column` of the file `modules`
/// are read from, and what it stands for: a name the check of a module's
/// program recorded, a local's use giving the local's declaration, which
/// holds what is known of it; else the name of one of the module's
/// declarations; with what that check found and the module. A name holds
/// the bytes of its span, and else one ending at the place is taken, as a
/// cursor right after a word is on it; each rule is tried in every module
/// before the next.
fn name_at<'a>(
    modules: &[(&'a Found, &'a model::program::Module)],
    line: usize,
    column: usize,
) -> Option<(&'a Found, &'a model::program::Module, facts::CachedFact)> {
    let holds: [fn(Span, u32) -> bool; 2] = [
        |span, offset| span.start <= offset && offset < span.end,
        |span, offset| span.end == offset,
    ];
    holds.into_iter().find_map(|holds| {
        modules.iter().find_map(|&(found, module)| {
            let file = PathBuf::from(&module.ast.file.path);
            let offset = module.ast.file.utf16_offset(line, column) as u32;
            let contains_offset = |span: Span| holds(span, offset);
            let facts = found.facts.get(&file).map_or(&[][..], Vec::as_slice);
            let mut names = facts.iter().filter(|fact| {
                !matches!(fact.kind, facts::CachedKind::Literal { .. })
                    && contains_offset(fact.span)
            });
            if let Some(name) = names.next() {
                let name = match name.kind {
                    facts::CachedKind::Local { declared } => {
                        facts.iter().find(|fact| fact.span == declared)?
                    }
                    _ => name,
                };
                return Some((found, module, name.clone()));
            }
            let tree = &module.ast;
            let declarations = tree.declarations();
            let declared = declarations.enumerate().find_map(|(index, declaration)| {
                let span = tree.decls[declaration].name().span;
                contains_offset(span).then_some((index, span))
            });
            let (position, span) = declared?;
            let kind = facts::CachedKind::Declaration {
                file,
                position: position as u32,
                copy: None,
            };
            Some((found, module, facts::CachedFact { span, kind }))
        })
    })
}

/// The file and span where the name `fact`, found in `module`, is declared,
/// and what hover shows for it. A built-in name has no declaration.
fn declaration_of<'a>(
    found: &'a Found,
    module: &'a model::program::Module,
    fact: facts::CachedFact,
) -> Option<(&'a Arc<SourceFile>, Span, String)> {
    let facts::CachedFact { span, kind } = fact;
    let program = found.program.as_ref()?;
    match kind {
        facts::CachedKind::Variable { mutable, ty } => {
            let (file, declared) = (&module.ast.file, span);
            let binding = binding(mutable, file.slice(declared), ty.as_deref());
            let hover = markdown::hover_text(file, &module.path, declared, &binding, None, None);
            Some((file, declared, hover))
        }
        facts::CachedKind::Constant { text } => {
            let (tree, declared) = (&module.ast, span);
            let mut declarations = tree.decls.ids();
            let declaration =
                declarations.find(|&declaration| tree.decls[declaration].name().span == declared);
            let hover = if let Some(declaration) = declaration {
                markdown::declaration_hover(
                    tree,
                    declaration,
                    &module.path,
                    text.as_ref(),
                    None,
                    false,
                )
            } else {
                // A `const` parameter, as written: only a copy knows its value.
                let params = &tree.children.params;
                let parameter = (params.ids()).find(|&parameter| {
                    params[parameter]
                        .name
                        .is_some_and(|name| name.span == declared)
                })?;
                let written = tree.file.slice(params.span(parameter));
                markdown::hover_text(&tree.file, &module.path, declared, written, None, None)
            };
            Some((&tree.file, declared, hover))
        }
        facts::CachedKind::Member {
            file,
            position,
            place,
        } => {
            let declared_in = program.module_of(&file)?;
            let tree = &declared_in.ast;
            let path = &declared_in.path;
            // In range, as for `Declaration`.
            let &ast::Decl::Type(written) = &tree.decls[tree.declaration(position)] else {
                unreachable!("a member's owner is a type declaration")
            };
            let (declared, hover) = match tree.types[written.ty] {
                ast::Type::Struct { fields } => {
                    let field = (tree.children.lists.items(fields)).nth(place as usize)?;
                    let declared = tree.children.fields[field].name.span;
                    let shown = tree.file.slice(tree.children.fields.span(field));
                    let hover = markdown::hover_text(&tree.file, path, declared, shown, None, None);
                    (declared, hover)
                }
                ast::Type::Interface { methods } => {
                    let method = (tree.children.lists.items(methods)).nth(place as usize)?;
                    let elsewhere = declared_in.path != module.path;
                    let hover =
                        markdown::declaration_hover(tree, method, path, None, None, elsewhere);
                    (tree.decls[method].name().span, hover)
                }
                _ => unreachable!("only a struct or an interface has members"),
            };
            Some((&tree.file, declared, hover))
        }
        facts::CachedKind::Declaration {
            file,
            position,
            copy,
        } => {
            let declared_in = program.module_of(&file)?;
            let tree = &declared_in.ast;
            // In range: a module whose declarations changed changes
            // its interface, so its importers' names are found again.
            let declaration = tree.declaration(position);
            let declared = tree.decls[declaration].name().span;
            // A module constant's checked value is cached with its name.
            let mut facts = found.facts.get(&file).into_iter().flatten();
            let constant = facts.find_map(|fact| match &fact.kind {
                facts::CachedKind::Constant { text } if fact.span == declared => text.as_ref(),
                _ => None,
            });
            let elsewhere = declared_in.path != module.path;
            let path = &declared_in.path;
            let copy = copy.as_deref();
            let hover =
                markdown::declaration_hover(tree, declaration, path, constant, copy, elsewhere);
            Some((&tree.file, declared, hover))
        }
        facts::CachedKind::TypeParameter { declared } => {
            // Only a copy knows its type.
            let file = &module.ast.file;
            let binding = binding(false, file.slice(declared), Some("type"));
            let hover = markdown::hover_text(file, &module.path, declared, &binding, None, None);
            Some((file, declared, hover))
        }
        facts::CachedKind::Local { .. } => unreachable!("`name_at` gives a local's declaration"),
        facts::CachedKind::Literal { .. } => unreachable!("`name_at` gives no literal"),
        facts::CachedKind::Module(file) => {
            let imported = program.module_of(&file)?;
            // In a string: a highlighter would read `06_x` as a number.
            let hover = format!("```peeper\nimport \"{}\"\n```\n", imported.path);
            Some((&imported.ast.file, Span::at(0), hover))
        }
        facts::CachedKind::Builtin => {
            unreachable!("`hover` and `definition` answer a built-in name")
        }
    }
}

/// A variable as hover shows it: `name: ty`, or `mut name: ty`; its name
/// alone when its type is not known.
fn binding(mutable: bool, name: &str, ty: Option<&str>) -> String {
    let mut binding = String::new();
    if mutable {
        binding.push_str("mut ");
    }
    binding.push_str(name);
    if let Some(ty) = ty {
        binding.push_str(": ");
        binding.push_str(ty);
    }
    binding
}
