//! Optionals in the checker: the type `?T`, `value orelse fallback`, and the
//! patterns `none` and `?inner`. A `T` becomes a `?T` where one is expected
//! (`Conversion::ToOptional`), and `none` is one (`check_none`).

use crate::Checker;
use crate::base::builder;
use crate::destructure;
use crate::pattern;
use arena::Id;
use model::layout;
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

/// `value orelse fallback`: what the optional `value` holds, or else
/// `fallback`, a value of that type or a block that always leaves. The
/// optional is read as a pattern reads it, with the case test and payload
/// read of `?held`, kept in an unnamed variable so it is computed once.
/// Reached through a reference, `&maybe orelse ...`, it stays where it is
/// and the result is a reference to what it holds.
pub(crate) fn check_or_else(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<ast::Expr>,
    fallback: ast::OrElseFallback,
) -> thir::Expr {
    let value = builder.add_expr(value, None);
    let span = builder.body.exprs.span(value);
    let ty = builder.body.exprs[value].ty;
    let (optional, through) = destructure::reached(&builder.checker.tables.types, ty);
    let held = match builder.checker.tables.types[optional] {
        semantic_types::Type::Optional { value } => value,
        semantic_types::Type::Invalid => semantic_types::TypeId::INVALID,
        _ => {
            let message = format!(
                "`orelse` takes an optional value, found `{}`",
                builder.checker.type_text(ty)
            );
            builder
                .checker
                .error(diagnostics::TYPE_MISMATCH, message, span);
            semantic_types::TypeId::INVALID
        }
    };
    let result = match through {
        Some(mutable) if held != semantic_types::TypeId::INVALID => (builder.checker.tables.types)
            .intern(semantic_types::Type::Reference {
                mutable,
                target: held,
            }),
        _ => held,
    };
    let fallback = match fallback {
        ast::OrElseFallback::Value(fallback) => builder.add_required(fallback, result),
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
    let (holds, value) = read_held(builder, value, through, optional, held, result);
    thir::Expr {
        ty: result,
        kind: thir::ExprKind::OrElse {
            holds,
            value,
            fallback,
        },
    }
}

/// The test of whether `value` holds a value, and the read of what it
/// holds: `value` is the `optional`, or a reference to it when reached
/// `through` one; what it holds is a `held`, and the read a `result`, a
/// reference into it when reached through one. Both read one unnamed
/// variable, which the test sets, so `value` is computed once.
fn read_held(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<thir::Expr>,
    through: Option<bool>,
    optional: semantic_types::TypeId,
    held: semantic_types::TypeId,
    result: semantic_types::TypeId,
) -> (Id<thir::Expr>, Id<thir::Expr>) {
    let span = builder.body.exprs.span(value);
    let ty = builder.body.exprs[value].ty;
    // A `&mut` in a variable is lent again, not moved into the unnamed one.
    builder.reborrow_in_place(value);
    let variable = builder.add_hidden_variable(ty, false, span);
    let stored = thir::Expr {
        ty,
        kind: thir::ExprKind::Temporary {
            variable,
            value,
            kept_by: None,
        },
    };
    let stored = builder.body.add(stored, span);
    let read_again = thir::Expr {
        ty,
        kind: thir::ExprKind::Variable(variable),
    };
    let read_again = builder.body.add(read_again, span);
    // The optional itself: behind the reference when reached through one.
    let mut optional_at = |held_by: Id<thir::Expr>| {
        if through.is_none() {
            return held_by;
        }
        let target = thir::Expr {
            ty: optional,
            kind: thir::ExprKind::Dereference(held_by),
        };
        builder.body.add(target, span)
    };
    let (tested, read) = (optional_at(stored), optional_at(read_again));
    let holds = thir::Expr {
        ty: semantic_types::TypeId::BOOL,
        kind: thir::ExprKind::IsCase {
            value: tested,
            case: layout::OPTIONAL_HOLDS,
        },
    };
    let holds = builder.body.add(holds, span);
    let payload = thir::Expr {
        ty: held,
        kind: thir::ExprKind::Part {
            value: read,
            place: u64::from(layout::OPTIONAL_HOLDS),
        },
    };
    let mut value = builder.body.add(payload, span);
    if through.is_some() {
        let lent = thir::Expr {
            ty: result,
            kind: thir::ExprKind::Borrow(value),
        };
        value = builder.body.add(lent, span);
    }
    (holds, value)
}

/// `none`, or `?inner` when `inner` is given, written at `span`, of
/// `value`, a place: whether the optional holds nothing, or holds a value
/// `inner` matches. Of a value of another type, `none` is the value `none`
/// of that type, as `==` compares it, such as a raw pointer's null.
pub(crate) fn check_optional_pattern(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<thir::Expr>,
    inner: Option<Id<ast::Pattern>>,
    binds: destructure::Binds,
    span: Span,
) -> Option<pattern::CheckedPattern> {
    let ty = builder.body.exprs[value].ty;
    let semantic_types::Type::Optional { value: held } = builder.checker.tables.types[ty] else {
        let Some(inner) = inner else {
            let none = builder.check_none(span, Some(ty));
            return pattern::check_value(builder, value, none, span);
        };
        pattern::declare_unknown_arm_names(builder, inner, binds.visible_from);
        if ty != semantic_types::TypeId::INVALID {
            let message = format!(
                "`?pattern` matches an optional value, found `{}`",
                builder.checker.type_text(ty)
            );
            builder
                .checker
                .error(diagnostics::TYPE_MISMATCH, message, span);
        }
        return None;
    };
    let place = match inner {
        Some(_) => layout::OPTIONAL_HOLDS,
        None => layout::OPTIONAL_NONE,
    };
    let inner = inner.map(|inner| (inner, held));
    let types = &builder.checker.tables.types;
    let cases = types
        .builtin_cases(ty)
        .expect("an optional has cases")
        .len();
    pattern::check_case(builder, value, place, cases, inner, binds, span)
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

    /// `?p` matches only an optional; `none` against another type is that
    /// type's `none`, which an `i32` has not. Every optional `match` handles
    /// both cases.
    #[test]
    fn pattern_errors() {
        let text = "enum W { Num: i32, Empty }\n\
                    fn f(a: ?i32, b: W) {\n\
                    match b { W::Num::(?n) => {} _ => {} }\n\
                    match b { W::Num::(none) => {} _ => {} }\n\
                    match a { ?n => {} }\n\
                    }";
        let found = reported(text);
        let messages: Vec<&str> = found.iter().map(|(message, _)| message.as_str()).collect();
        assert_eq!(
            messages,
            [
                "`?pattern` matches an optional value, found `i32`",
                "mismatched types: expected `i32`, found `none`",
                "`match` does not handle `none`",
            ]
        );
    }
}
