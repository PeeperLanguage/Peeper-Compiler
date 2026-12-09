//! Enums: checking `enum { A, B: Payload }` declarations, case values
//! (`Enum::Case`, `Enum::Case::(payload)`, `Enum::Case::{ fields }`), `is`
//! tests and `match`. The checker gives a `Type::Enum`, an
//! `ExprKind::Variant`, an `ExprKind::IsCase` and an `ExprKind::Payload`, and
//! a `match` becomes tests and blocks, so the phases after it know nothing
//! of `match`.

use crate::base::builder;
use arena::Id;
use arena::List;
use diagnostics::Diagnostic;
use ids::DefId;
use model::editor_facts;
use model::layout;
use model::semantic_types;
use model::thir;
use source::Span;
use std::num;
use tree::ast;
use tree::operators;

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
        // shortcut: a payload holds no loan, as the loan check knows each
        // holder by its place and cases share theirs; lift this when the
        // loan check reads which case a value is.
        if checker.tables.types.holds_loans(ty).is_some() {
            let span = tree.types.span(payload);
            checker.not_supported(span, "enum payloads that hold references");
            invalid = true;
        }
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
fn payloads_of(
    checker: &mut Checker<'_, '_>,
    ty: semantic_types::TypeId,
    span: Span,
) -> Option<Box<[Option<semantic_types::TypeId>]>> {
    match checker.tables.types[ty] {
        semantic_types::Type::Enum { .. } => checker.tables.types.payloads(ty).map(Box::from),
        semantic_types::Type::Named {
            definition,
            arguments,
        } if model::program::entry(checker.modules, definition)
            .cases()
            .is_some() =>
        {
            Some(checker.part_types_given(definition, arguments, span).into())
        }
        _ => None,
    }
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
/// enum has an error.
fn case_of(
    checker: &mut Checker<'_, '_>,
    owner: semantic_types::TypeId,
    place: u32,
    span: Span,
) -> Option<Case> {
    let enum_type = checker.value_type_at(owner, span);
    let payloads = payloads_of(checker, enum_type, span)?;
    Some(Case {
        enum_type,
        place,
        payload: payloads[place as usize],
    })
}

/// The text of the case at `place` of the enum type `ty`: `Shape::Circle`.
fn case_text(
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

/// Reports that `value`, written at `span`, is no enum value, unless its
/// type, `ty`, is invalid or each copy decides it.
fn report_not_enum(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    ty: semantic_types::TypeId,
    what: &str,
    span: Span,
) {
    let types = &builder.checker.tables.types;
    if ty == semantic_types::TypeId::INVALID || types.is_open(ty) {
        return;
    }
    let message = format!(
        "{what} takes an enum value, found `{}`",
        builder.checker.type_text(ty)
    );
    builder
        .checker
        .error(diagnostics::TYPE_MISMATCH, message, span);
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
        report_not_enum(builder, ty, "`is`", builder.body.exprs.span(checked));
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

/// What the arms of a `match` so far match of the values of one enum.
#[derive(Clone)]
enum Matched {
    Nothing,
    /// Some of its values: what each case's arms match of its payload, an
    /// enum's, in case order.
    Cases(Vec<Matched>),
    All,
}

impl Matched {
    /// Marks matched the values a pattern `matches`. Gives whether any was
    /// not matched before.
    fn cover(&mut self, matches: &pattern::Matches) -> bool {
        let pattern::Matches::Case {
            place,
            cases,
            payload,
        } = matches
        else {
            let new = !matches!(self, Matched::All);
            *self = Matched::All;
            return new;
        };
        if let Matched::Nothing = self {
            *self = Matched::Cases(vec![Matched::Nothing; *cases]);
        }
        let Matched::Cases(cases) = self else {
            return false; // all matched before
        };
        let new = cases[*place as usize].cover(payload);
        if cases.iter().all(|case| matches!(case, Matched::All)) {
            *self = Matched::All;
        }
        new
    }
}

/// One arm of a `match`, checked: what it tests, if anything, and its
/// block, with its bindings first.
struct Arm {
    test: Option<Id<thir::Expr>>,
    block: Id<thir::Block>,
}

/// `match subject { arms }`, written at `span`: the arms, in order, as
/// tests and blocks:
///
/// ```text
/// { let subject = <subject>; // unnamed, unless it is a variable
///   if subject is A { let x = subject.A; body } else if ... else { body } }
/// ```
///
/// A subject that is a variable is tested in place; one that is a field, an
/// element or what a reference refers to is lent, `&subject`, so a payload
/// is read where it is; any other value is moved into the unnamed variable.
/// `match &x` and `match &mut x` give each name a reference into the
/// payload. Every case must be matched by an arm, or by a last `_`; an arm
/// that matches nothing new is an error. The last arm needs no test, as
/// nothing else is left.
pub(crate) fn check_match(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    subject: Id<ast::Expr>,
    arms: List<ast::MatchArm>,
    span: Span,
) -> thir::Stmt {
    let checked = builder.add_expr(subject, None);
    let subject_span = builder.body.exprs.span(checked);
    let ty = builder.body.exprs[checked].ty;
    let holder = builder.body.add(
        thir::Block {
            parent: Some(builder.block),
            statements: List::EMPTY,
        },
        span,
    );
    let outer = std::mem::replace(&mut builder.block, holder);
    let mut statements: Vec<num::NonZeroU32> = Vec::new();
    let subject = subject_place(builder, checked, &mut statements);
    if subject.is_none() {
        report_not_enum(builder, ty, "`match`", subject_span);
    }
    let checked_arms = check_arms(builder, subject, subject_span, arms);
    // From the last arm to the first, each `else` the arms after it.
    let mut otherwise: Option<Id<thir::Stmt>> = None;
    for arm in checked_arms.into_iter().rev() {
        let block_span = builder.body.blocks.span(arm.block);
        let statement = match arm.test {
            Some(condition) => thir::Stmt::If {
                condition,
                then: arm.block,
                otherwise,
            },
            None => thir::Stmt::Block(arm.block),
        };
        otherwise = Some(builder.body.add(statement, block_span));
    }
    statements.extend(otherwise.map(num::NonZeroU32::from));
    builder.block = outer;
    builder.body.blocks[holder].statements = builder.body.children.lists.add(&statements);
    thir::Stmt::Block(holder)
}

/// The subject of a `match`, as `check_match` reads it: a way to make a
/// place of its enum value again for each test, with the enum's type and
/// how the subject is reached through a reference. `None` for a value of no
/// enum.
#[derive(Clone, Copy)]
struct Subject {
    variable: Id<thir::Variable>,
    /// `Some(mutable)` when the variable holds a reference to the value.
    through: Option<bool>,
    /// `Some(mutable)` when names are given references into the payload: a
    /// subject written `&value` or `&mut value` (`pattern::check_pattern`).
    lends: Option<bool>,
    enum_type: semantic_types::TypeId,
}

impl Subject {
    /// The subject's enum value, a place, for the code at `span`.
    fn place(self, builder: &mut builder::ThirBuilder<'_, '_, '_>, span: Span) -> Id<thir::Expr> {
        let ty = builder.body.variables[self.variable].ty;
        let read = thir::Expr {
            ty,
            kind: thir::ExprKind::Variable(self.variable),
        };
        let read = builder.body.add(read, span);
        if self.through.is_none() {
            return read;
        }
        let value = thir::Expr {
            ty: self.enum_type,
            kind: thir::ExprKind::Dereference(read),
        };
        builder.body.add(value, span)
    }
}

/// The subject `checked` of a `match` as `check_match` tests it, with the
/// statement that sets its unnamed variable added to `statements` when it
/// needs one; `None` for a value of no enum.
fn subject_place(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    checked: Id<thir::Expr>,
    statements: &mut Vec<num::NonZeroU32>,
) -> Option<Subject> {
    let span = builder.body.exprs.span(checked);
    let ty = builder.body.exprs[checked].ty;
    let (enum_type, written_through) = match builder.checker.tables.types[ty] {
        semantic_types::Type::Reference { target, mutable } => (target, Some(mutable)),
        _ => (ty, None),
    };
    payloads_of(builder.checker, enum_type, span)?;
    if let (thir::ExprKind::Variable(variable), None) =
        (&builder.body.exprs[checked].kind, written_through)
    {
        return Some(Subject {
            variable: *variable,
            through: None,
            lends: None,
            enum_type,
        });
    }
    // A part of a place is lent, not moved out of it.
    let lent = written_through.is_none()
        && matches!(
            builder.body.exprs[checked].kind,
            thir::ExprKind::Field { .. }
                | thir::ExprKind::Index { .. }
                | thir::ExprKind::Dereference(_)
        );
    let (value, through) = if lent {
        let reference = builder
            .checker
            .tables
            .types
            .intern(semantic_types::Type::Reference {
                mutable: false,
                target: enum_type,
            });
        let borrow = thir::Expr {
            ty: reference,
            kind: thir::ExprKind::Borrow(checked),
        };
        (builder.body.add(borrow, span), Some(false))
    } else {
        builder.reborrow_in_place(checked);
        (checked, written_through)
    };
    let value_type = builder.body.exprs[value].ty;
    let variable = builder.add_hidden_variable(value_type, false, span);
    builder.body.keep_temporaries(value, variable);
    let set = builder.body.add(
        thir::Stmt::Let {
            variable,
            value: Some(value),
        },
        span,
    );
    statements.push(set.into());
    Some(Subject {
        variable,
        through,
        lends: written_through,
        enum_type,
    })
}

/// The arms `arms` of a `match` of `subject`, written at `subject_span`,
/// checked in order, with what they match reported: an arm that matches
/// nothing new, and the cases no arm matches, unless an arm's pattern has
/// an error, as what it would match is not known. After an error in the
/// subject, the arms' blocks are still checked.
fn check_arms(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    subject: Option<Subject>,
    subject_span: Span,
    arms: List<ast::MatchArm>,
) -> Vec<Arm> {
    let tree = &builder.checker.module().ast;
    let mut matched = Matched::Nothing;
    let mut pattern_failed = false;
    let mut checked = Vec::with_capacity(arms.len());
    let cases = subject.map_or(0, |subject| {
        payloads_of(builder.checker, subject.enum_type, subject_span)
            .map_or(0, |payloads| payloads.len())
    });
    for arm in tree.children.lists.items(arms) {
        let ast::MatchArm { pattern, body } = tree.children.match_arms[arm];
        let pattern_span = tree.patterns.span(pattern);
        let enclosing = builder.open_block(body);
        let Some(subject) = subject else {
            pattern::declare_unknown_names(builder, pattern);
            let block = builder.close_block(body, enclosing, None);
            checked.push(Arm { test: None, block });
            continue;
        };
        let place = subject.place(builder, pattern_span);
        let pattern = pattern::check_pattern(builder, place, pattern, subject.lends);
        pattern_failed |= pattern.is_none();
        // One that failed is reported, and what it matches is not known.
        let new = (pattern.as_ref()).is_none_or(|pattern| matched.cover(&pattern.matches));
        if !new {
            let message = "this arm never runs: the arms before it match all it matches";
            builder
                .checker
                .error(diagnostics::UNREACHABLE_ARM, message, pattern_span);
        }
        let binding = pattern.as_ref().and_then(|pattern| pattern.binding);
        let block = builder.close_block(body, enclosing, binding);
        checked.push(Arm {
            test: pattern.and_then(|pattern| pattern.test),
            block,
        });
    }
    let Some(subject) = subject.filter(|_| !pattern_failed) else {
        return checked;
    };
    let missing = missing_cases(builder, subject.enum_type, &matched, cases);
    if !missing.is_empty() {
        let message = format!("`match` does not handle {}", missing.join(", "));
        builder.checker.report(
            Diagnostic::new(diagnostics::MISSING_CASE, message)
                .label(builder.checker.current_declaration(), subject_span, "")
                .help("add an arm for each, or a last `_` arm", Vec::new()),
        );
    } else if let Some(last) = checked.last_mut() {
        last.test = None;
    }
    checked
}

/// The cases of the enum `enum_type`, with `count` cases, that `matched`
/// leaves out, as text: a case whose payload is matched in part says so.
fn missing_cases(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    enum_type: semantic_types::TypeId,
    matched: &Matched,
    count: usize,
) -> Vec<String> {
    let parts: Vec<Matched> = match matched {
        Matched::All => return Vec::new(),
        Matched::Nothing => vec![Matched::Nothing; count],
        Matched::Cases(cases) => cases.clone(),
    };
    (0..)
        .zip(parts)
        .filter_map(|(place, part)| {
            let text = case_text(builder, enum_type, place);
            match part {
                Matched::All => None,
                Matched::Nothing => Some(format!("`{text}`")),
                Matched::Cases(_) => Some(format!("all of `{text}`")),
            }
        })
        .collect()
}

/// `Enum::Case`, or `Enum::Case::(inner)`, written as `case` at `span`, of
/// the enum value `value`, a place: whether it is of the case, and, with
/// `inner`, the pattern `inner` of its payload (`pattern::check_pattern`).
pub(crate) fn check_case_pattern(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<thir::Expr>,
    case: Id<ast::Type>,
    inner: Option<Id<ast::Pattern>>,
    lends: Option<bool>,
    span: Span,
) -> Option<pattern::CheckedPattern> {
    let tree = &builder.checker.module().ast;
    let enum_type = builder.body.exprs[value].ty;
    let named = case_named(builder, case);
    let case_span = tree.types.span(case);
    let Some(named) = named.filter(|&named| of_enum(builder, named, enum_type, case_span)) else {
        if let Some(inner) = inner {
            pattern::declare_unknown_names(builder, inner);
        }
        return None;
    };
    let cases = payloads_of(builder.checker, enum_type, span).map_or(0, |payloads| payloads.len());
    let test = builder.body.add(
        thir::Expr {
            ty: semantic_types::TypeId::BOOL,
            kind: thir::ExprKind::IsCase {
                value,
                case: named.place,
            },
        },
        span,
    );
    let matched = |payload| pattern::Matches::Case {
        place: named.place,
        cases,
        payload: Box::new(payload),
    };
    let Some(inner) = inner else {
        return Some(pattern::CheckedPattern {
            test: Some(test),
            binding: None,
            matches: matched(pattern::Matches::Every),
        });
    };
    let inner_span = tree.patterns.span(inner);
    let Some(payload_type) = named.payload else {
        let text = case_text(builder, named.enum_type, named.place);
        let message = format!("`{text}` has no payload to match");
        builder
            .checker
            .error(diagnostics::TYPE_MISMATCH, message, inner_span);
        pattern::declare_unknown_names(builder, inner);
        return None;
    };
    let payload = thir::Expr {
        ty: payload_type,
        kind: thir::ExprKind::Payload {
            value,
            case: named.place,
        },
    };
    let payload = builder.body.add(payload, inner_span);
    let inner = pattern::check_pattern(builder, payload, inner, lends)?;
    let test = match inner.test {
        None => test,
        Some(inner_test) => {
            let both = thir::Expr {
                ty: semantic_types::TypeId::BOOL,
                kind: thir::ExprKind::Binary {
                    op: operators::BinaryOp::LogicalAnd,
                    left: test,
                    right: inner_test,
                },
            };
            builder.body.add(both, span)
        }
    };
    Some(pattern::CheckedPattern {
        test: Some(test),
        binding: inner.binding,
        matches: matched(inner.matches),
    })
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
