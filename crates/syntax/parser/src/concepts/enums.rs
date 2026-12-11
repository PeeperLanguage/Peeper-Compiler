//! Enums: the type `enum { A, B: Payload }` and its declaration, a value
//! given to a path (`Enum::Case::(payload)`) and a case test
//! (`x is Enum::Case`). What a path names, the checker finds.

use crate::declaration;
use crate::expression;
use crate::is_name;
use tree::ast;
use tree::operators;

use arena::Id;
use token::TokenKind;

use crate::Parser;
use crate::Rules;

/// Adds the rules that read enum types and declarations, values given to a
/// path and `is` tests to `rules`.
pub(crate) const fn rows(rules: &mut Rules) {
    rules.declaration(TokenKind::Enum, declaration::type_decl);
    rules.type_start(TokenKind::Enum, enum_type);
    rules.after_path(TokenKind::ColonColon, TokenKind::LeftParen, path_value);
    rules.infix(TokenKind::Is, operators::Precedence::Equality, case_test);
}

/// Reads `{ Name, Name: Payload, ... }`, the variants of an enum type that
/// starts at `start`.
fn enum_type(p: &mut Parser, start: u32) -> Id<ast::Type> {
    let variants = p.delimited(
        TokenKind::LeftBrace,
        TokenKind::RightBrace,
        true,
        is_name,
        |p| {
            let start = p.tok().span.start;
            let name = p.name();
            let payload = p.at(TokenKind::Colon).then(|| {
                p.next();
                p.type_expr()
            });
            p.add(start, ast::Variant { name, payload })
        },
    );
    p.add(start, ast::Type::Enum { variants })
}

/// Reads `::(value)` or `::(a, b, ...)`, a tuple, after `path`; what the
/// path names, an enum case, the checker finds.
fn path_value(p: &mut Parser, path: Id<ast::Type>) -> Id<ast::Expr> {
    p.next(); // `::`
    let value = p.parenthesized(
        expression::starts_expression,
        |p| p.expr(operators::Precedence::Lowest),
        ast::Expr::Tuple,
    );
    let start = p.tree.types.span(path).start;
    p.add(start, ast::Expr::PathValue { path, value })
}

/// Reads `is Enum::Case` after `value`; the case is a path written as in an
/// expression (`Result::<i32>::Ok`).
fn case_test(p: &mut Parser, value: Id<ast::Expr>) -> Id<ast::Expr> {
    p.next();
    let case = p.expression_path();
    p.add(p.start_of(value), ast::Expr::CaseTest { value, case })
}

#[cfg(test)]
mod tests {
    //! Reading enums, `is` and values given to a path, and their errors.

    use crate::testing;
    use tree::ast;

    /// An enum's variants are names, each perhaps with a payload type; a
    /// trailing or doubled comma is style.
    #[test]
    fn parses_declarations() {
        let (tree, errors) =
            testing::parse_text("enum Status { Ready, Waiting: Pair<i32>,, Done, }");
        assert!(errors.is_empty(), "{errors:?}");
        let decl = tree.declarations().next().unwrap();
        let ast::Decl::Type(declared) = tree.decls[decl] else {
            panic!("not a type declaration")
        };
        let ast::Type::Enum { variants } = tree.types[declared.ty] else {
            panic!("not an enum")
        };
        let found: Vec<(&str, Option<&str>)> = (tree.children.lists.items(variants))
            .map(|variant| {
                let variant = tree.children.variants[variant];
                let payload = variant
                    .payload
                    .map(|ty| tree.file.slice(tree.types.span(ty)));
                (tree.file.slice(variant.name.span), payload)
            })
            .collect();
        assert_eq!(
            found,
            [
                ("Ready", None),
                ("Waiting", Some("Pair<i32>")),
                ("Done", None)
            ]
        );
        assert_eq!(testing::messages("enum E { A B }").len(), 1);
        assert_eq!(testing::messages("enum E { A: }").len(), 1);
    }

    /// A path value takes the whole expression in its parentheses, and a
    /// case test binds as `==` does.
    #[test]
    fn parses_expressions() {
        let (tree, errors) =
            testing::parse_text("fn f() { Shape::Line::(1 + 2); a is E::B && c; }");
        assert!(errors.is_empty(), "{errors:?}");
        let found = testing::statements(&tree);
        let text = |span| tree.file.slice(span);
        let ast::Expr::PathValue { path, value } = tree.exprs[found[0]] else {
            panic!("not a path value: {:?}", tree.exprs[found[0]])
        };
        assert_eq!(text(tree.types.span(path)), "Shape::Line");
        assert_eq!(text(tree.exprs.span(value)), "1 + 2");
        let ast::Expr::Binary { left, .. } = tree.exprs[found[1]] else {
            panic!("not a binary operation: {:?}", tree.exprs[found[1]])
        };
        let ast::Expr::CaseTest { value, case } = tree.exprs[left] else {
            panic!("not a case test: {:?}", tree.exprs[left])
        };
        assert_eq!(text(tree.exprs.span(value)), "a");
        assert_eq!(text(tree.types.span(case)), "E::B");
    }

    /// Each mistake is one error. A path of one name is no mistake here:
    /// whether it names a case, the checker finds.
    #[test]
    fn errors() {
        for text in ["a is b;", "a::(1);"] {
            assert!(testing::messages(&format!("fn f() {{ {text} }}")).is_empty());
        }
    }

    /// Broken input still gives a tree.
    #[test]
    fn broken_input() {
        let (tree, errors) = testing::parse_text("fn f() { A::B::( ; }");
        assert_eq!(tree.top_level.len(), 1);
        assert!(!errors.is_empty());
    }
}
