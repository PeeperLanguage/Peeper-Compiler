//! `match`: the arms that test and take apart a value of any type, tried
//! in order, and whether together they match every value. What a pattern
//! matches, how many cases or values a type has and how a case is written,
//! `pattern` and the type itself say; `match` names no type.

use std::num;

use rustc_hash::FxHashSet;

use arena::Id;
use arena::List;
use diagnostics::Diagnostic;
use mir::constant;
use model::semantic_types;
use model::thir;
use source::Span;
use tree::ast;

use crate::Checker;
use crate::base::builder;
use crate::destructure;
use crate::pattern;

/// What the arms of a `match` so far match of the values of one type.
#[derive(Clone)]
enum Matched {
    Nothing,
    /// Some of its values: those an arm matched one by one, and perhaps
    /// others no arm listed (`Matches::Unlisted`).
    Values(FxHashSet<constant::Value>),
    /// Some of its values: what each case's arms match of its payload, in
    /// case order.
    Cases(Vec<Matched>),
    All,
}

impl Matched {
    /// Marks matched the values a pattern `matches`. Gives whether any was
    /// not matched before.
    fn cover(&mut self, matches: &pattern::Matches) -> bool {
        let (place, cases, payload) = match matches {
            pattern::Matches::Every => {
                let new = !matches!(self, Matched::All);
                *self = Matched::All;
                return new;
            }
            pattern::Matches::Value { value, of } => return self.cover_value(value, *of),
            // Some values are matched, so the type is no longer left out
            // whole, but which ones are not known.
            pattern::Matches::Unlisted => {
                let new = !matches!(self, Matched::All);
                if let Matched::Nothing = self {
                    *self = Matched::Values(FxHashSet::default());
                }
                return new;
            }
            pattern::Matches::Case {
                place,
                cases,
                payload,
            } => (place, cases, payload),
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

impl Matched {
    /// Marks matched `value`, one of `of` values when they can be listed:
    /// all of them matched one by one match every value. Gives whether it
    /// was not matched before.
    fn cover_value(&mut self, value: &constant::Value, of: Option<u128>) -> bool {
        if let Matched::Nothing = self {
            *self = Matched::Values(FxHashSet::default());
        }
        let Matched::Values(values) = self else {
            return false; // all matched before
        };
        // Kept as `==` tells values apart: `-0.0` equals `0.0`.
        let value = match *value {
            constant::Value::Float(bits) if f64::from_bits(bits) == 0.0 => {
                constant::Value::Float(0)
            }
            _ => value.clone(),
        };
        let new = values.insert(value);
        if of.is_some_and(|of| values.len() as u128 == of) {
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
/// value. The subject may be of any type. Every value must be matched: by a
/// last `_` or name, or arm by arm, every case of a type with cases or
/// every value of one whose values can be listed. An arm that matches
/// nothing new is an error. The last arm needs no test, as nothing else is
/// left.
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
    let subject = destructure::subject(builder, checked, &mut statements);
    // An invalid one was reported.
    let subject = (ty != semantic_types::TypeId::INVALID).then_some(subject);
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
    subject: Option<destructure::Subject>,
    subject_span: Span,
    arms: List<ast::MatchArm>,
) -> Vec<Arm> {
    let tree = &builder.checker.module().ast;
    let mut matched = Matched::Nothing;
    let mut pattern_failed = false;
    let mut checked = Vec::with_capacity(arms.len());
    for arm in tree.children.lists.items(arms) {
        let ast::MatchArm { pattern, body } = tree.children.match_arms[arm];
        let pattern_span = tree.patterns.span(pattern);
        let enclosing = builder.open_block(body);
        let visible_from = builder.body.blocks.span(builder.block).start;
        let Some(subject) = subject else {
            pattern::declare_unknown_arm_names(builder, pattern, visible_from);
            let block = builder.close_block(body, enclosing, &[]);
            checked.push(Arm { test: None, block });
            continue;
        };
        let place = subject.place(builder, pattern_span);
        let binds = destructure::Binds {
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
                destructure::with_whole_moved(builder, subject, pattern.bindings),
            ),
            None => (None, Vec::new()),
        };
        let block = builder.close_block(body, enclosing, &bindings);
        checked.push(Arm { test, block });
    }
    let Some(subject) = subject.filter(|_| !pattern_failed) else {
        return checked;
    };
    let missing = missing_cases(builder.checker, subject.value_type, &matched);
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

/// What of the values of `ty` `matched` leaves out, as text: every value,
/// when no arm matched a case of it or it has none; else each case left
/// out, or matched only in part, by the name its type gives it.
fn missing_cases(
    checker: &Checker<'_, '_>,
    ty: semantic_types::TypeId,
    matched: &Matched,
) -> Vec<String> {
    let parts = match matched {
        Matched::All => return Vec::new(),
        Matched::Nothing | Matched::Values(_) => {
            return vec![format!("every `{}`", checker.type_text(ty))];
        }
        Matched::Cases(parts) => parts,
    };
    // Named by the type, not an alias of it, as the user writes a case.
    let types = &checker.tables.types;
    let ty = types.real(ty);
    let names: Vec<String> = if let Some(definition) = types[ty].definition() {
        let type_text = checker.type_text(ty);
        let file = &checker.modules[definition.module.index()].ast.file;
        let entry = model::program::entry(checker.modules, definition);
        let cases = entry.cases().expect("a type matched by case has cases");
        (cases.iter())
            .map(|case| format!("{type_text}::{}", case.text(file)))
            .collect()
    } else {
        let cases = types
            .builtin_cases(ty)
            .expect("a type matched by case has cases");
        cases.iter().map(ToString::to_string).collect()
    };
    (names.into_iter().zip(parts))
        .filter_map(|(name, part)| match part {
            Matched::All => None,
            Matched::Nothing => Some(format!("`{name}`")),
            Matched::Values(_) | Matched::Cases(_) => Some(format!("all of `{name}`")),
        })
        .collect()
}
