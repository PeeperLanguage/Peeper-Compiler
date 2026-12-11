//! Patterns: what a `match` arm, a payload and `let .{ }` take apart.

use arena::Id;
use diagnostics::Diagnostic;
use tree::ast::Pattern;

use token::TokenKind;

use crate::Parser;
use crate::is_name;
use tree::operators::Precedence;

impl Parser {
    /// Reads `.{ a, b as c, .. }`, or `::{ ... }` after a path: fields to
    /// bind, each by its own name or by the name after `as`, and a `..` for
    /// the fields left out, which must come last.
    /// A `=` written for `as` is read as `as`.
    pub(crate) fn struct_pattern(&mut self) -> Id<Pattern> {
        let start = self.next().span.start; // `.` or `::`
        let fields = self.delimited(
            TokenKind::LeftBrace,
            TokenKind::RightBrace,
            false,
            |kind| is_name(kind) || kind == TokenKind::DotDot,
            |p| {
                let field_token = p.tok();
                if field_token.kind == TokenKind::DotDot {
                    p.next();
                    return p.add(field_token.span.start, Pattern::Rest);
                }
                let field = p.name();
                let mut binding = None;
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
                    binding = Some(p.name());
                }
                p.add(field_token.span.start, Pattern::Field { field, binding })
            },
        );
        self.report_rest_not_last(fields, "..");
        self.add(start, Pattern::Struct(fields))
    }

    /// Reads `[a, _, ...]`: a name to bind or `_` for each element of an
    /// array, in order, and a `...` for the elements left out, which must
    /// come last.
    pub(crate) fn array_pattern(&mut self) -> Id<Pattern> {
        let start = self.tok().span.start;
        let elements = self.delimited(
            TokenKind::LeftBracket,
            TokenKind::RightBracket,
            false,
            |kind| is_name(kind) || matches!(kind, TokenKind::Underscore | TokenKind::Ellipsis),
            |p| {
                let t = p.next();
                let element = match t.kind {
                    TokenKind::Ellipsis => Pattern::Rest,
                    TokenKind::Underscore => Pattern::Wildcard,
                    _ => Pattern::Binding,
                };
                p.add(t.span.start, element)
            },
        );
        self.report_rest_not_last(elements, "...");
        self.add(start, Pattern::Array(elements))
    }

    /// Reports each `rest`, the `Rest` of `items`, that is not the last.
    fn report_rest_not_last(&mut self, items: arena::List<Pattern>, rest: &str) {
        let ids: Vec<_> = self.tree.children.lists.items(items).collect();
        for &item in ids.iter().take(ids.len().saturating_sub(1)) {
            if let Pattern::Rest = self.tree.patterns[item] {
                let span = self.tree.patterns.span(item);
                let message = format!("`{rest}` must be the last destructure item");
                self.repair(Diagnostic::new(diagnostics::EXPECTED_TOKEN, message).label(
                    &self.tree.file,
                    span,
                    "",
                ));
            }
        }
    }

    /// Reads a path written as in an expression, perhaps followed by an
    /// inner pattern, `::(pattern)` or `::{ fields }`; what the path names,
    /// an enum case, the checker finds.
    pub(crate) fn path_pattern(&mut self) -> Id<Pattern> {
        let start = self.tok().span.start;
        let path = self.expression_path();
        let inner = match (self.at(TokenKind::ColonColon), self.ahead(1).kind) {
            (true, TokenKind::LeftBrace) => Some(self.struct_pattern()),
            (true, TokenKind::LeftParen) => {
                self.next();
                let open = self.next();
                let inner = self.pattern();
                self.close(TokenKind::RightParen, open);
                Some(inner)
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
                TokenKind::Dot => self.struct_pattern(),
                TokenKind::LeftBracket => self.array_pattern(),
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
