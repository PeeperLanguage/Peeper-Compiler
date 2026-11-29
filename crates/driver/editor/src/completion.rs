//! Which names may be written at a place: what completion offers.

use std::collections::HashSet;
use std::sync::Arc;

use model::DefId;
use model::entries;
use model::semantic_types;
use model::thir;
use source::SourceFile;
use source::Span;
use token::TokenKind;

use crate::Completion;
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
    pub(crate) fn completion(&mut self) -> Option<Vec<Completion<'p>>> {
        let definition = self.declaration?;
        let tree = &self.module().ast;
        let file = &tree.file;
        let offset = self.offset;
        // Only the declaration's text is scanned, as it starts with a token
        // and holds the place: a long file is not scanned for each request.
        let declared = tree.decls.span(tree.declaration(definition.index));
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
            kind == TokenKind::Ident
                || token::KEYWORDS.contains(&kind)
                || token::NAMES.contains(&kind)
        };
        let ended = tokens.partition_point(|token| token.span.end <= offset);
        let last = ended.checked_sub(1).map(|index| tokens[index]);
        // Where the word written at the place starts.
        let start = match (last, tokens.get(ended)) {
            (_, Some(holding)) if holding.span.start < offset => {
                is_word(holding.kind).then_some(holding.span.start)?
            }
            (Some(last), _) if last.span.end == offset && is_word(last.kind) => last.span.start,
            (Some(last), _) if last.span.end == offset && is_literal(last.kind) => return None,
            _ => {
                let from = last.map_or(declared.start, |last| last.span.end);
                if lexer::in_comment(&file.text, from as usize, offset as usize) {
                    return None;
                }
                offset
            }
        };
        let before = tokens[..tokens.partition_point(|token| token.span.end <= start)].last();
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
                let accepted = self.facts.iter().filter_map(|fact| match fact.kind {
                    thir::FactKind::Name(thir::Symbol::Local(local))
                        if fact.span == body.declared_at(local) =>
                    {
                        Some(local)
                    }
                    _ => None,
                });
                let locals = (body.locals_at(offset, accepted).into_iter().rev()).map(|local| {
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
            .map(|(name, stands_for)| self.described(name, stands_for))
            .collect();
        Some(items)
    }

    /// The name `name` that completion offers, with what it is and how it
    /// is declared, from what it `stands_for`: `None` for `len`.
    fn described(&self, name: &'p str, stands_for: Option<thir::FactKind>) -> Completion<'p> {
        let modules = self.modules;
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
                    (kind, Some(self.declared_head(function)))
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
                    let ty = match &self.body.constants[constant] {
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
        }
    }

    /// The head of the declaration `definition` on one line (`crate::head`).
    fn declared_head(&self, definition: DefId) -> String {
        let tree = &self.modules[definition.module.index()].ast;
        let head = crate::head(tree, tree.declaration(definition.index));
        crate::one_line(&tree.file, head)
    }
}

/// Whether a token of `kind` is a literal or a doc comment, inside which no
/// name is written.
fn is_literal(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Number
            | TokenKind::String
            | TokenKind::CString
            | TokenKind::Char
            | TokenKind::ByteChar
            | TokenKind::DocComment
    )
}
