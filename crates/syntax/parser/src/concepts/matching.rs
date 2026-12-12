//! `match`: a subject and its arms, each a pattern, `=>` and a block. The
//! patterns are read by the parser's `pattern`.

use std::num;
use tree::ast;
use tree::operators;

use arena::Id;
use arena::List;
use diagnostics::Diagnostic;
use token::TokenKind;

use crate::Parser;
use crate::Rules;
use crate::pattern;

/// Adds the rule that reads `match` to `rules`.
pub(crate) const fn rows(rules: &mut Rules) {
    rules.statement(TokenKind::Match, match_statement);
}

/// Reads `match subject { arms }`. An arm is `_ => { }`, `Enum::Case => { }`,
/// `Enum::Case::(pattern) => { }`, `Enum::Case::{ fields } => { }`,
/// `none => { }` or `?pattern => { }`; arms are not separated by commas.
fn match_statement(p: &mut Parser) -> Id<ast::Stmt> {
    let start = p.next().span.start;
    let subject = p.expr(operators::Precedence::Lowest);
    let mut arms = List::EMPTY;
    if let Some(open) = p.expect(TokenKind::LeftBrace) {
        let mut read: Vec<num::NonZeroU32> = Vec::new();
        // Every arm begins with a token that starts a pattern, which the
        // pattern reads, so the loop always moves on.
        while pattern::starts_pattern(p.tok().kind) {
            let arm_start = p.tok().span.start;
            let (pattern, body) = match_arm(p);
            read.push(p.add(arm_start, ast::MatchArm { pattern, body }).into());
            let t = p.tok();
            if t.kind == TokenKind::Comma {
                p.next();
                let fix = p.fix(t.span, "");
                p.repair(
                    Diagnostic::new(diagnostics::EXPECTED_TOKEN, "match arms do not use commas")
                        .label(&p.tree.file, t.span, "")
                        .help("remove this comma", vec![fix]),
                );
            }
        }
        arms = p.tree.children.lists.add(&read);
        p.close(TokenKind::RightBrace, open);
    }
    p.add(start, ast::Stmt::Match { subject, arms })
}

/// Reads one arm's pattern, its `=>` and its block. A missing `=>` before
/// the block is read as if it were there.
fn match_arm(p: &mut Parser) -> (Id<ast::Pattern>, Id<ast::Block>) {
    let pattern = p.pattern();
    if p.at(TokenKind::LeftBrace) {
        let at = p.here();
        let fix = p.fix(at, " =>");
        p.repair(
            Diagnostic::new(
                diagnostics::EXPECTED_TOKEN,
                "expected `=>` after match case",
            )
            .label(&p.tree.file, at, "")
            .help("add missing `=>`", vec![fix]),
        );
    } else if p.expect(TokenKind::FatArrow).is_none() {
        p.sync();
    }
    (pattern, p.block())
}

#[cfg(test)]
mod tests {
    //! Reading `match`, and its errors.

    use crate::testing;
    use arena::Id;
    use tree::ast;

    /// The pattern `pattern` as written, a case's payload pattern in
    /// parentheses.
    fn shape(tree: &ast::Tree, pattern: Id<ast::Pattern>) -> String {
        match tree.patterns[pattern] {
            ast::Pattern::Path { path, inner } => {
                let path = tree.file.slice(tree.types.span(path));
                match inner {
                    Some(inner) => format!("{path}({})", shape(tree, inner)),
                    None => path.to_string(),
                }
            }
            ast::Pattern::Wildcard => "_".to_string(),
            ast::Pattern::None => "none".to_string(),
            ast::Pattern::Present(inner) => format!("?{}", shape(tree, inner)),
            ast::Pattern::Binding => {
                format!("bind {}", tree.file.slice(tree.patterns.span(pattern)))
            }
            ast::Pattern::Struct(fields) => format!("struct of {}", fields.len()),
            ast::Pattern::Array(elements) => format!("array of {}", elements.len()),
            ast::Pattern::Value(value) => {
                format!("value {}", tree.file.slice(tree.exprs.span(value)))
            }
            other => panic!("not a match pattern: {other:?}"),
        }
    }

    /// An arm and a payload take the same patterns: `_`, a name, a literal,
    /// a struct pattern, `none`, `?pattern` and a path, a case perhaps with
    /// the pattern of its payload. `??` is two `?`.
    #[test]
    fn parses_matches() {
        let (tree, errors) = testing::parse_text(
            "fn f() {
            match shape {
                Shape::Dot => { }
                Shape::Line::{ end } => { }
                Shape::Maybe::(none) => { }
                Shape::Wrap::(Inner::Leaf::(value)) => { }
                Shape::Any::(_) => { }
                Shape::Pair::(.{ first, ... }) => { }
                Result::<i32>::Ok => { }
                Shape::Some::(?x) => { }
                none => { }
                ?.{ x } => { }
                ??_ => { }
                ?Inner::Leaf => { }
                1 => { }
                -2 => { }
                'a' => { }
                \"text\" => { }
                true => { }
                Shape::Size::(3) => { }
                .{ x, ... } => { }
                n => { }
                _ => { }
            }
        }",
        );
        assert!(errors.is_empty(), "{errors:?}");
        let arms = (tree.stmts.ids())
            .find_map(|id| match tree.stmts[id] {
                ast::Stmt::Match { arms, .. } => Some(arms),
                _ => None,
            })
            .unwrap();
        let found: Vec<String> = (tree.children.lists.items(arms))
            .map(|arm| shape(&tree, tree.children.match_arms[arm].pattern))
            .collect();
        assert_eq!(
            found,
            [
                "Shape::Dot",
                "Shape::Line(struct of 1)",
                "Shape::Maybe(none)",
                "Shape::Wrap(Inner::Leaf(bind value))",
                "Shape::Any(_)",
                "Shape::Pair(struct of 2)",
                "Result::<i32>::Ok",
                "Shape::Some(?bind x)",
                "none",
                "?struct of 1",
                "??_",
                "?Inner::Leaf",
                "value 1",
                "value -2",
                "value 'a'",
                "value \"text\"",
                "value true",
                "Shape::Size(value 3)",
                "struct of 2",
                "bind n",
                "_"
            ]
        );
    }

    /// Each mistake is one error. A name is no mistake here: whether it
    /// names a `const`, the checker finds.
    #[test]
    fn errors() {
        assert!(testing::messages("fn f() { match x { a => {} } }").is_empty());
        for (text, message) in [
            ("match x { A::B {} }", "expected `=>` after match case"),
            (
                "match x { A::B => {}, _ => {} }",
                "match arms do not use commas",
            ),
            ("match x { A::B::() => {} }", "expected a pattern"),
        ] {
            assert_eq!(
                testing::messages(&format!("fn f() {{ {text} }}")),
                [message],
                "{text}"
            );
        }
    }

    /// Broken input still gives a tree, and nesting far deeper than the
    /// thread's stack would hold still parses.
    #[test]
    fn broken_and_deep_input() {
        for text in [
            "fn f() { match }",
            "fn f() { match x { }",
            "fn f() { match x { let } }",
        ] {
            let (tree, errors) = testing::parse_text(text);
            assert_eq!(tree.top_level.len(), 1, "{text}");
            assert!(!errors.is_empty(), "{text}");
        }
        let deep = format!(
            "fn f() {{ match x {{ {}c{} => {{}} }} }}",
            "A::B::(".repeat(100_000),
            ")".repeat(100_000)
        );
        assert_eq!(testing::parse_text(&deep).0.top_level.len(), 1);
        let deep = format!(
            "fn f() {{ match x {{ {}c => {{}} }} }}",
            "?".repeat(100_000)
        );
        assert_eq!(testing::parse_text(&deep).0.top_level.len(), 1);
    }
}
