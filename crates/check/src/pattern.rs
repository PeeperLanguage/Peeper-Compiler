//! Patterns: what a pattern tests of a value of any type, the name it gives,
//! and what it matches, for a `match` to cover. Each kind of pattern that
//! tests a value belongs to its concept: `Case::(inner)` to enums.

use arena::Id;
use model::semantic_types;
use model::thir;
use source::Span;
use tree::ast;

use crate::base::builder;
use crate::concepts::enums;

/// What a pattern matches of its value: every value, or one case of an enum
/// with `cases` cases, and what the inner pattern matches of its payload.
pub(crate) enum Matches {
    Every,
    Case {
        place: u32,
        cases: usize,
        payload: Box<Matches>,
    },
}

/// A pattern checked against a value: its test, `None` when it matches every
/// value; the statement that sets the name it gives, if it gives one; and
/// what it matches.
pub(crate) struct CheckedPattern {
    pub(crate) test: Option<Id<thir::Expr>>,
    pub(crate) binding: Option<Id<thir::Stmt>>,
    pub(crate) matches: Matches,
}

/// The pattern `pattern` of the value `value`, a place; each name it gives
/// takes the value itself, moved or copied as `let` would, or, with `lends`
/// `Some(mutable)`, a reference into it. `None` after an error, with each
/// name it gives declared of no known type.
pub(crate) fn check_pattern(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<thir::Expr>,
    pattern: Id<ast::Pattern>,
    lends: Option<bool>,
) -> Option<CheckedPattern> {
    let tree = &builder.checker.module().ast;
    let span = tree.patterns.span(pattern);
    let every = |binding| CheckedPattern {
        test: None,
        binding,
        matches: Matches::Every,
    };
    match tree.patterns[pattern] {
        ast::Pattern::Wildcard => Some(every(None)),
        ast::Pattern::Binding => Some(every(Some(bind(builder, value, lends, span)))),
        ast::Pattern::Path { path, inner } => {
            enums::check_case_pattern(builder, value, path, inner, lends, span)
        }
        ast::Pattern::Struct(_) => {
            builder.checker.not_supported(span, "struct patterns");
            declare_unknown_names(builder, pattern);
            None
        }
        ast::Pattern::None => {
            builder.checker.not_supported(span, "`none` patterns");
            None
        }
        // A field and a rest are read only in a struct pattern; an invalid
        // one is reported.
        ast::Pattern::Field { .. } | ast::Pattern::Rest | ast::Pattern::Invalid => None,
    }
}

/// The statement that declares the name written at `span` in the current
/// block and sets it to `value`, or to a reference into it when `lends`.
fn bind(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<thir::Expr>,
    lends: Option<bool>,
    span: Span,
) -> Id<thir::Stmt> {
    let value = match lends {
        None => value,
        Some(mutable) => {
            let target = builder.body.exprs[value].ty;
            let ty = (builder.checker.tables.types)
                .intern(semantic_types::Type::Reference { mutable, target });
            let borrow = thir::Expr {
                ty,
                kind: thir::ExprKind::Borrow(value),
            };
            builder.body.add(borrow, span)
        }
    };
    let ty = builder.body.exprs[value].ty;
    let variable = builder.declare_block_variable(ty, ast::Ident { span });
    builder.body.add(
        thir::Stmt::Let {
            variable,
            value: Some(value),
        },
        span,
    )
}

/// Declares, in the current block, each name `pattern` gives, of no known
/// type, so their uses report nothing more after an error.
pub(crate) fn declare_unknown_names(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    pattern: Id<ast::Pattern>,
) {
    let tree = &builder.checker.module().ast;
    let unknown = semantic_types::TypeId::INVALID;
    match tree.patterns[pattern] {
        ast::Pattern::Binding => {
            let span = tree.patterns.span(pattern);
            builder.declare_block_variable(unknown, ast::Ident { span });
        }
        ast::Pattern::Path {
            inner: Some(inner), ..
        } => declare_unknown_names(builder, inner),
        ast::Pattern::Struct(fields) => {
            for field in tree.children.lists.items(fields) {
                if let ast::Pattern::Field { field, binding } = tree.patterns[field] {
                    builder.declare_block_variable(unknown, binding.unwrap_or(field));
                }
            }
        }
        ast::Pattern::Wildcard
        | ast::Pattern::None
        | ast::Pattern::Path { inner: None, .. }
        | ast::Pattern::Field { .. }
        | ast::Pattern::Rest
        | ast::Pattern::Invalid => {}
    }
}
