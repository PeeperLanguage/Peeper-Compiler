//! Leaving: the parser reads `return`, `break`, `continue` and `panic`,
//! expressions that leave where they are written; the checker gives each
//! the type `never`.

use arena::Id;
use diagnostics::Diagnostic;
use token::TokenKind;
use tree::ast;
use tree::operators;

use crate::Parser;
use crate::Rules;
use crate::expression;
use crate::expression::PrefixRule;

/// Each keyword that begins a leaving expression, with its reader.
const LEAVING: [(TokenKind, PrefixRule); 4] = [
    (TokenKind::Return, return_value),
    (TokenKind::Panic, panic),
    (TokenKind::Break, jump),
    (TokenKind::Continue, jump),
];

/// Adds the rules that read the leaving expressions to `rules`.
pub(crate) const fn rows(rules: &mut Rules) {
    let mut index = 0;
    while index < LEAVING.len() {
        let (keyword, read) = LEAVING[index];
        rules.prefix(keyword, read);
        index += 1;
    }
}

/// Whether `kind` begins a leaving expression: error recovery resumes at
/// one as at a statement's keyword.
pub(crate) fn is_leaving_keyword(kind: TokenKind) -> bool {
    LEAVING.iter().any(|&(keyword, _)| keyword == kind)
}

/// Reads `return` or `return value`; a token that cannot begin a value,
/// such as the `}` after a `return` missing its `;`, ends it.
fn return_value(p: &mut Parser) -> Id<ast::Expr> {
    let start = p.next().span.start;
    let value =
        expression::starts_expression(p.tok().kind).then(|| p.expr(operators::Precedence::Lowest));
    p.add(start, ast::Expr::Return(value))
}

/// Reads `panic message`.
fn panic(p: &mut Parser) -> Id<ast::Expr> {
    let start = p.next().span.start;
    let message = p.expr(operators::Precedence::Lowest);
    p.add(start, ast::Expr::Panic(message))
}

/// Reads `break` or `continue`; a label after it is read and reported.
fn jump(p: &mut Parser) -> Id<ast::Expr> {
    let keyword = p.next();
    let t = p.tok();
    if t.kind == TokenKind::Ident {
        p.next();
        p.repair(
            Diagnostic::new(
                diagnostics::INVALID_STATEMENT,
                format!("labeled {} is not supported", keyword.kind.text()),
            )
            .label(&p.tree.file, t.span, ""),
        );
    }
    let node = if keyword.kind == TokenKind::Continue {
        ast::Expr::Continue
    } else {
        ast::Expr::Break
    };
    p.add(keyword.span.start, node)
}

#[cfg(test)]
mod tests {
    //! Reading the leaving expressions.

    use crate::testing;
    use tree::ast;

    /// The text of the expressions each statement of the first function
    /// of `text` leaves with, `-` for one that is no leaving expression.
    fn leaving(text: &str) -> Vec<String> {
        let (tree, errors) = testing::parse_text(text);
        assert!(errors.is_empty(), "{errors:?}");
        let text_of = |expr| tree.file.slice(tree.exprs.span(expr)).to_string();
        testing::statements(&tree)
            .into_iter()
            .map(|expr| match tree.exprs[expr] {
                ast::Expr::Return(value) => {
                    format!("return {}", value.map_or_else(String::new, text_of))
                }
                ast::Expr::Panic(message) => format!("panic {}", text_of(message)),
                ast::Expr::Break => "break".to_string(),
                ast::Expr::Continue => "continue".to_string(),
                ast::Expr::OrElse { fallback, .. } => format!("orelse {}", text_of(fallback)),
                _ => "-".to_string(),
            })
            .collect()
    }

    /// Each leaving form is an expression, and `return` and `panic` take
    /// the longest expression after them.
    #[test]
    fn leaving_forms_are_expressions() {
        assert_eq!(
            leaving(
                "fn f() {
    return a orelse b;
    return;
    panic \"stop\";
    panic (message);
    break;
    continue;
    o orelse return 0;
    o orelse { log(); return; };
}"
            ),
            [
                "return a orelse b",
                "return ",
                "panic \"stop\"",
                "panic (message)",
                "break",
                "continue",
                "orelse return 0",
                "orelse { log(); return; }",
            ]
        );
        assert_eq!(testing::messages("fn f() { panic ; }").len(), 1);
    }

    /// A line that starts with a leaving keyword starts a statement, so a
    /// `;` missing before it is added and the line is still read.
    #[test]
    fn leaving_starts_a_line() {
        let text = "fn f() {\n    let a = 1\n    return a;\n}";
        crate::tests::one_error(
            text,
            "expected `;`, found `return`",
            Some("fn f() {\n    let a = 1;\n    return a;\n}"),
        );
        assert!(crate::tests::dump_of(text).contains("return expression"));
    }
}
