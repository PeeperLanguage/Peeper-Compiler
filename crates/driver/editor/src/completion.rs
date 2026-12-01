//! Which names may be written at a place: what completion offers.

use std::collections::HashSet;
use std::sync::Arc;

use arena::Arena;
use arena::Id;
use model::DefId;
use model::entries;
use model::semantic_types;
use model::thir;
use source::SourceFile;
use source::Span;
use token::Token;
use token::TokenKind;
use tree::ast;

use crate::Completion;
use crate::Completions;
use crate::Found;
use crate::Member;
use crate::NameKind;

impl<'p> Found<'p> {
    /// The names that may be written at the place, in a word ending at or
    /// holding it, each once: after `value.` what the value has
    /// (`Checker::member_names`), after `name::` what the name holds
    /// (`Checker::path_names`), else its declaration's locals in scope, the
    /// nearest first, then the names it sees (`Checker::global_names`).
    /// None in a comment, in a literal or between declarations.
    pub(crate) fn completion(&mut self, include_arguments: bool) -> Option<Completions<'p>> {
        let definition = self.declaration?;
        let tree = &self.module().ast;
        let file = &tree.file;
        let offset = self.offset;
        let declaration = tree.declaration(definition.index);
        let declared = tree.decls.span(declaration);
        let (word, before, tokens) = completion_word(file, declared, offset)?;
        let implicit = if include_arguments {
            let after = tokens.partition_point(|token| token.span.start < word.end);
            let next = tokens[after..]
                .iter()
                .find(|token| token.kind != TokenKind::DocComment);
            let has_suffix = next.is_some_and(|token| {
                matches!(token.kind, TokenKind::LeftParen | TokenKind::ColonColon)
            });
            let expression = match tree.decls[declaration] {
                ast::Decl::Function(function) => function.body.is_some_and(|body| {
                    let span = tree.blocks.span(body);
                    span.start < offset && offset < span.end
                }),
                ast::Decl::Const {
                    value: Some(value), ..
                } => tree.exprs.span(value).start <= offset,
                _ => false,
            };
            (expression && !has_suffix)
                .then(|| implicit_arguments(tree, declared, word, before))
                .flatten()
        } else {
            None
        };
        let named = |(name, symbol)| (name, Some(thir::FactKind::Name(symbol)));
        let names = match before.map(|token| (token.kind, token.span)) {
            Some((TokenKind::Dot, dot)) => {
                let exprs = &self.body.exprs;
                let ending = exprs
                    .ids()
                    .filter(|&expr| exprs.span(expr).end == dot.start);
                let receiver = ending.min_by_key(|&expr| exprs.span(expr).start)?;
                self.checker.member_names(exprs[receiver].ty, self.module)
            }
            Some((TokenKind::ColonColon, colons)) => {
                let head = self
                    .facts
                    .iter()
                    .find(|fact| fact.span.end == colons.start)?;
                let thir::FactKind::Name(symbol) = head.kind else {
                    return None;
                };
                self.checker
                    .path_names(symbol, self.module, head.span)
                    .into_iter()
                    .map(named)
                    .collect()
            }
            _ => {
                let body = &self.body;
                let locals = (locals_at(body, word.start).into_iter().rev()).map(|local| {
                    (
                        file.slice(body.declared_at(local)),
                        thir::Symbol::Local(local),
                    )
                });
                locals
                    .chain(self.checker.global_names(definition))
                    .map(named)
                    .collect()
            }
        };
        let mut seen = HashSet::new();
        let items = names
            .into_iter()
            .filter(|&(name, _)| seen.insert(name))
            .map(|(name, stands_for)| self.described(name, stands_for, implicit))
            .collect();
        Some(Completions { file, word, items })
    }

    /// The name `name` that completion offers, with what it is and how it
    /// is declared, from what it `stands_for`: `None` for `len`.
    fn described(
        &self,
        name: &'p str,
        stands_for: Option<thir::FactKind>,
        implicit: Option<usize>,
    ) -> Completion<'p> {
        let modules = self.program.modules.as_slice();
        let mut arguments = None;
        let (kind, declared) = match stands_for {
            None => (NameKind::Field, None),
            Some(thir::FactKind::Member { owner, place }) => {
                let tree = &modules[owner.module.index()].ast;
                match crate::member(tree, owner, place) {
                    Some(Member::Field(field)) => {
                        let declared = tree.children.fields.span(field);
                        (NameKind::Field, Some(crate::one_line(&tree.file, declared)))
                    }
                    Some(Member::Method(method)) => {
                        arguments = implicit.and_then(|skip| argument_names(tree, method, skip));
                        let head = crate::head(tree, method);
                        (NameKind::Method, Some(crate::one_line(&tree.file, head)))
                    }
                    None => unreachable!("a member's place is among its owner's members"),
                }
            }
            Some(thir::FactKind::Name(symbol)) => match symbol {
                thir::Symbol::Function(function) => {
                    let takes_self = model::program::entry(modules, function)
                        .function()
                        .takes_self;
                    let kind = if takes_self {
                        NameKind::Method
                    } else {
                        NameKind::Function
                    };
                    let tree = &modules[function.module.index()].ast;
                    let declaration = tree.declaration(function.index);
                    arguments = implicit.and_then(|skip| argument_names(tree, declaration, skip));
                    (
                        kind,
                        Some(crate::one_line(&tree.file, crate::head(tree, declaration))),
                    )
                }
                thir::Symbol::Type(definition) => {
                    let kind = match model::program::entry(modules, definition).kind {
                        entries::EntryKind::Interface { .. } => NameKind::Interface,
                        entries::EntryKind::Enum => NameKind::Enum,
                        _ => NameKind::Type,
                    };
                    (kind, Some(self.declared_head(definition)))
                }
                // The written type is enough for display; evaluating the
                // initializer would check code unrelated to the cursor.
                thir::Symbol::Constant(definition) => {
                    (NameKind::Constant, Some(self.declared_head(definition)))
                }
                thir::Symbol::Module(import) => {
                    (NameKind::Module, Some(self.written_import(import)))
                }
                thir::Symbol::Local(thir::Local::Variable(variable)) => {
                    let variable = self.body.variables[variable];
                    let ty = self.known_type(variable.ty);
                    let binding = crate::binding(variable.mutable, name, ty.as_deref());
                    (NameKind::Variable, Some(binding))
                }
                thir::Symbol::Local(thir::Local::Constant(constant)) => {
                    let ty = match &self.body.constants[constant].value {
                        Some(semantic_types::CheckedConstant::Known(constant)) => {
                            self.known_type(constant.ty)
                        }
                        Some(semantic_types::CheckedConstant::PerCopy(ty)) => self.known_type(*ty),
                        None => None,
                    };
                    let binding = crate::binding(false, name, ty.as_deref());
                    (NameKind::Constant, Some(format!("const {binding}")))
                }
                thir::Symbol::TypeArgument { .. } => {
                    let binding = crate::binding(false, name, Some("type"));
                    (NameKind::TypeParameter, Some(binding))
                }
                thir::Symbol::Builtin(_) => (NameKind::Type, None),
            },
            Some(_) => unreachable!("completion offers only names and members"),
        };
        Completion {
            name,
            kind,
            declared,
            arguments,
        }
    }

    /// The head of the declaration `definition` on one line (`crate::head`).
    fn declared_head(&self, definition: DefId) -> String {
        let tree = &self.program.modules[definition.module.index()].ast;
        let head = crate::head(tree, tree.declaration(definition.index));
        crate::one_line(&tree.file, head)
    }
}

/// The locals `body` can use in a word that starts at `at`, in declaration
/// order: each from where it is visible to its block's end. A word that
/// starts where a statement ends is after it; one that starts before, as in
/// its own value, is not. Locals shadowed by later bindings are included too.
fn locals_at(body: &thir::Body, at: u32) -> Vec<thir::Local> {
    let visible = |scope: Id<thir::Block>, from: Option<u32>| {
        from.is_some_and(|from| from <= at) && at < body.blocks.span(scope).end
    };
    let variables = (body.variables.ids())
        .filter(|&variable| {
            let declared = &body.variables[variable];
            visible(declared.scope, declared.visible_from)
        })
        .map(thir::Local::Variable);
    let constants = (body.constants.ids())
        .filter(|&constant| {
            let declared = &body.constants[constant];
            visible(declared.scope, declared.visible_from)
        })
        .map(thir::Local::Constant);
    let mut locals: Vec<thir::Local> = variables.chain(constants).collect();
    locals.sort_by_key(|&local| body.declared_at(local).start);
    locals
}

/// The whole word replaced by completion, the token before it, and the
/// declaration's tokens for checking whether a call suffix already exists.
fn completion_word(
    file: &SourceFile,
    declared: Span,
    offset: u32,
) -> Option<(Span, Option<Token>, Vec<Token>)> {
    // Only the declaration's text is scanned, as it starts with a token
    // and holds the place: a long file is not scanned for each request.
    let part = Arc::new(SourceFile::new(file.path.as_str(), file.slice(declared)));
    let (mut tokens, _) = lexer::scan(&part);
    tokens.retain(|token| token.kind != TokenKind::Eof);
    for token in &mut tokens {
        let Span { start, end } = token.span;
        token.span = Span {
            start: declared.start + start,
            end: declared.start + end,
        };
    }
    let is_word = |kind: TokenKind| {
        kind == TokenKind::Ident || token::KEYWORDS.contains(&kind) || token::NAMES.contains(&kind)
    };
    let ended = tokens.partition_point(|token| token.span.end <= offset);
    let last = ended.checked_sub(1).map(|index| tokens[index]);
    let word = match (last, tokens.get(ended)) {
        (_, Some(holding)) if holding.span.start <= offset && is_word(holding.kind) => holding.span,
        (_, Some(holding)) if holding.span.start < offset => return None,
        (Some(last), _) if last.span.end == offset && is_word(last.kind) => last.span,
        // No name is written inside a literal or a doc comment.
        (Some(last), _)
            if last.span.end == offset
                && matches!(
                    last.kind,
                    TokenKind::Number
                        | TokenKind::String
                        | TokenKind::CString
                        | TokenKind::Char
                        | TokenKind::ByteChar
                        | TokenKind::DocComment
                ) =>
        {
            return None;
        }
        _ => {
            let from = last.map_or(declared.start, |last| last.span.end);
            if lexer::in_comment(&file.text, from as usize, offset as usize) {
                return None;
            }
            Span {
                start: offset,
                end: offset,
            }
        }
    };
    let before = tokens[..tokens.partition_point(|token| token.span.end <= word.start)]
        .last()
        .copied();
    Some((word, before, tokens))
}

/// How many arguments the source already supplies when completing a call:
/// `self` after a dot, then the first written argument after `|>`. `None`
/// where the parsed tree puts the name outside an expression or statement.
fn implicit_arguments(
    tree: &ast::Tree,
    declared: Span,
    word: Span,
    before: Option<Token>,
) -> Option<usize> {
    let empty = word.start == word.end;
    let kind = before.map(|token| token.kind);
    // A missing name or expression is recorded at the previous token's end.
    let name = if empty {
        Span::at(before.map_or(word.end, |token| token.span.end) as usize)
    } else {
        word
    };
    let receiver = usize::from(kind == Some(TokenKind::Dot));
    let matches_site = |id| {
        let span = tree.exprs.span(id);
        match tree.exprs[id] {
            ast::Expr::Name => !empty && span == name,
            ast::Expr::Selector { field, .. } => field.span == name,
            ast::Expr::Path(_) => {
                span.start <= name.start
                    && span.end == name.end
                    && (!empty || kind == Some(TokenKind::ColonColon))
            }
            ast::Expr::Invalid => empty && span == name,
            _ => false,
        }
    };
    let mut in_expression = false;
    for id in declaration_nodes(&tree.exprs, declared) {
        if let ast::Expr::Pipe { target, .. } = tree.exprs[id]
            && matches_site(target)
        {
            return Some(receiver + 1);
        }
        in_expression |= matches_site(id);
    }
    if in_expression {
        return Some(receiver);
    }
    let token = before.filter(|_| empty)?;
    let starts_statement = match token.kind {
        TokenKind::LeftBrace => declaration_nodes(&tree.blocks, declared)
            .any(|block| tree.blocks.span(block).start == token.span.start),
        TokenKind::Semicolon | TokenKind::RightBrace => declaration_nodes(&tree.stmts, declared)
            .any(|stmt| tree.stmts.span(stmt).end == token.span.end),
        _ => false,
    };
    starts_statement.then_some(0)
}

/// `Parser::module` reads one top-level declaration at a time. A node's
/// end may go backward within a declaration (the short callee of `f::<T>()`),
/// but never across its boundaries. Seek only at a declaration boundary.
fn declaration_nodes<T>(arena: &Arena<T>, declared: Span) -> impl Iterator<Item = Id<T>> + '_ {
    let (mut first, mut stop) = (0, arena.len());
    while first < stop {
        let middle = first + (stop - first) / 2;
        if arena.span(Id::from_index(middle)).end <= declared.start {
            first = middle + 1;
        } else {
            stop = middle;
        }
    }
    (first..arena.len())
        .map(Id::from_index)
        .take_while(move |&id| arena.span(id).end <= declared.end)
}

/// The written parameters still needed at this call site. The variadic tail
/// can be empty; an unnamed parameter still needs an argument.
fn argument_names(
    tree: &ast::Tree,
    declaration: Id<ast::Decl>,
    implicit: usize,
) -> Option<Vec<&str>> {
    let ast::Decl::Function(function) = tree.decls[declaration] else {
        unreachable!("a callable completion names a function")
    };
    let parameters = function.signature.parameters;
    if implicit > parameters.len()
        || (parameters.is_empty() && !function.signature.type_parameters.is_empty())
    {
        // A generic with no parameters needs `::<...>` before `()`.
        return None;
    }
    Some(
        tree.children
            .lists
            .items(parameters)
            .skip(implicit)
            .filter_map(|id| {
                let param = tree.children.params[id];
                if matches!(tree.types[param.ty], ast::Type::Variadic { .. }) {
                    return None;
                }
                let name = param
                    .name
                    .map(|name| name.text(&tree.file))
                    .filter(|name| !name.is_empty());
                Some(name.unwrap_or("argument"))
            })
            .collect(),
    )
}
