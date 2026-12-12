//! Arrays: `[N]T` and the array literal `[ ... ]`. A literal's entries may
//! spread (`values...`), which a call to a `...` parameter takes too.

use crate::Parser;
use crate::Rules;
use crate::expression;
use crate::types;
use arena::Id;
use diagnostics::Diagnostic;
use source::Span;
use token::Token;
use token::TokenKind;
use tree::ast;

/// Adds the rules that read array types and array literals to `rules`.
pub(crate) const fn rows(rules: &mut Rules) {
    rules.type_start(TokenKind::LeftBracket, array_type);
    rules.prefix(TokenKind::LeftBracket, array_literal);
}

/// Reads the `N]T` of `[N]T`, a type that starts at `start`, with its `[`;
/// a `[]T` alone is reported, as it has no fixed size.
fn array_type(p: &mut Parser, start: u32) -> Id<ast::Type> {
    let open = Token {
        kind: TokenKind::LeftBracket,
        span: Span {
            start,
            end: start + 1,
        },
    };
    let t = p.tok();
    // `[]T` alone, read whole so the message names it and parsing goes on.
    if t.kind == TokenKind::RightBracket {
        p.next();
        let element = p.type_expr();
        let ty = p.add(start, ast::Type::Invalid);
        // An element reported already, as `[]i32` in `[][]i32`, is the
        // one mistake: its fix fixes the whole.
        if let ast::Type::Invalid = p.tree.types[element] {
            return ty;
        }
        let element = p.tree.file.slice(p.tree.types.span(element));
        let message =
            format!("`[]{element}` is any number of `{element}`s, so it has no fixed size");
        let label = format!("use `[N]{element}` for a fixed array or `&[]{element}` for a slice");
        let span = p.tree.types.span(ty);
        p.repair(Diagnostic::new(diagnostics::INVALID_TYPE, message).label(
            &p.tree.file,
            span,
            label,
        ));
        return ty;
    }
    if t.kind != TokenKind::Number {
        p.fail(
            Diagnostic::new(diagnostics::INVALID_TYPE, "expected array length").label(
                &p.tree.file,
                t.span,
                "use `[N]T` for fixed arrays or `&[]T` for slices",
            ),
        );
        return p.add(start, ast::Type::Invalid);
    }
    p.next();
    p.check_number(t);
    p.close(TokenKind::RightBracket, open);
    let element = p.type_expr();
    let length = t.span;
    p.add(start, ast::Type::Array { length, element })
}

/// Reads `[entries]`, an array literal whose length is the number of
/// values they give; an entry is a value, or `values...`, which spreads an
/// array or a range: `(0..3)...` or `0..3...`. `[N]T` is the type, as an
/// argument that takes one (`names_a_type`).
fn array_literal(p: &mut Parser) -> Id<ast::Expr> {
    let start = p.tok().span.start;
    if names_a_type(p) {
        let ty = p.type_expr();
        return p.add(start, ast::Expr::Type(ty));
    }
    let entries = p.delimited(
        TokenKind::LeftBracket,
        TokenKind::RightBracket,
        false,
        expression::starts_expression,
        expression::spreadable,
    );
    p.add(start, ast::Expr::ArrayLiteral(entries))
}

/// Whether the `[` here begins an array type, not a literal: lengths alone,
/// `[N]` or `[]`, one after another, then a token that begins a type, as in
/// `[3]i32`, `[2][3]u8` or `[2]?i32`. `&`, `&&` and `*` also follow a
/// value, `[7][0] & x`, so after the lengths they are its operators.
fn names_a_type(p: &Parser) -> bool {
    let mut at = 0;
    while p.ahead(at).kind == TokenKind::LeftBracket {
        let length = usize::from(p.ahead(at + 1).kind == TokenKind::Number);
        if p.ahead(at + 1 + length).kind != TokenKind::RightBracket {
            return false;
        }
        at += 2 + length;
    }
    let after = p.ahead(at).kind;
    let operator = matches!(
        after,
        TokenKind::Ampersand | TokenKind::AndAnd | TokenKind::Asterisk
    );
    types::starts_type(after) && !operator
}

#[cfg(test)]
mod tests {
    //! Parsing arrays: the types `[N]T`, the literal `[ ... ]`, and their
    //! errors.

    use crate::testing;
    use arena::Id;
    use tree::ast;

    /// The written type `ty` with `[N]` for each array, `&[]` for each slice
    /// and the innermost type's text.
    fn shape(tree: &ast::Tree, ty: Id<ast::Type>) -> String {
        match tree.types[ty] {
            ast::Type::Array { length, element } => {
                format!("[{}]{}", tree.file.slice(length), shape(tree, element))
            }
            ast::Type::Slice { element, .. } => format!("&[]{}", shape(tree, element)),
            _ => tree.file.slice(tree.types.span(ty)).to_string(),
        }
    }

    /// `[N]T` is a type wherever a type goes, an array's element too, and
    /// where a value could go: lengths alone, then a type. Anything else
    /// after `[` is a literal, whose entries may spread, and which an index
    /// may follow.
    #[test]
    fn parses_types_and_literals() {
        let text = "fn f(a: [4]u8, b: [2][3]i32, c: &[][2]u8) {
        g([4]i32, [2][3]u8, [2]?i32);
        [1, 2];
        [1, (b)..., a...];
        [[1], [x]];
        [3][0];
        [7][0] & x;
        [7][0] * x;
        [];
    }";
        let (tree, errors) = testing::parse_text(text);
        assert!(errors.is_empty(), "{errors:?}");
        let decl = tree.declarations().next().unwrap();
        let ast::Decl::Function(function) = tree.decls[decl] else {
            panic!("not a function")
        };
        let parameters: Vec<String> = (tree.children.lists.items(function.signature.parameters))
            .map(|parameter| shape(&tree, tree.children.params[parameter].ty))
            .collect();
        assert_eq!(parameters, ["[4]u8", "[2][3]i32", "&[][2]u8"]);
        let mut found = Vec::new();
        for id in tree.exprs.ids() {
            match tree.exprs[id] {
                ast::Expr::Type(ty) => found.push(format!("type {}", shape(&tree, ty))),
                ast::Expr::ArrayLiteral(entries) => {
                    let entries: Vec<&str> = (tree.children.lists.items(entries))
                        .map(|entry| match tree.exprs[entry] {
                            ast::Expr::Spread(_) => "spread",
                            ast::Expr::ArrayLiteral(_) => "array",
                            _ => "value",
                        })
                        .collect();
                    found.push(format!("[{}]", entries.join(" ")));
                }
                _ => {}
            }
        }
        assert_eq!(
            found,
            [
                "type [4]i32",
                "type [2][3]u8",
                "type [2]?i32",
                "[value value]",
                "[value spread spread]",
                "[value]",
                "[value]",
                "[array array]",
                "[value]",
                "[value]",
                "[value]",
                "[]"
            ]
        );
    }

    /// A `[]T` alone has no fixed size, and is read whole, so the parser stays
    /// in step and reports the next one too; an element so reported is the
    /// one mistake. A type with entries after it is no literal.
    #[test]
    fn type_errors() {
        for (text, want) in [
            ("fn f(a: [n]i32) {}", &["expected array length"][..]),
            (
                "fn f(a: []i32) {}",
                &["`[]i32` is any number of `i32`s, so it has no fixed size"],
            ),
            (
                "fn f(a: [][]i32) {}",
                &["`[]i32` is any number of `i32`s, so it has no fixed size"],
            ),
            (
                "fn f(a: []i32, b: []u8) {}",
                &[
                    "`[]i32` is any number of `i32`s, so it has no fixed size",
                    "`[]u8` is any number of `u8`s, so it has no fixed size",
                ],
            ),
            (
                "fn f() { g([]i32); }",
                &["`[]i32` is any number of `i32`s, so it has no fixed size"],
            ),
            ("fn f() { [2]i32{1, 2}; }", &["expected `;`, found `{`"]),
        ] {
            assert_eq!(testing::messages(text), want, "{text}");
        }
    }

    /// A missing `,` in a literal is repaired with one error per list; a
    /// `;` in one ends the statement, as in any `[ ]` or `( )` list, so its
    /// `]` is missing.
    #[test]
    fn separators() {
        let text = "fn f() { let v = [1 2]; }";
        let (_, errors) = testing::parse_text(text);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].message, "expected `,`");
        let mut fixed = text.to_string();
        for fix in errors[0].notes[0].fixes().iter().rev() {
            fixed.replace_range(fix.at.span.range(), &fix.new_text);
        }
        assert_eq!(fixed, "fn f() { let v = [1, 2]; }");
        assert_eq!(
            testing::messages("fn f() {\n    let v = [4, 5, 6;\n    return;\n}"),
            ["expected `]`, found `;`"]
        );
    }
}
