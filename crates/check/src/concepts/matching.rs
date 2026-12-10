//! `match`: the arms that take apart a value with cases, an enum or an
//! optional, tried in order, and whether together they match every value.
//! How many cases a value has, how each is written, and its patterns,
//! `pattern` asks each kind of value.

use std::num;

use arena::Id;
use arena::List;
use diagnostics::Diagnostic;
use model::semantic_types;
use model::thir;
use source::Span;
use tree::ast;

use crate::base::builder;
use crate::pattern;

/// What the arms of a `match` so far match of the values of one type.
#[derive(Clone)]
enum Matched {
    Nothing,
    /// Some of its values: what each case's arms match of its payload, in
    /// case order.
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
/// payload. The subject is a value with cases, an enum or an optional.
/// Every case must be matched by an arm, or by a last `_`; an arm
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
    let subject = pattern::subject(builder, checked, &mut statements);
    let subject = Some(subject).filter(|subject| {
        pattern::case_count(builder.checker, subject.value_type, subject_span).is_some()
    });
    // An invalid or open one is reported, or each copy decides it.
    let types = &builder.checker.tables.types;
    if subject.is_none() && ty != semantic_types::TypeId::INVALID && !types.is_open(ty) {
        let message = format!(
            "`match` takes an enum or an optional value, found `{}`",
            builder.checker.type_text(ty)
        );
        builder
            .checker
            .error(diagnostics::TYPE_MISMATCH, message, subject_span);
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

/// The arms `arms` of a `match` of `subject`, written at `subject_span`,
/// checked in order, with what they match reported: an arm that matches
/// nothing new, and the cases no arm matches, unless an arm's pattern has
/// an error, as what it would match is not known. After an error in the
/// subject, the arms' blocks are still checked.
fn check_arms(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    subject: Option<pattern::Subject>,
    subject_span: Span,
    arms: List<ast::MatchArm>,
) -> Vec<Arm> {
    let tree = &builder.checker.module().ast;
    let mut matched = Matched::Nothing;
    let mut pattern_failed = false;
    let mut checked = Vec::with_capacity(arms.len());
    let cases = subject.map_or(0, |subject| {
        pattern::case_count(builder.checker, subject.value_type, subject_span).unwrap_or(0)
    });
    for arm in tree.children.lists.items(arms) {
        let ast::MatchArm { pattern, body } = tree.children.match_arms[arm];
        let pattern_span = tree.patterns.span(pattern);
        let enclosing = builder.open_block(body);
        let visible_from = builder.body.blocks.span(builder.block).start;
        let Some(subject) = subject else {
            pattern::declare_unknown_names(builder, pattern, visible_from);
            let block = builder.close_block(body, enclosing, &[]);
            checked.push(Arm { test: None, block });
            continue;
        };
        let place = subject.place(builder, pattern_span);
        let binds = pattern::Binds {
            lends: subject.lends,
            visible_from,
        };
        let pattern = pattern::check_pattern(builder, place, pattern, binds);
        pattern_failed |= pattern.is_none();
        // One that failed is reported, and what it matches is not known.
        let new = (pattern.as_ref()).is_none_or(|pattern| matched.cover(&pattern.matches));
        if !new {
            let message = "this arm never runs: the arms before it match all it matches";
            builder
                .checker
                .error(diagnostics::UNREACHABLE_ARM, message, pattern_span);
        }
        let (test, bindings) = match pattern {
            Some(pattern) => (
                pattern.test,
                pattern::with_whole_moved(builder, subject, pattern.bindings),
            ),
            None => (None, Vec::new()),
        };
        let block = builder.close_block(body, enclosing, &bindings);
        checked.push(Arm { test, block });
    }
    let Some(subject) = subject.filter(|_| !pattern_failed) else {
        return checked;
    };
    let missing = missing_cases(builder, subject.value_type, &matched, cases);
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

/// The cases of `ty`, with `count` cases, that `matched` leaves out, as
/// text: a case whose payload is matched in part says so.
fn missing_cases(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    ty: semantic_types::TypeId,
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
            let text = pattern::case_text(builder, ty, place);
            match part {
                Matched::All => None,
                Matched::Nothing => Some(format!("`{text}`")),
                Matched::Cases(_) => Some(format!("all of `{text}`")),
            }
        })
        .collect()
}
