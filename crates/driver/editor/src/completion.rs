//! Which names may be written at a place: what completion offers.

use std::collections::HashSet;
use std::sync::Arc;

use model::thir;
use source::SourceFile;
use source::Span;
use token::TokenKind;

use crate::Found;

impl<'p> Found<'p> {
    /// The names that may be written at the place, in a word ending at or
    /// holding it, each once: after `value.` what the value has
    /// (`Checker::member_names`), after `name::` what the name holds
    /// (`Checker::path_names`), else its declaration's locals in scope, the
    /// nearest first, then the names it sees (`Checker::global_names`).
    /// None in a comment, in a literal or between declarations.
    pub(crate) fn completion(&mut self) -> Option<Vec<&'p str>> {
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
        let names: Vec<&'p str> = match before.map(|token| (token.kind, token.span)) {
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
                self.checker.path_names(symbol, self.module, head.span)
            }
            _ => {
                let body = &self.body;
                let locals = (body.locals_at(offset).into_iter().rev())
                    .map(|local| file.slice(body.declared_at(local)));
                locals
                    .chain(self.checker.global_names(definition))
                    .collect()
            }
        };
        let mut seen = HashSet::new();
        Some(
            names
                .into_iter()
                .filter(|name| seen.insert(*name))
                .collect(),
        )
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
