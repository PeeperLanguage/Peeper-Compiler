//! Tuples: the checker's file for `(A, B)`, the tuple literal `(a, b)`, a
//! part `t.0` and the pattern `(a, 1, ...)`, as the parser reads them. The
//! checker gives a `Type::Tuple`, laid out as a struct's record, so the
//! phases after it read a literal as an `ExprKind::RecordLiteral`, a part as
//! an `ExprKind::Field` and a pattern's part as an `ExprKind::Part`, and
//! know nothing of this file.

use crate::Checker;
use crate::base::builder;
use crate::pattern;
use arena::Id;
use arena::List;
use model::editor_facts;
use model::layout;
use model::semantic_types;
use model::thir;
use source::Span;
use tree::ast;

/// `(A, B, ...)`, written at `span`.
pub(crate) fn resolve_tuple_type(
    checker: &mut Checker<'_, '_>,
    parts: List<ast::Type>,
    span: Span,
) -> semantic_types::TypeId {
    let tree = &checker.module().ast;
    let parts = (tree.children.lists.items(parts))
        .map(|part| checker.resolve_value_type(part))
        .collect();
    tuple_type(checker, parts, span)
}

/// The tuple of `parts`, made at `span`: invalid when a part is, or after an
/// error there when it is too big for the target or holds too many
/// references, as a struct's declaration reports.
fn tuple_type(
    checker: &mut Checker<'_, '_>,
    parts: Box<[semantic_types::TypeId]>,
    span: Span,
) -> semantic_types::TypeId {
    if parts.contains(&semantic_types::TypeId::INVALID) {
        return semantic_types::TypeId::INVALID;
    }
    let tuple = (checker.tables.types).intern(semantic_types::Type::Tuple { parts });
    // An open one is laid out in each copy.
    let Some(&layout::Representation::Record { size, holders, .. }) =
        checker.tables.types.representation(tuple)
    else {
        return tuple;
    };
    let ty = checker.fits_target(tuple, size, span);
    if checker.reports_too_many_holders(tuple, holders, span) {
        return semantic_types::TypeId::INVALID;
    }
    ty
}

/// `(a, b, ...)`, written at `span`: a tuple of the values. Given a tuple
/// type of as many parts, each value is checked as its part's type;
/// otherwise each part has its value's own type, as `let` would give it.
pub(crate) fn check_tuple_literal(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    parts: List<ast::Expr>,
    expected: Option<semantic_types::TypeId>,
    span: Span,
) -> thir::Expr {
    let given = match expected.map(|ty| &builder.checker.tables.types[ty]) {
        Some(semantic_types::Type::Tuple { parts: given }) if given.len() == parts.len() => {
            Some(given.clone())
        }
        _ => None,
    };
    let tree = &builder.checker.module().ast;
    let mut values = Vec::with_capacity(parts.len());
    let mut part_types = Vec::with_capacity(parts.len());
    for (place, part) in tree.children.lists.items(parts).enumerate() {
        let value = match &given {
            Some(given) => builder.add_required(part, given[place]),
            None => builder.add_expr(part, None),
        };
        if builder.reports_no_value(value, "hold") {
            part_types.push(semantic_types::TypeId::INVALID);
        } else {
            part_types.push(builder.body.exprs[value].ty);
        }
        let index = place as u32;
        let part_span = builder.body.exprs.span(value);
        let field = builder
            .body
            .add(thir::FieldValue { index, value }, part_span);
        values.push(field.into());
    }
    let ty = tuple_type(builder.checker, part_types.into(), span);
    if ty == semantic_types::TypeId::INVALID {
        return thir::Expr::INVALID;
    }
    thir::Expr {
        ty,
        kind: thir::ExprKind::RecordLiteral(builder.body.children.lists.add(&values)),
    }
}

/// `value.0`, the part of `place`, a tuple, at the place `field` writes as
/// a whole number.
pub(crate) fn check_tuple_part(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    place: Id<thir::Expr>,
    field: ast::Ident,
) -> thir::Expr {
    let ty = builder.body.exprs[place].ty;
    let semantic_types::Type::Tuple { parts } = &builder.checker.tables.types[ty] else {
        unreachable!("only a tuple's part is checked here")
    };
    let text = builder.checker.module().ast.file.slice(field.span);
    // Written as it is counted: `t.01` and `t.0x1` name no part.
    let index = (text.parse::<usize>().ok())
        .filter(|&index| index < parts.len() && index.to_string() == text);
    let Some(index) = index else {
        let last = parts.len() - 1;
        let message = format!("`{}` has no part `{text}`", builder.checker.type_text(ty));
        builder.checker.report(
            diagnostics::Diagnostic::new(diagnostics::UNKNOWN_FIELD, message)
                .label(builder.checker.current_declaration(), field.span, "")
                .help(format!("its parts are `.0` to `.{last}`"), Vec::new()),
        );
        return thir::Expr::INVALID;
    };
    let part_type = parts[index];
    (builder.checker).record(field.span, editor_facts::FactKind::Part(part_type));
    thir::Expr {
        ty: part_type,
        kind: thir::ExprKind::Field {
            value: place,
            index: index as u32,
        },
    }
}

/// `(a, 1, ...)`, the tuple pattern `pattern`, written at `span`, taking
/// apart `value`, a place of a tuple: each part, read as a part of `value`
/// (`ExprKind::Part`), is matched by its own pattern, in order. Without a
/// last `...` it has a pattern for every part; with one, at most as many.
/// It matches every value when each of those patterns does; else some it
/// does not list. `None` after an error, with each name declared.
pub(crate) fn check_tuple_pattern(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<thir::Expr>,
    pattern: Id<ast::Pattern>,
    binds: pattern::Binds,
    span: Span,
) -> Option<pattern::CheckedPattern> {
    let tree = &builder.checker.module().ast;
    let ast::Pattern::Tuple(items) = tree.patterns[pattern] else {
        unreachable!("only a tuple pattern is checked here")
    };
    let ty = builder.body.exprs[value].ty;
    let types = &builder.checker.tables.types;
    let semantic_types::Type::Tuple { parts } = &types[ty] else {
        // An invalid one was reported, and each copy decides an open one.
        if ty != semantic_types::TypeId::INVALID && !types[ty].is_decided_per_copy() {
            let message = format!(
                "`( )` takes apart a tuple, found `{}`",
                builder.checker.type_text(ty)
            );
            builder
                .checker
                .error(diagnostics::TYPE_MISMATCH, message, span);
        }
        pattern::declare_unknown_names(builder, pattern, binds.visible_from);
        return None;
    };
    let parts = parts.clone();
    let items: Vec<Id<ast::Pattern>> = tree.children.lists.items(items).collect();
    let count = Some(parts.len() as u64);
    let Some(named) = pattern::named_parts(builder, &items, ty, count, "parts", span) else {
        pattern::declare_unknown_names(builder, pattern, binds.visible_from);
        return None;
    };
    let mut checked = pattern::CheckedPattern {
        test: None,
        bindings: Vec::new(),
        matches: pattern::Matches::Every,
    };
    let mut failed = false;
    // Each part is checked after an error, for its own errors and names.
    for (place, &item) in items[..named].iter().enumerate() {
        let part = (place as u32, parts[place]);
        failed |= !pattern::check_part(builder, value, part, item, binds, &mut checked);
    }
    (!failed).then_some(checked)
}
