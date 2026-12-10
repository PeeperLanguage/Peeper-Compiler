//! Optionals in the checker: the type `?T`, `value orelse fallback`, and the
//! patterns `none` and `?inner`. A `T` becomes a `?T` where one is expected
//! (`Conversion::ToOptional`), and `none` is one (`check_none`).

use crate::Checker;
use crate::base::builder;
use crate::pattern;
use arena::Id;
use model::semantic_types;
use model::thir;
use source::Span;
use tree::ast;

/// `?value`.
pub(crate) fn resolve_optional_type(
    checker: &mut Checker<'_, '_>,
    value: Id<ast::Type>,
) -> semantic_types::TypeId {
    let value = checker.resolve_value_type(value);
    if value == semantic_types::TypeId::INVALID {
        return value;
    }
    (checker.tables.types).intern(semantic_types::Type::Optional { value })
}

/// `value orelse fallback`: what the optional `value` holds, or
/// else `fallback`, a value of that type or a block that always leaves.
pub(crate) fn check_or_else(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<ast::Expr>,
    fallback: ast::OrElseFallback,
) -> thir::Expr {
    let value = builder.add_expr(value, None);
    let ty = builder.body.exprs[value].ty;
    let held = match builder.checker.tables.types[ty] {
        semantic_types::Type::Optional { value } => value,
        semantic_types::Type::Invalid => semantic_types::TypeId::INVALID,
        _ => {
            let message = format!(
                "`orelse` takes an optional value, found `{}`",
                builder.checker.type_text(ty)
            );
            let value_span = builder.body.exprs.span(value);
            builder
                .checker
                .error(diagnostics::TYPE_MISMATCH, message, value_span);
            semantic_types::TypeId::INVALID
        }
    };
    let fallback = match fallback {
        ast::OrElseFallback::Value(fallback) => builder.add_required(fallback, held),
        ast::OrElseFallback::Block(block) => {
            let block = builder.check_block(block);
            let block_span = builder.body.blocks.span(block);
            if !builder.block_leaves(block) {
                let message = "an `orelse` block must leave: end it with `return`, `break`, `continue` or `panic`";
                builder
                    .checker
                    .error(diagnostics::TYPE_MISMATCH, message, block_span);
            }
            let block = thir::Expr {
                ty: semantic_types::TypeId::VOID,
                kind: thir::ExprKind::Block(block),
            };
            builder.body.add(block, block_span)
        }
    };
    if held == semantic_types::TypeId::INVALID {
        return thir::Expr::INVALID;
    }
    thir::Expr {
        ty: held,
        kind: thir::ExprKind::OrElse { value, fallback },
    }
}

/// How many cases an optional has: `none`, then one holding a value.
pub(crate) const CASES: usize = 2;

/// The case at `place` of an optional, as a message writes it.
pub(crate) fn case_text(place: u32) -> &'static str {
    if place == 0 { "none" } else { "?_" }
}

/// `none`, or `?inner` when `inner` is given, written at `span`, of
/// `value`, a place: whether the optional holds nothing, or holds a value
/// `inner` matches.
pub(crate) fn check_optional_pattern(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<thir::Expr>,
    inner: Option<Id<ast::Pattern>>,
    binds: pattern::Binds,
    span: Span,
) -> Option<pattern::CheckedPattern> {
    let ty = builder.body.exprs[value].ty;
    let semantic_types::Type::Optional { value: held } = builder.checker.tables.types[ty] else {
        if let Some(inner) = inner {
            pattern::declare_unknown_names(builder, inner, binds.visible_from);
        }
        if ty != semantic_types::TypeId::INVALID {
            let message = format!(
                "`none` and `?pattern` match an optional value, found `{}`",
                builder.checker.type_text(ty)
            );
            builder
                .checker
                .error(diagnostics::TYPE_MISMATCH, message, span);
        }
        return None;
    };
    let place = u32::from(inner.is_some());
    let inner = inner.map(|inner| (inner, held));
    pattern::check_case(builder, value, place, CASES, inner, binds, span)
}

#[cfg(test)]
mod tests {
    //! Checking optionals: their values, `orelse` and their patterns.

    use crate::testing;

    /// The messages `text` gives, with the text each is reported at.
    fn reported(text: &str) -> Vec<(String, String)> {
        let (_, reported) = testing::bodies(text);
        (reported.into_iter())
            .map(|(_, message, at)| (message, at))
            .collect()
    }

    /// A `T`, `none` and an `orelse` of the right types give no error.
    #[test]
    fn accepted() {
        let text = "fn f(a: ?i32) -> ?i32 { return a; }\n\
                    fn g() -> i32 { let a: ?i32 = 5; let b: ?i32 = none; return (f(a) orelse 1) + (b orelse { return 0; }); }";
        assert_eq!(reported(text), []);
    }

    /// `orelse` on what is no optional, a fallback of another type, and a
    /// block that does not leave are each reported where they are written.
    #[test]
    fn or_else_errors() {
        let text = "fn f(a: ?i32, b: i32) {\n\
                    let x = b orelse 1;\n\
                    let y = a orelse true;\n\
                    let z = a orelse { };\n\
                    }";
        let found = reported(text);
        let messages: Vec<&str> = found.iter().map(|(message, _)| message.as_str()).collect();
        assert_eq!(
            messages,
            [
                "`orelse` takes an optional value, found `i32`",
                "mismatched types: expected `i32`, found `bool`",
                "an `orelse` block must leave: end it with `return`, `break`, `continue` or `panic`",
            ]
        );
    }

    /// `none` and `?p` are matched only against an optional, and every
    /// optional `match` handles both.
    #[test]
    fn pattern_errors() {
        let text = "enum W { Num: i32, Empty }\n\
                    fn f(a: ?i32, b: W) {\n\
                    match b { W::Num::(none) => {} _ => {} }\n\
                    match a { ?n => {} }\n\
                    }";
        let found = reported(text);
        let messages: Vec<&str> = found.iter().map(|(message, _)| message.as_str()).collect();
        assert_eq!(
            messages,
            [
                "`none` and `?pattern` match an optional value, found `i32`",
                "`match` does not handle `none`",
            ]
        );
    }
}
