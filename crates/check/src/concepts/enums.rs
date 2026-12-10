//! Enums: checking `enum { A, B: Payload }` declarations, case values
//! (`Enum::Case`, `Enum::Case::(payload)`, `Enum::Case::{ fields }`), `is`
//! tests and `match`. The checker gives a `Type::Enum`, an
//! `ExprKind::Variant`, an `ExprKind::IsCase` and an `ExprKind::Part`, and
//! a `match` becomes tests and blocks, so the phases after it know nothing
//! of `match`.

use crate::base::builder;
use arena::Id;
use arena::List;
use diagnostics::Diagnostic;
use ids::ConstArguments;
use ids::DefId;
use model::editor_facts;
use model::layout;
use model::semantic_types;
use model::thir;
use source::Span;
use tree::ast;

use crate::Checker;
use crate::pattern;

/// An enum type at `span` that no declaration names, which no check exists
/// for: an enum is declared.
pub(crate) fn resolve_enum_type(
    checker: &mut Checker<'_, '_>,
    span: Span,
) -> semantic_types::TypeId {
    checker.not_supported(span, "enum types")
}

/// The type the enum declaration `definition`, written `written` with
/// `variants`, declares, laid out for the target. Given an open type, as in
/// its own check, it stays a name: each copy is laid out.
pub(crate) fn declare_enum_type(
    checker: &mut Checker<'_, '_>,
    variants: List<ast::Variant>,
    definition: DefId,
    written: ast::TypeDecl,
) -> semantic_types::TypeId {
    // A table kept from an earlier compile holds it defined (`undefine`).
    let named = checker.declared_name(definition);
    checker.tables.types.undefine(named);
    let tree = &checker.module().ast;
    let name_of = |variant: Id<ast::Variant>| tree.children.variants[variant].name;
    let mut payloads = Vec::with_capacity(variants.len());
    let mut invalid = false;
    for (index, variant) in tree.children.lists.items(variants).enumerate() {
        let ast::Variant { name, payload } = tree.children.variants[variant];
        let member = editor_facts::FactKind::Member {
            owner: definition,
            place: index as u32,
        };
        checker.record(name.span, member);
        let text = name.text(&tree.file);
        // An enum has few cases, so the ones before are searched.
        let mut before = tree.children.lists.items(variants).take(index).map(name_of);
        if let Some(first) = before.find(|first| first.text(&tree.file) == text) {
            let diagnostic = Diagnostic::redeclared(
                checker.current_declaration(),
                text,
                "enum",
                name.span,
                first.span,
            );
            checker.report(diagnostic);
            // No path names the second, so no `match` could cover it.
            invalid = true;
        }
        let Some(payload) = payload else {
            payloads.push(None);
            continue;
        };
        // As a struct's field: one that holds the enum, however deep, is a
        // cycle (`declare_struct_type`).
        let ty = checker.resolve_value_type(payload);
        invalid |= ty == semantic_types::TypeId::INVALID;
        payloads.push(Some(ty));
    }
    if invalid {
        return semantic_types::TypeId::INVALID;
    }
    if checker.tables.types.is_open(named) {
        return named;
    }
    let variants = layout::variants(&checker.tables.types, payloads.into());
    let layout::Representation::Variants { size, .. } = variants else {
        unreachable!("`variants` makes variants")
    };
    let ty = checker.fits_target(named, size, written.name.span);
    if ty != semantic_types::TypeId::INVALID {
        checker.tables.types.define_enum(named, variants);
    }
    ty
}

/// The payload type of each case of the enum type `ty`, in case order, asked
/// for at `span`; `None` for a type that is no enum.
fn payloads_of<'c>(
    checker: &'c mut Checker<'_, '_>,
    ty: semantic_types::TypeId,
    span: Span,
) -> Option<&'c [Option<semantic_types::TypeId>]> {
    match checker.tables.types[ty] {
        semantic_types::Type::Enum { .. } => checker.tables.types.payloads(ty),
        semantic_types::Type::Named {
            definition,
            arguments,
        } if model::program::entry(checker.modules, definition)
            .cases()
            .is_some() =>
        {
            Some(checker.part_types_given(definition, arguments, span))
        }
        _ => None,
    }
}

/// How many cases the enum type `ty` has, asked for at `span`; `None` for a
/// type that is no enum.
pub(crate) fn case_count(
    checker: &mut Checker<'_, '_>,
    ty: semantic_types::TypeId,
    span: Span,
) -> Option<usize> {
    payloads_of(checker, ty, span).map(<[_]>::len)
}

/// An enum case a path names: its enum's type, its place among the enum's
/// cases, and its payload's type, if it has one.
#[derive(Clone, Copy)]
struct Case {
    enum_type: semantic_types::TypeId,
    place: u32,
    payload: Option<semantic_types::TypeId>,
}

/// The case the path `path` names; `None` after reporting one that names no
/// case, or when its enum has an error.
fn case_named(builder: &mut builder::ThirBuilder<'_, '_, '_>, path: Id<ast::Type>) -> Option<Case> {
    let span = builder.checker.module().ast.types.span(path);
    let (symbol, owner) = builder.checker.resolve_value_path(path)?;
    let thir::Symbol::Case { place, .. } = symbol else {
        let text = builder.checker.module().ast.file.slice(span);
        let message = format!("`{text}` is not an enum case");
        builder
            .checker
            .error(diagnostics::INVALID_OPERATION, message, span);
        return None;
    };
    let owner = owner.expect("a case is named through its enum");
    case_of(builder.checker, owner, place, span)
}

/// The case at `place` of the enum `owner`, named at `span`; `None` when the
/// enum has an error, or after reporting a generic enum named without its
/// type arguments (`Maybe::None`), as a type is.
fn case_of(
    checker: &mut Checker<'_, '_>,
    owner: semantic_types::TypeId,
    place: u32,
    span: Span,
) -> Option<Case> {
    if let semantic_types::Type::Named {
        definition,
        arguments: ConstArguments::NONE,
    } = checker.tables.types[owner]
    {
        let name = checker.type_text(owner);
        checker.written_type_arguments(definition, &name, List::EMPTY, span)?;
    }
    let enum_type = checker.value_type_at(owner, span);
    let payload = payloads_of(checker, enum_type, span)?[place as usize];
    Some(Case {
        enum_type,
        place,
        payload,
    })
}

/// The text of the case at `place` of the enum type `ty`: `Shape::Circle`.
pub(crate) fn case_text(
    builder: &builder::ThirBuilder<'_, '_, '_>,
    ty: semantic_types::TypeId,
    place: u32,
) -> String {
    let definition = (builder.checker.tables.types[ty].definition()).expect("an enum is declared");
    let modules = builder.checker.modules;
    let entry = model::program::entry(modules, definition);
    let file = &modules[definition.module.index()].ast.file;
    let cases = entry.cases().expect("an enum has cases");
    let name = cases[place as usize].text(file);
    format!("{}::{name}", builder.checker.type_text(ty))
}

/// A value of the enum `case` belongs to, of that case, with `payload`.
fn variant(case: Case, payload: Option<Id<thir::Expr>>) -> thir::Expr {
    thir::Expr {
        ty: case.enum_type,
        kind: thir::ExprKind::Variant {
            case: case.place,
            payload,
        },
    }
}

/// `Enum::Case`, written at `span`: the case at `place` of the enum `owner`,
/// which has no payload.
pub(crate) fn check_case_value(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    owner: semantic_types::TypeId,
    place: u32,
    span: Span,
) -> thir::Expr {
    let Some(case) = case_of(builder.checker, owner, place, span) else {
        return thir::Expr::INVALID;
    };
    if case.payload.is_some() {
        let text = case_text(builder, case.enum_type, case.place);
        let message = format!("`{text}` takes a payload: write `{text}::(value)`");
        builder
            .checker
            .error(diagnostics::TYPE_MISMATCH, message, span);
        return thir::Expr::INVALID;
    }
    variant(case, None)
}

/// `Enum::Case::(payload)`, written at `span`: the case `path` names, with
/// `payload`.
pub(crate) fn check_variant_literal(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    path: Id<ast::Type>,
    payload: Id<ast::Expr>,
    span: Span,
) -> thir::Expr {
    let case = case_named(builder, path);
    check_payload(builder, case, payload, span)
}

/// `Enum::Case::{ fields }`, written at `span`: the case at `place` of the
/// enum `owner`, named at `written`, with the struct literal `payload`.
pub(crate) fn check_case_payload(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    owner: semantic_types::TypeId,
    place: u32,
    written: Span,
    payload: Id<ast::Expr>,
    span: Span,
) -> thir::Expr {
    let case = case_of(builder.checker, owner, place, written);
    check_payload(builder, case, payload, span)
}

/// The value of `case` (`None` when it was reported) with `payload`,
/// written at `span`.
fn check_payload(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    case: Option<Case>,
    payload: Id<ast::Expr>,
    span: Span,
) -> thir::Expr {
    let Some(case) = case else {
        builder.add_expr(payload, Some(semantic_types::TypeId::INVALID)); // for its own errors
        return thir::Expr::INVALID;
    };
    let Some(payload_type) = case.payload else {
        let text = case_text(builder, case.enum_type, case.place);
        let message = format!("`{text}` has no payload: write `{text}`");
        builder
            .checker
            .error(diagnostics::TYPE_MISMATCH, message, span);
        builder.add_expr(payload, Some(semantic_types::TypeId::INVALID));
        return thir::Expr::INVALID;
    };
    let payload = builder.add_required(payload, payload_type);
    variant(case, Some(payload))
}

/// The enum value `checked` names, as a place a test can read: itself, or
/// what it refers to for a reference to an enum; with its enum type and how
/// it is reached through a reference (`Some(mutable)`), if it is. `None`
/// for a value of no enum, invalid after an error.
fn enum_place(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    checked: Id<thir::Expr>,
) -> Option<(Id<thir::Expr>, semantic_types::TypeId, Option<bool>)> {
    let ty = builder.body.exprs[checked].ty;
    let span = builder.body.exprs.span(checked);
    let (target, through) = match builder.checker.tables.types[ty] {
        semantic_types::Type::Reference { target, mutable } => (target, Some(mutable)),
        _ => (ty, None),
    };
    payloads_of(builder.checker, target, span)?;
    let Some(mutable) = through else {
        return Some((checked, target, None));
    };
    let read = thir::Expr {
        ty: target,
        kind: thir::ExprKind::Dereference(checked),
    };
    Some((builder.body.add(read, span), target, Some(mutable)))
}

/// Reports `case`, written at `span`, unless it is a case of `enum_type`.
fn of_enum(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    case: Case,
    enum_type: semantic_types::TypeId,
    span: Span,
) -> bool {
    if builder.checker.tables.types.same(case.enum_type, enum_type) {
        return true;
    }
    let (text, found) = (
        case_text(builder, case.enum_type, case.place),
        builder.checker.type_text(enum_type),
    );
    let message = format!("`{text}` is not a case of `{found}`");
    builder
        .checker
        .error(diagnostics::TYPE_MISMATCH, message, span);
    false
}

/// `value is Enum::Case`: whether the enum value is of the case, without
/// moving it; through a reference to one, the value it refers to.
pub(crate) fn check_case_test(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<ast::Expr>,
    case: Id<ast::Type>,
) -> thir::Expr {
    let checked = builder.add_expr(value, None);
    let named = case_named(builder, case);
    let Some((place, enum_type, _)) = enum_place(builder, checked) else {
        let ty = builder.body.exprs[checked].ty;
        // An invalid or open one is reported, or each copy decides it.
        if ty != semantic_types::TypeId::INVALID && !builder.checker.tables.types.is_open(ty) {
            let message = format!(
                "`is` takes an enum value, found `{}`",
                builder.checker.type_text(ty)
            );
            let span = builder.body.exprs.span(checked);
            builder
                .checker
                .error(diagnostics::TYPE_MISMATCH, message, span);
        }
        return thir::Expr::INVALID;
    };
    let case_span = builder.checker.module().ast.types.span(case);
    let Some(named) = named.filter(|&named| of_enum(builder, named, enum_type, case_span)) else {
        return thir::Expr::INVALID;
    };
    thir::Expr {
        ty: semantic_types::TypeId::BOOL,
        kind: thir::ExprKind::IsCase {
            value: place,
            case: named.place,
        },
    }
}

/// `Enum::Case`, or `Enum::Case::(inner)`, written as `case` at `span`, of
/// the enum value `value`, a place: whether it is of the case, and, with
/// `inner`, the pattern `inner` of its payload (`pattern::check_pattern`).
pub(crate) fn check_case_pattern(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<thir::Expr>,
    case: Id<ast::Type>,
    inner: Option<Id<ast::Pattern>>,
    binds: pattern::Binds,
    span: Span,
) -> Option<pattern::CheckedPattern> {
    let tree = &builder.checker.module().ast;
    let enum_type = builder.body.exprs[value].ty;
    let named = case_named(builder, case);
    let case_span = tree.types.span(case);
    let Some(named) = named.filter(|&named| of_enum(builder, named, enum_type, case_span)) else {
        if let Some(inner) = inner {
            pattern::declare_unknown_names(builder, inner, binds.visible_from);
        }
        return None;
    };
    let cases = case_count(builder.checker, enum_type, span).unwrap_or(0);
    let inner = match (inner, named.payload) {
        (None, _) => None,
        (Some(inner), Some(payload_type)) => Some((inner, payload_type)),
        (Some(inner), None) => {
            let text = case_text(builder, named.enum_type, named.place);
            let message = format!("`{text}` has no payload to match");
            let inner_span = tree.patterns.span(inner);
            builder
                .checker
                .error(diagnostics::TYPE_MISMATCH, message, inner_span);
            pattern::declare_unknown_names(builder, inner, binds.visible_from);
            return None;
        }
    };
    pattern::check_case(builder, value, named.place, cases, inner, binds, span)
}

#[cfg(test)]
mod tests {
    //! Checking enums, their values, `is` and `match`.

    use crate::testing;

    /// The messages `text` gives, in order.
    fn messages(text: &str) -> Vec<String> {
        let (_, reported) = testing::bodies(text);
        reported
            .into_iter()
            .map(|(_, message, _)| message)
            .collect()
    }

    /// Values, tests and an exhaustive `match` are accepted.
    #[test]
    fn accepted() {
        let text = "enum Shape { Empty, Circle: f64, Square: f64 }
        fn Area(s: Shape) -> f64 {
            match s {
                Shape::Circle::(r) => { return r * r; }
                Shape::Square::(side) => { return side * side; }
                Shape::Empty => { return 0.0; }
            }
        }
        fn f() -> bool {
            let s = Shape::Circle::(2.0);
            return s is Shape::Empty;
        }";
        assert_eq!(messages(text), [] as [&str; 0]);
    }

    /// Each mistake is reported once, where it is written.
    #[test]
    fn errors() {
        let enum_text = "enum E { A, B: i32, A }\nfn f(e: E) { match e { E::A => {} } }";
        assert_eq!(
            messages(enum_text),
            ["`A` is already declared in this enum"]
        );
        let text = "enum E { A, B: i32 }
        enum F { X }
        fn a() { E::B; }
        fn b() { E::A::(1); }
        fn c(e: E) { e is F::X; }
        fn d(e: E) { match e { E::A => { } } }
        fn g(e: E) { match e { E::A => { } _ => { } E::B => { } } }
        fn h(e: E) { match e { E::A => { } E::A => { } _ => { } } }
        fn i(n: i32) { n is E::A; }
        fn j(e: E) { match e { E::A => { } E::Bb => { } } }
        enum Out { One: E, Two }
        fn k(o: Out) { match o { Out::One::(E::A) => { } Out::Two => { } } }
        fn l() { let x = E::B::{ a = 1 }; let y = E::A::{ a = 1 }; }";
        assert_eq!(
            messages(text),
            [
                "`E::B` takes a payload: write `E::B::(value)`",
                "`E::A` has no payload: write `E::A`",
                "`F::X` is not a case of `E`",
                "`match` does not handle `E::B`",
                "this arm never runs: the arms before it match all it matches",
                "this arm never runs: the arms before it match all it matches",
                "`is` takes an enum value, found `i32`",
                "unknown name `Bb` in type `E`",
                "`match` does not handle all of `Out::One`",
                "`i32` is not a struct",
                "`E::A` has no payload: write `E::A`",
            ]
        );
    }
}
