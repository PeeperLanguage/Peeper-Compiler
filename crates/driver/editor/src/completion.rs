//! Which names may be written at a place: what completion offers.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write;
use std::sync::Arc;

use arena::Arena;
use arena::Id;
use ids::DefId;
use model::editor_facts;
use model::entries;
use model::semantic_types;
use model::thir;
use source::SourceFile;
use source::Span;
use token::Token;
use token::TokenKind;
use tree::ast;

use crate::CallSnippet;
use crate::Completion;
use crate::Completions;
use crate::Found;
use crate::Member;
use crate::NameKind;

#[derive(Clone, Copy)]
struct CallSite<'p> {
    word: Span,
    implicit: usize,
    receiver: bool,
    owner_type: Option<semantic_types::TypeId>,
    separator: Option<&'p str>,
}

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
        let declaration = self
            .module()
            .declarations
            .entry(definition.index)
            .declaration;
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
        let named = |(name, symbol)| {
            let fact = editor_facts::FactKind::named(symbol);
            (Cow::Borrowed(name), Some(fact))
        };
        let receiver = before.is_some_and(|token| token.kind == TokenKind::Dot);
        let field_names = self.literal_field_names(word);
        let (names, owner_type, separator) = match before.map(|token| (token.kind, token.span)) {
            _ if let Some(names) = field_names => (names, None, None),
            Some((TokenKind::Dot, dot)) => {
                let exprs = &self.body.exprs;
                let ending = exprs
                    .ids()
                    .filter(|&expr| exprs.span(expr).end == dot.start);
                let receiver = ending.min_by_key(|&expr| exprs.span(expr).start)?;
                let ty = exprs[receiver].ty;
                let owner = self.tables.types[ty].pointee().unwrap_or(ty);
                let module = self.module;
                (self.checker().member_names(ty, module), Some(owner), None)
            }
            Some((TokenKind::ColonColon, colons)) => {
                let preceding = tokens.partition_point(|token| token.span.end <= colons.start);
                let owner_end = tokens[..preceding].last()?.span.end;
                let head = self.facts.iter().copied().find(|fact| {
                    fact.span.end == owner_end
                        && matches!(
                            fact.kind,
                            editor_facts::FactKind::Name(_) | editor_facts::FactKind::PathType(_)
                        )
                })?;
                let module = self.module;
                let (names, owner) = self.checker().path_names(head, module);
                let left = tokens.partition_point(|token| token.span.end <= head.span.start);
                // Only the first path segment accepts owner type arguments.
                let first = left == 0 || tokens[left - 1].kind != TokenKind::ColonColon;
                let separator = file.slice(Span {
                    start: colons.start,
                    end: word.start,
                });
                let separator = (first && !separator.contains(['\n', '\r'])).then_some(separator);
                (names.into_iter().map(named).collect(), owner, separator)
            }
            _ => {
                let globals = self.checker().global_names(definition);
                let body = &self.body;
                let locals = (locals_at(body, word.start).into_iter().rev()).map(|local| {
                    (
                        file.slice(body.declared_at(local)),
                        thir::Symbol::Local(local),
                    )
                });
                let names = locals.chain(globals).map(named).collect();
                (names, None, None)
            }
        };
        let site = implicit.map(|implicit| CallSite {
            word,
            implicit,
            receiver,
            owner_type,
            separator,
        });
        let mut seen = HashSet::new();
        let items = names
            .into_iter()
            .filter(|(name, _)| seen.insert(name.clone()))
            .map(|(name, stands_for)| self.described(name, stands_for, site))
            .collect();
        Some(Completions { file, word, items })
    }

    /// The fields of the struct literal that holds `word` where a field's
    /// name is written, not in a field's value, each with what it stands
    /// for: of the type the literal's check found, whatever its fields are.
    fn literal_field_names(
        &self,
        word: Span,
    ) -> Option<Vec<(Cow<'p, str>, Option<editor_facts::FactKind>)>> {
        let tree = &self.module().ast;
        let within = |outer: Span| outer.start <= word.start && word.end <= outer.end;
        let literal = (tree.exprs.ids()).find(|&expr| {
            let ast::Expr::StructLiteral { fields } = tree.exprs[expr] else {
                return false;
            };
            let span = tree.exprs.span(expr);
            let text = tree.file.slice(span);
            // Between its `{` and its `}`, which one being typed may lack: a
            // path before it, `Shape::Box::{`, is no field.
            let Some(open) = text.find('{') else {
                return false;
            };
            let braces = Span {
                start: span.start + open as u32 + 1,
                end: span.end - u32::from(text.ends_with('}')),
            };
            let in_value = (tree.children.lists.items(fields))
                .any(|field| within(tree.exprs.span(tree.children.field_values[field].value)));
            within(braces) && !in_value
        })?;
        let span = tree.exprs.span(literal);
        let exprs = &self.body.exprs;
        let checked = (exprs.ids()).find(|&expr| {
            exprs.span(expr) == span && matches!(exprs[expr].kind, thir::ExprKind::RecordLiteral(_))
        })?;
        let owner = self.tables.types[exprs[checked].ty].definition()?;
        let modules = self.program.modules.as_slice();
        let fields = model::program::field_names(modules, owner).enumerate();
        let named = |(place, name)| {
            let place = place as u32;
            let fact = editor_facts::FactKind::Member { owner, place };
            (Cow::Borrowed(name), Some(fact))
        };
        Some(fields.map(named).collect())
    }

    /// The name `name` that completion offers, with what it is and how it
    /// is declared, from what it `stands_for`: `None` for `len`.
    fn described(
        &mut self,
        name: Cow<'p, str>,
        stands_for: Option<editor_facts::FactKind>,
        site: Option<CallSite<'p>>,
    ) -> Completion<'p> {
        let modules = self.program.modules.as_slice();
        let mut snippet = None;
        let (kind, declared) = match stands_for {
            None => (NameKind::Field, None),
            Some(editor_facts::FactKind::Member { owner, place }) => {
                let tree = &modules[owner.module.index()].ast;
                match crate::member(modules, owner, place) {
                    Some(Member::Field(field)) => {
                        let declared = tree.children.fields.span(field);
                        (NameKind::Field, Some(crate::one_line(&tree.file, declared)))
                    }
                    Some(Member::Method(method)) => {
                        snippet = self.call_snippet(&name, tree, method, site, None);
                        let head = crate::head(tree, method);
                        (NameKind::Method, Some(crate::one_line(&tree.file, head)))
                    }
                    Some(Member::Case(case)) => {
                        let declared = tree.children.variants.span(case);
                        (
                            NameKind::EnumCase,
                            Some(crate::one_line(&tree.file, declared)),
                        )
                    }
                    None => unreachable!("a member's place is among its owner's members"),
                }
            }
            Some(editor_facts::FactKind::Name(symbol)) => match symbol {
                thir::Symbol::Case { .. } => {
                    unreachable!("a case's fact is a member (`FactKind::named`)")
                }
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
                    let declaration = model::program::entry(modules, function).declaration;
                    snippet = self.call_snippet(&name, tree, declaration, site, Some(function));
                    (
                        kind,
                        Some(crate::one_line(&tree.file, crate::head(tree, declaration))),
                    )
                }
                thir::Symbol::Type(definition) => {
                    let kind = match model::program::entry(modules, definition).kind {
                        entries::EntryKind::Interface { .. } => NameKind::Interface,
                        entries::EntryKind::Enum { .. } => NameKind::Enum,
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
                    let variable = &self.body.variables[variable];
                    let ty = self.known_type(variable.ty);
                    let binding = crate::binding(variable.mutable, &name, ty.as_deref());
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
                    let binding = crate::binding(false, &name, ty.as_deref());
                    (NameKind::Constant, Some(format!("const {binding}")))
                }
                thir::Symbol::TypeArgument { .. } => {
                    let binding = crate::binding(false, &name, Some("type"));
                    (NameKind::TypeParameter, Some(binding))
                }
                thir::Symbol::Builtin(_) => (NameKind::Type, None),
            },
            Some(editor_facts::FactKind::Part(ty)) => {
                let ty = self.known_type(ty);
                let binding = crate::binding(false, &name, ty.as_deref());
                (NameKind::Field, Some(binding))
            }
            Some(_) => unreachable!("completion offers only names, members and parts"),
        };

        Completion {
            name,
            kind,
            declared,
            snippet,
        }
    }

    /// Format only the lists the checker says are needed. If the site cannot
    /// express one, the completion inserts only the name.
    fn call_snippet(
        &mut self,
        name: &str,
        tree: &ast::Tree,
        declaration: Id<ast::Decl>,
        site: Option<CallSite<'_>>,
        definition: Option<DefId>,
    ) -> Option<CallSnippet> {
        let site = site?;
        let ast::Decl::Function(function) = tree.decls[declaration] else {
            unreachable!("a callable completion names a function")
        };
        let signature = function.signature;
        if site.implicit > signature.parameters.len() {
            return None;
        }
        let [owner, callable] = match definition {
            Some(definition) if self.program.checkable => self.checker().needs_type_arguments(
                definition,
                site.owner_type,
                usize::from(site.receiver),
                site.word,
            )?,
            // A broken import blocks inference, not syntax-only snippets.
            Some(_)
                if !signature.owner_parameters.is_empty()
                    || !signature.type_parameters.is_empty() =>
            {
                return None;
            }
            _ => [false, false],
        };
        if site.receiver && callable {
            return None;
        }
        let separator = if owner { site.separator? } else { "" };
        let mut text = String::new();
        let mut tab = 0;
        let mut type_list = |text: &mut String, parameters| {
            text.push_str("::<");
            let names = tree
                .children
                .lists
                .items(parameters)
                .map(|parameter| tree.file.slice(tree.children.names.span(parameter)));
            write_placeholders(text, &mut tab, names);
            text.push('>');
        };
        if owner {
            type_list(&mut text, signature.owner_parameters);
            for ch in separator.chars() {
                if matches!(ch, '$' | '}' | '\\') {
                    text.push('\\');
                }
                text.push(ch);
            }
        }
        text.push_str(name);
        if callable {
            type_list(&mut text, signature.type_parameters);
        }
        let arguments = tree
            .children
            .lists
            .items(signature.parameters)
            .skip(site.implicit)
            .filter_map(|id| {
                let parameter = tree.children.params[id];
                if matches!(tree.types[parameter.ty], ast::Type::Variadic { .. }) {
                    return None;
                }
                let name = parameter.name.map(|name| name.text(&tree.file));
                Some(name.filter(|name| !name.is_empty()).unwrap_or("argument"))
            });
        text.push('(');
        write_placeholders(&mut text, &mut tab, arguments);
        text.push_str(")$0");
        let prefix = owner.then(|| {
            (
                site.word.start - separator.len() as u32,
                format!("{separator}{name}"),
            )
        });
        Some(CallSnippet { text, prefix })
    }

    /// The head of the declaration `definition` on one line (`crate::head`).
    fn declared_head(&self, definition: DefId) -> String {
        let modules = &self.program.modules;
        let tree = &modules[definition.module.index()].ast;
        let declaration = model::program::entry(modules, definition).declaration;
        let head = crate::head(tree, declaration);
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
    // A number right after `.` names a tuple's part: `t.1`.
    let is_word = |index: usize| {
        let kind = tokens[index].kind;
        let part = kind == TokenKind::Number
            && index
                .checked_sub(1)
                .is_some_and(|before| tokens[before].kind == TokenKind::Dot);
        part || kind == TokenKind::Ident
            || token::KEYWORDS.contains(&kind)
            || token::NAMES.contains(&kind)
    };
    let ended = tokens.partition_point(|token| token.span.end <= offset);
    let last = ended.checked_sub(1).map(|index| tokens[index]);
    let word = match (last, tokens.get(ended)) {
        (_, Some(holding)) if holding.span.start <= offset && is_word(ended) => holding.span,
        (_, Some(holding)) if holding.span.start < offset => return None,
        (Some(last), _) if last.span.end == offset && is_word(ended - 1) => last.span,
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

fn write_placeholders<'a>(
    text: &mut String,
    tab: &mut usize,
    names: impl Iterator<Item = &'a str>,
) {
    for (index, argument) in names.enumerate() {
        if index != 0 {
            text.push_str(", ");
        }
        *tab += 1;
        write!(text, "${{{tab}:{argument}}}").unwrap();
    }
}
