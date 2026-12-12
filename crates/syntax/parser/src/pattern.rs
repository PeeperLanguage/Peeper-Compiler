//! Patterns: what a `match` arm and a payload test and take apart, and
//! the smaller part of them a `let` takes apart into names.

use arena::Id;
use diagnostics::Diagnostic;
use tree::ast::Pattern;

use token::TokenKind;

use crate::Parser;
use crate::is_name;
use tree::operators::Precedence;

impl Parser {
    /// Reads `.{ a, b as c, ... }`, or `::{ ... }` after a path: fields to
    /// take apart, each bound by its own name or given to what `item` reads
    /// after `as`, and one `...` for the fields left out. A `=` written for
    /// `as` is read as `as`.
    pub(crate) fn struct_pattern(&mut self, item: fn(&mut Self) -> Id<Pattern>) -> Id<Pattern> {
        let start = self.next().span.start; // `.` or `::`
        let fields = self.delimited(
            TokenKind::LeftBrace,
            TokenKind::RightBrace,
            false,
            |kind| is_name(kind) || kind == TokenKind::Ellipsis,
            |p| {
                let field_token = p.tok();
                if field_token.kind == TokenKind::Ellipsis {
                    p.next();
                    return p.add(field_token.span.start, Pattern::Rest);
                }
                let field = p.name();
                let mut pattern = None;
                let t = p.tok();
                if t.kind == TokenKind::As || t.kind == TokenKind::Assign {
                    p.next();
                    if t.kind == TokenKind::Assign {
                        let fix = p.fix(t.span, "as");
                        let help = format!("write `{} as name`", p.text(field_token));
                        p.repair(
                            Diagnostic::new(
                                diagnostics::EXPECTED_TOKEN,
                                "a destructure field is renamed with `as`",
                            )
                            .label(&p.tree.file, t.span, "")
                            .help(help, vec![fix]),
                        );
                    }
                    pattern = Some(item(p));
                }
                p.add(field_token.span.start, Pattern::Field { field, pattern })
            },
        );
        self.report_extra_rest(fields);
        self.add(start, Pattern::Struct(fields))
    }

    /// Reads `[a, b, ...]`: what `item` reads for each element of an array,
    /// in order, and one `...` for the elements left out.
    pub(crate) fn array_pattern(&mut self, item: fn(&mut Self) -> Id<Pattern>) -> Id<Pattern> {
        let start = self.tok().span.start;
        let elements = self.delimited(
            TokenKind::LeftBracket,
            TokenKind::RightBracket,
            false,
            starts_part,
            |p| p.part_pattern(item),
        );
        self.report_extra_rest(elements);
        self.add(start, Pattern::Array(elements))
    }

    /// Reads `(pattern)`, which is what `item` reads, or `(a, b, ...)`: what
    /// `item` reads for each part of a tuple, in order, and one `...` for
    /// the parts left out. `(...)` alone names no part of a tuple.
    pub(crate) fn parenthesized_pattern(
        &mut self,
        item: fn(&mut Self) -> Id<Pattern>,
    ) -> Id<Pattern> {
        let start = self.tok().span.start;
        let pattern = self.parenthesized(starts_part, |p| p.part_pattern(item), Pattern::Tuple);
        match self.tree.patterns[pattern] {
            Pattern::Tuple(parts) => self.report_extra_rest(parts),
            Pattern::Rest => {
                let parts = self.tree.children.lists.add(&[pattern.into()]);
                return self.add(start, Pattern::Tuple(parts));
            }
            _ => {}
        }
        pattern
    }

    /// Reads an item of an array or tuple pattern: what `item` reads, or
    /// the `...` for the parts left out.
    fn part_pattern(&mut self, item: fn(&mut Self) -> Id<Pattern>) -> Id<Pattern> {
        if self.at(TokenKind::Ellipsis) {
            let start = self.next().span.start;
            return self.add(start, Pattern::Rest);
        }
        item(self)
    }

    /// Reports each `...` of `items` after the first: one stands for all
    /// the parts left out.
    fn report_extra_rest(&mut self, items: arena::List<Pattern>) {
        let extras: Vec<_> = (self.tree.children.lists.items(items))
            .filter(|&item| matches!(self.tree.patterns[item], Pattern::Rest))
            .skip(1)
            .collect();
        for extra in extras {
            let span = self.tree.patterns.span(extra);
            let fix = self.fix(span, "");
            self.repair(
                Diagnostic::new(
                    diagnostics::EXPECTED_TOKEN,
                    "one `...` stands for all the parts left out",
                )
                .label(&self.tree.file, span, "")
                .help("remove this `...`", vec![fix]),
            );
        }
    }

    /// Reads what a `let` takes apart a value into: a name, `_`, or a
    /// shape, `( )`, `[ ]` or `.{ }`, of the same. A value, a case, `none`
    /// or `?pattern` there tests the value, which a `let` cannot do: it is
    /// read and reported.
    pub(crate) fn destructure_item(&mut self) -> Id<Pattern> {
        source::grow_stack(|| {
            let t = self.tok();
            match t.kind {
                TokenKind::Underscore => {
                    self.next();
                    self.add(t.span.start, Pattern::Wildcard)
                }
                TokenKind::Dot => self.struct_pattern(Self::destructure_item),
                TokenKind::LeftBracket => self.array_pattern(Self::destructure_item),
                TokenKind::LeftParen => self.parenthesized_pattern(Self::destructure_item),
                TokenKind::Ident
                    if !matches!(self.ahead(1).kind, TokenKind::ColonColon | TokenKind::Less) =>
                {
                    let name = self.name();
                    self.tree.add(Pattern::Binding, name.span)
                }
                kind if starts_pattern(kind) => {
                    let test = self.pattern();
                    let span = self.tree.patterns.span(test);
                    self.repair(
                        Diagnostic::new(
                            diagnostics::INVALID_EXPRESSION,
                            "`let` only takes values apart",
                        )
                        .label(&self.tree.file, span, "")
                        .help("to test a value, use `match`", Vec::new()),
                    );
                    self.add(t.span.start, Pattern::Invalid)
                }
                _ => {
                    self.fail(
                        Diagnostic::new(diagnostics::EXPECTED_TOKEN, "expected a name")
                            .label(&self.tree.file, t.span, "")
                            .help("write a name, `_`, `( )`, `[ ]` or `.{ }`", Vec::new()),
                    );
                    self.add(self.here().start, Pattern::Invalid)
                }
            }
        })
    }

    /// Reads a path written as in an expression, perhaps followed by an
    /// inner pattern, `::(pattern)` or `::{ fields }`; what the path names,
    /// an enum case, the checker finds.
    pub(crate) fn path_pattern(&mut self) -> Id<Pattern> {
        let start = self.tok().span.start;
        let path = self.expression_path();
        let inner = match (self.at(TokenKind::ColonColon), self.ahead(1).kind) {
            (true, TokenKind::LeftBrace) => Some(self.struct_pattern(Self::pattern)),
            (true, TokenKind::LeftParen) => {
                self.next();
                Some(self.parenthesized_pattern(Self::pattern))
            }
            _ => None,
        };
        self.add(start, Pattern::Path { path, inner })
    }

    /// Reads a pattern, of a `match` arm, a payload or what an optional
    /// holds: `_`, a name, a literal value, `.{ fields }`, `none`,
    /// `?pattern`, or a path to a case or a `const`.
    pub(crate) fn pattern(&mut self) -> Id<Pattern> {
        // Patterns in patterns, `A::B::(C::D::(...))` or `???x`, are a deep
        // recursion.
        source::grow_stack(|| {
            let t = self.tok();
            match t.kind {
                TokenKind::Question | TokenKind::QuestionQuestion => {
                    self.next();
                    let inner = self.pattern();
                    // `??` is one token holding two markers: an optional
                    // holding one.
                    let inner = if t.kind == TokenKind::QuestionQuestion {
                        self.add(t.span.start + 1, Pattern::Present(inner))
                    } else {
                        inner
                    };
                    self.add(t.span.start, Pattern::Present(inner))
                }
                TokenKind::None => {
                    self.next();
                    self.add(t.span.start, Pattern::None)
                }
                TokenKind::Underscore => {
                    self.next();
                    self.add(t.span.start, Pattern::Wildcard)
                }
                TokenKind::Dot => self.struct_pattern(Self::pattern),
                TokenKind::LeftBracket => self.array_pattern(Self::pattern),
                TokenKind::LeftParen => self.parenthesized_pattern(Self::pattern),
                TokenKind::Ident
                    if !matches!(self.ahead(1).kind, TokenKind::ColonColon | TokenKind::Less) =>
                {
                    let name = self.name();
                    self.tree.add(Pattern::Binding, name.span)
                }
                TokenKind::Ident => self.path_pattern(),
                kind if starts_value(kind) => {
                    let value = self.expr(Precedence::Prefix);
                    self.add(t.span.start, Pattern::Value(value))
                }
                _ => {
                    self.fail(
                        Diagnostic::new(
                            diagnostics::EXPECTED_TOKEN,
                            "expected a pattern",
                        )
                        .label(&self.tree.file, t.span, "")
                        .help(
                            "write `_`, a name, a literal, `.{ field }`, `none`, `?pattern`, or a case",
                            Vec::new(),
                        ),
                    );
                    self.add(self.here().start, Pattern::Invalid)
                }
            }
        })
    }
}

/// Whether a token of the kind `kind` starts an item `Parser::part_pattern`
/// reads, for a `match` or a `let`: a `let` reads a test to report it.
fn starts_part(kind: TokenKind) -> bool {
    starts_pattern(kind) || kind == TokenKind::Ellipsis
}

/// Whether a token of the kind `kind` starts a pattern `Parser::pattern`
/// reads.
pub(crate) const fn starts_pattern(kind: TokenKind) -> bool {
    starts_value(kind)
        || matches!(
            kind,
            TokenKind::Question
                | TokenKind::QuestionQuestion
                | TokenKind::None
                | TokenKind::Underscore
                | TokenKind::Dot
                | TokenKind::LeftBracket
                | TokenKind::LeftParen
                | TokenKind::Ident
        )
}

/// Whether a token of the kind `kind` starts a literal value a pattern
/// matches: `1`, `-1`, `'a'`, `b'a'`, `"text"`, `c"text"`, `true`, `false`.
const fn starts_value(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Number
            | TokenKind::Minus
            | TokenKind::Char
            | TokenKind::ByteChar
            | TokenKind::String
            | TokenKind::CString
            | TokenKind::True
            | TokenKind::False
    )
}
