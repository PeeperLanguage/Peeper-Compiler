//! Blocks and statements.

use arena::Id;
use arena::List;
use diagnostics::Diagnostic;
use token::TokenKind;
use tree::ast::Block;
use tree::ast::Expr;
use tree::ast::Metadata;
use tree::ast::Stmt;
use tree::operators::BinaryOp;
use tree::operators::Precedence;

use crate::Parser;
use crate::RULES;
use crate::Rules;
use crate::declaration::const_decl;
use crate::declaration::starts_declaration;
use crate::expression::starts_expression;
use crate::starts_statement;

/// Reads the statement the current keyword begins.
pub(crate) type StatementRule = fn(&mut Parser) -> Id<Stmt>;

/// Adds the reader of each statement a keyword begins; any other token
/// begins an expression statement.
pub(crate) const fn statement_rows(rules: &mut Rules) {
    rules.statement(TokenKind::Let, let_statement);
    rules.statement(TokenKind::Const, |p| {
        let decl = const_decl(p, Metadata::NONE);
        let span = p.tree.decls.span(decl);
        p.tree.add(Stmt::Const(decl), span)
    });
    rules.statement(TokenKind::Return, return_statement);
    rules.statement(TokenKind::Panic, panic_statement);
    rules.statement(TokenKind::If, if_statement);
    rules.statement(TokenKind::For, for_statement);
    rules.statement(TokenKind::Break, jump_statement);
    rules.statement(TokenKind::Continue, jump_statement);
    rules.statement(TokenKind::LeftBrace, |p| {
        let block = p.block();
        p.block_statement(block)
    });
    rules.statement(TokenKind::Unsafe, |p| {
        let start = p.next().span.start;
        let statement = p.stmt();
        p.add(start, Stmt::Unsafe(statement))
    });
}

/// Whether `kind` begins a statement other than an expression statement.
pub(crate) fn is_statement_keyword(kind: TokenKind) -> bool {
    RULES.statements[kind as usize].is_some()
}

impl Parser {
    /// Reads a block. A keyword that begins a declaration but not a statement
    /// means its `}` is missing: the block ends there and the declaration is
    /// read next.
    pub(crate) fn block(&mut self) -> Id<Block> {
        let Some(open) = self.expect(TokenKind::LeftBrace) else {
            return self.add(
                self.last_end,
                Block {
                    statements: List::EMPTY,
                },
            );
        };
        let mark = self.list_items.len();
        loop {
            let kind = self.tok().kind;
            if kind == TokenKind::RightBrace
                || kind == TokenKind::Eof
                || starts_declaration(kind) && !is_statement_keyword(kind)
            {
                break;
            }
            if kind == TokenKind::Semicolon {
                // an empty statement: a matter of style, left to a lint
                self.next();
                continue;
            }
            if starts_statement(kind) {
                self.recovering = false;
            }
            let statement = self.stmt();
            self.list_items.push(statement.into());
        }
        let statements = self.finish_list(mark);
        if self.at(TokenKind::RightBrace) {
            self.recovering = false; // the block's own `}`: in step again
        }
        self.close(TokenKind::RightBrace, open);
        self.add(open.span.start, Block { statements })
    }

    /// Reads a statement: one a keyword begins, or an expression statement, or
    /// an assignment `target = value;` or `target op= value;`.
    fn stmt(&mut self) -> Id<Stmt> {
        source::grow_stack(|| {
            if let Some(read) = RULES.statements[self.tok().kind as usize] {
                return read(self);
            }
            let start = self.tok().span.start;
            let target = self.expr(Precedence::Lowest);
            let op = match self.tok().kind {
                TokenKind::Assign => None,
                TokenKind::PlusAssign => Some(BinaryOp::Add),
                TokenKind::MinusAssign => Some(BinaryOp::Subtract),
                TokenKind::AsteriskAssign => Some(BinaryOp::Multiply),
                TokenKind::SlashAssign => Some(BinaryOp::Divide),
                TokenKind::PercentAssign => Some(BinaryOp::Remainder),
                _ => {
                    self.end();
                    return self.add(start, Stmt::Expression(target));
                }
            };
            self.next();
            let value = self.expr(Precedence::Lowest);
            self.end();
            self.add(start, Stmt::Assign { target, op, value })
        })
    }

    /// Makes `block` a statement: a block inside a block, or an `else` block.
    fn block_statement(&mut self, block: Id<Block>) -> Id<Stmt> {
        let span = self.tree.blocks.span(block);
        self.tree.add(Stmt::Block(block), span)
    }

    /// Reads the block of an if, else or for; when it is missing, it reports
    /// "missing <what> body" where the block should start.
    fn body(&mut self, what: &str) -> Option<Id<Block>> {
        if self.at(TokenKind::LeftBrace) {
            return Some(self.block());
        }
        let at = self.here();
        self.fail(
            Diagnostic::new(diagnostics::EXPECTED_TOKEN, format!("missing {what} body")).label(
                &self.tree.file,
                at,
                "expected `{` here",
            ),
        );
        None
    }
}

/// Reads `let mut name: Type = value;`, where `mut`, the type and the value
/// may be left out, or a `let` that takes a value apart into names:
/// `let .{ fields } = value;`, `let [a, b] = value;`, `let (a, b) = value;`.
fn let_statement(p: &mut Parser) -> Id<Stmt> {
    let start = p.next().span.start;
    let pattern = match p.tok().kind {
        TokenKind::Dot | TokenKind::LeftBracket | TokenKind::LeftParen => {
            Some(p.destructure_item())
        }
        _ => None,
    };
    if let Some(pattern) = pattern {
        p.expect(TokenKind::Assign);
        let value = p.expr(Precedence::Lowest);
        p.end();
        return p.add(start, Stmt::Destructure { pattern, value });
    }
    let mutable = p.at(TokenKind::Mut);
    if mutable {
        p.next();
    }
    let (name, ty, value) = p.binding();
    p.add(
        start,
        Stmt::Let {
            mutable,
            name,
            ty,
            value,
        },
    )
}

/// Reads `if condition { } else if ... else { }`. A `=` written for `==` in
/// the condition is read as `==`.
fn if_statement(p: &mut Parser) -> Id<Stmt> {
    source::grow_stack(|| {
        let start = p.next().span.start;
        let mut condition = p.expr(Precedence::Lowest);
        let t = p.tok();
        if t.kind == TokenKind::Assign {
            p.next();
            let fix = p.fix(t.span, "==");
            p.repair(
                Diagnostic::new(
                    diagnostics::EXPECTED_TOKEN,
                    "expected `==` in condition, found `=`",
                )
                .label(&p.tree.file, t.span, "")
                .help("compare with `==`", vec![fix]),
            );
            let right = p.expr(Precedence::Lowest);
            let left_start = p.tree.exprs.span(condition).start;
            condition = p.add(
                left_start,
                Expr::Binary {
                    op: BinaryOp::EqualTo,
                    left: condition,
                    right,
                },
            );
        }
        let then = p.body("if");
        let mut otherwise = None;
        if p.at(TokenKind::Else) {
            p.next();
            otherwise = if p.at(TokenKind::If) {
                Some(if_statement(p))
            } else {
                p.body("else").map(|block| p.block_statement(block))
            };
        }
        p.add(
            start,
            Stmt::If {
                condition,
                then,
                otherwise,
            },
        )
    })
}

/// Reads `for { }`, `for control { }`, `for value in items { }` or `for
/// index, value in items { }`. Whether `control` is a condition or a range
/// to count through is its type's to say, which the checker decides.
fn for_statement(p: &mut Parser) -> Id<Stmt> {
    let start = p.next().span.start;
    let unnamed_index = p.at(TokenKind::Underscore) && p.ahead(1).kind == TokenKind::Comma;
    if unnamed_index
        || p.at(TokenKind::Ident) && matches!(p.ahead(1).kind, TokenKind::In | TokenKind::Comma)
    {
        let mut index = None;
        if unnamed_index {
            p.next(); // `_`
            p.next(); // `,`
        }
        let mut value = p.name();
        if !unnamed_index && p.at(TokenKind::Comma) {
            p.next();
            index = Some(value);
            value = p.name();
        }
        p.expect(TokenKind::In);
        let iterable = p.expr(Precedence::Lowest);
        let body = p.body("for");
        return p.add(
            start,
            Stmt::ForIn {
                index,
                value,
                iterable,
                body,
            },
        );
    }
    let mut control = None;
    if !p.at(TokenKind::LeftBrace) {
        let value = p.expr(Precedence::Lowest);
        if p.at(TokenKind::In) {
            let span = p.tree.exprs.span(value);
            p.fail(
                Diagnostic::new(diagnostics::INVALID_EXPRESSION, "invalid loop variable").label(
                    &p.tree.file,
                    span,
                    "expected an identifier before `in`",
                ),
            );
        }
        control = Some(value);
    }
    let body = p.body("for");
    p.add(start, Stmt::Loop { control, body })
}

/// Reads `break;` or `continue;`. Loop labels are not part of the language; a
/// label is reported and skipped.
fn jump_statement(p: &mut Parser) -> Id<Stmt> {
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
    p.end();
    let node = if keyword.kind == TokenKind::Continue {
        Stmt::Continue
    } else {
        Stmt::Break
    };
    p.add(keyword.span.start, node)
}

/// Reads `return value;`; the value may be left out, so a token that cannot
/// begin one, such as the `}` after a `return` missing its `;`, ends it.
fn return_statement(p: &mut Parser) -> Id<Stmt> {
    let start = p.next().span.start;
    let value = starts_expression(p.tok().kind).then(|| p.expr(Precedence::Lowest));
    p.end();
    p.add(start, Stmt::Return(value))
}

/// Reads `panic message;`.
fn panic_statement(p: &mut Parser) -> Id<Stmt> {
    let start = p.next().span.start;
    let message = p.expr(Precedence::Lowest);
    p.end();
    p.add(start, Stmt::Panic(message))
}

#[cfg(test)]
mod tests {
    use tree::ast::Stmt;

    use crate::testing;
    use crate::tests::dump_of;
    use crate::tests::one_error;

    /// A `return` without a value needs only its `;`: one missing at a line
    /// end is read past with a fix, one missing inside a line is reported.
    #[test]
    fn lone_return() {
        one_error(
            "fn f() {\n    return\n}",
            "expected `;`, found `}`",
            Some("fn f() {\n    return;\n}"),
        );
        one_error("fn f() { return }", "expected `;`, found `}`", None);
    }

    #[test]
    fn parses_statements() {
        let text = "fn f() {
    let mut n: i32 = 0;
    let .{ x, y as z, ... } = point;
    const limit = 10;
    n = n + 1;
    n += 1 * 2;
    if n == 1 { } else if n == 2 { } else { }
    for { break; }
    for n < limit { continue; }
    for item in items { }
    for i, item in items { }
    for n { }
    for v in values { }
    { }
}
";
        let want = "module
  function declaration
    declared name f
    block
      let statement mut
        declared name n
        type name i32
        number literal 0
      destructure statement
        struct pattern
          field pattern
            field name x
          field pattern
            field name y
            declared name z
          rest pattern ...
        name reference point
      const declaration
        declared name limit
        number literal 10
      assign statement
        name reference n
        binary expression +
          name reference n
          number literal 1
      assign statement +
        name reference n
        binary expression *
          number literal 1
          number literal 2
      if statement
        binary expression ==
          name reference n
          number literal 1
        block { }
        if statement
          binary expression ==
            name reference n
            number literal 2
          block { }
          block { }
      loop statement
        block
          break statement break;
      loop statement
        binary expression <
          name reference n
          name reference limit
        block
          continue statement continue;
      for in statement
        declared name item
        name reference items
        block { }
      for in statement
        declared name i
        declared name item
        name reference items
        block { }
      loop statement
        name reference n
        block { }
      for in statement
        declared name v
        name reference values
        block { }
      block { }
";
        assert!(testing::messages(text).is_empty());
        assert_eq!(dump_of(text), want);
    }

    /// `if a = b` is read as the comparison it was meant to be.
    #[test]
    fn assignment_in_condition_is_read_as_equal_to() {
        let (tree, _) = testing::parse_text("fn f() { if a = b {} }");
        let condition = tree
            .stmts
            .ids()
            .find_map(|statement| match tree.stmts[statement] {
                tree::ast::Stmt::If { condition, .. } => Some(condition),
                _ => None,
            })
            .expect("an if statement");
        assert!(matches!(
            tree.exprs[condition],
            tree::ast::Expr::Binary {
                op: tree::operators::BinaryOp::EqualTo,
                ..
            }
        ));
    }

    #[test]
    fn statement_errors() {
        for (text, message, fixed) in [
            (
                "if a = b {}",
                "expected `==` in condition, found `=`",
                Some("if a == b {}"),
            ),
            ("if a", "missing if body", None),
            ("if a {} else", "missing else body", None),
            ("for x in items", "missing for body", None),
            ("for a.b in x {}", "invalid loop variable", None),
            ("break outer;", "labeled break is not supported", None),
            (
                "let .{ a = b } = v;",
                "a destructure field is renamed with `as`",
                Some("let .{ a as b } = v;"),
            ),
            (
                "let .{ ..., a, ... } = v;",
                "one `...` stands for all the parts left out",
                Some("let .{ ..., a,  } = v;"),
            ),
            ("let (1, b) = t;", "`let` only takes values apart", None),
            (
                "let [a, Shape::Dot] = t;",
                "`let` only takes values apart",
                None,
            ),
            (
                "let .{ x as ?y } = t;",
                "`let` only takes values apart",
                None,
            ),
        ] {
            let fixed = fixed.map(|f| format!("fn f() {{ {f} }}"));
            one_error(&format!("fn f() {{ {text} }}"), message, fixed.as_deref());
        }
    }

    /// `unsafe` marks the statement after it, a block or a `let` too, and
    /// before `fn` the function.
    #[test]
    fn parses_unsafe() {
        let text = "unsafe fn f() {
    unsafe let n = p.*;
    unsafe { }
}
fn g() { }
";
        let want = "module
  function declaration unsafe
    declared name f
    block
      unsafe statement
        let statement
          declared name n
          dereference expression
            name reference p
      unsafe statement
        block { }
  function declaration
    declared name g
    block { }
";
        assert_eq!(dump_of(text), want);
        assert_eq!(
            testing::messages("fn f() { unsafe fn g() {} }"),
            ["expected expression, found `fn`"]
        );
    }

    /// `panic` takes one expression and ends with `;`.
    #[test]
    fn panics() {
        let (tree, errors) = testing::parse_text("fn f() { panic \"stop\"; panic (message); }");
        assert!(errors.is_empty(), "{errors:?}");
        let found: Vec<&str> = (tree.stmts.ids())
            .filter_map(|id| match tree.stmts[id] {
                Stmt::Panic(message) => Some(tree.file.slice(tree.exprs.span(message))),
                _ => None,
            })
            .collect();
        assert_eq!(found, ["\"stop\"", "(message)"]);
        assert_eq!(testing::messages("fn f() { panic ; }").len(), 1);
    }
}
