//! Patterns: what a pattern tests of a value of any type, the names it
//! gives, and what it matches, for a `match` to cover. Each kind of pattern
//! that tests or takes apart a value belongs to its concept: `Case::(inner)`
//! to enums, `.{ fields }` to structs, `[elements]` to arrays, `(parts)` to
//! tuples. A pattern reads a part of its value with `ExprKind::Part`.

use std::num;

use arena::Id;
use diagnostics::Diagnostic;
use mir::constant;
use model::semantic_types;
use model::thir;
use source::Span;
use tree::ast;
use tree::operators;

use crate::base::builder;
use crate::concepts::arrays;
use crate::concepts::enums;
use crate::concepts::optionals;
use crate::concepts::structs;
use crate::concepts::tuples;

/// What a pattern matches of its value: every value; one value of a type
/// with `of` values, if they can be listed (`Types::value_count`); one
/// case of a type with `cases` cases, and what the inner pattern matches of
/// its payload; or some values it does not list.
pub(crate) enum Matches {
    Every,
    Unlisted,
    Value {
        value: constant::Value,
        of: Option<u128>,
    },
    Case {
        place: u32,
        cases: usize,
        payload: Box<Matches>,
    },
}

/// A pattern checked against a value: its test, `None` when it matches every
/// value; the statements that set the names it gives; and what it matches.
pub(crate) struct CheckedPattern {
    pub(crate) test: Option<Id<thir::Expr>>,
    pub(crate) bindings: Vec<Id<thir::Stmt>>,
    pub(crate) matches: Matches,
}

/// How the names a pattern gives are bound, as what holds the pattern says.
#[derive(Clone, Copy)]
pub(crate) struct Binds {
    /// `Some(mutable)` when each name is given a reference into the value,
    /// not the value itself, moved or copied as `let` would.
    pub(crate) lends: Option<bool>,
    /// Where the names are visible from (`thir::Variable::visible_from`): a
    /// `match` arm's block's start, or the end of a destructuring `let`.
    pub(crate) visible_from: u32,
}

/// The pattern `pattern` of the value `value`, a place, its names bound as
/// `binds` says. `None` after an error, with each name it gives declared of
/// no known type.
pub(crate) fn check_pattern(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<thir::Expr>,
    pattern: Id<ast::Pattern>,
    binds: Binds,
) -> Option<CheckedPattern> {
    let tree = &builder.checker.module().ast;
    let span = tree.patterns.span(pattern);
    match tree.patterns[pattern] {
        ast::Pattern::Wildcard => Some(CheckedPattern {
            test: None,
            bindings: Vec::new(),
            matches: Matches::Every,
        }),
        ast::Pattern::Binding if names_constant(builder, span) => {
            let symbol = builder.resolve(span);
            let constant = builder.check_symbol_value(symbol, span);
            check_value(builder, value, constant, span)
        }
        ast::Pattern::Binding => Some(CheckedPattern {
            test: None,
            bindings: vec![bind(builder, value, binds, ast::Ident { span })],
            matches: Matches::Every,
        }),
        ast::Pattern::Value(written) => {
            let ty = builder.body.exprs[value].ty;
            let checked = builder.check_required(written, ty);
            check_value(builder, value, checked, span)
        }
        ast::Pattern::Path { path, inner } => {
            let resolved = builder.checker.resolve_value_path(path);
            match resolved {
                Some((symbol @ thir::Symbol::Constant(_), _)) if inner.is_none() => {
                    let path_span = tree.types.span(path);
                    let constant = builder.check_symbol_value(Some(symbol), path_span);
                    check_value(builder, value, constant, span)
                }
                _ => enums::check_case_pattern(builder, value, resolved, path, inner, binds, span),
            }
        }
        ast::Pattern::Struct(_) => {
            structs::check_struct_pattern(builder, value, pattern, binds, span)
        }
        ast::Pattern::Array(_) => arrays::check_array_pattern(builder, value, pattern, binds, span),
        ast::Pattern::Tuple(_) => tuples::check_tuple_pattern(builder, value, pattern, binds, span),
        ast::Pattern::None => optionals::check_optional_pattern(builder, value, None, binds, span),
        ast::Pattern::Present(inner) => {
            optionals::check_optional_pattern(builder, value, Some(inner), binds, span)
        }
        // A field and a rest are read only in a struct pattern; an invalid
        // one is reported.
        ast::Pattern::Field { .. } | ast::Pattern::Rest | ast::Pattern::Invalid => None,
    }
}

/// Whether the name written at `span` names a `const`, so a pattern of it
/// matches the constant's value; any other name binds a new one.
fn names_constant(builder: &mut builder::ThirBuilder<'_, '_, '_>, span: Span) -> bool {
    let name = builder.checker.module().ast.file.slice(span);
    match builder.innermost.get(name) {
        Some(&position) => matches!(builder.names[position].local, thir::Local::Constant(_)),
        None => matches!(
            builder.checker.resolve_global(name),
            Some(thir::Symbol::Constant(_))
        ),
    }
}

/// That `value`, a place, equals `checked`, the value a pattern written at
/// `span` gives, which must be known when compiling: compared as `==`
/// compares, so it applies to every type `==` takes.
pub(crate) fn check_value(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<thir::Expr>,
    checked: thir::Expr,
    span: Span,
) -> Option<CheckedPattern> {
    let ty = builder.body.exprs[value].ty;
    let checked = match builder.convert_implicitly(checked, span, ty) {
        Ok(checked) if checked.ty == semantic_types::TypeId::INVALID => return None,
        Ok(checked) => checked,
        Err(found) => {
            let message = builder.mismatch_message(ty, found);
            builder
                .checker
                .error(diagnostics::TYPE_MISMATCH, message, span);
            return None;
        }
    };
    let equal = operators::BinaryOp::EqualTo;
    let takes = crate::expression::operators::operator_takes;
    if !takes(&builder.checker.tables.types, equal, ty) {
        let message = builder.invalid_operand_message(equal.symbol(), ty);
        let declaration = builder.checker.current_declaration();
        let diagnostic =
            Diagnostic::new(diagnostics::INVALID_OPERATION, message).label(declaration, span, "");
        let diagnostic = builder.explain_uncompared(diagnostic, ty);
        builder.checker.report(diagnostic);
        return None;
    }
    // A value where an optional is matched is held by it (`5` for a `?i32`)
    // and matches what `?5` does: the case that holds, then the value.
    let types = &builder.checker.tables.types;
    let mut held = &checked;
    let mut layers = Vec::new();
    while let thir::ExprKind::Variant {
        case,
        payload: Some(payload),
    } = held.kind
        && let Some(cases) = types.builtin_cases(held.ty)
    {
        layers.push((case, cases.len()));
        held = &builder.body.exprs[payload];
    }
    let thir::ExprKind::Constant(constant) = &held.kind else {
        let message = "a pattern's value must be known when compiling: a literal or a `const`";
        builder
            .checker
            .error(diagnostics::INVALID_OPERATION, message, span);
        return None;
    };
    // A `const` optional holds its case, then the payload of a case that
    // has one, and matches what the same value written out does.
    let (mut constant, mut ty) = (constant, types.real(held.ty));
    let mut matches = loop {
        let Some(cases) = types.builtin_cases(ty) else {
            break Matches::Value {
                value: constant.clone(),
                of: types.value_count(ty),
            };
        };
        let constant::Value::Aggregate(parts) = constant else {
            unreachable!("an optional's constant is its case and payload")
        };
        let [constant::Value::Integer(case), payload @ ..] = &parts[..] else {
            unreachable!("an optional's constant starts with its case")
        };
        let case = (bigint::to_u64(64, false, case).and_then(|case| u32::try_from(case).ok()))
            .expect("a case fits 32 bits");
        layers.push((case, cases.len()));
        let [payload] = payload else {
            break Matches::Every;
        };
        let payloads = types.payloads(ty).expect("an optional has payloads");
        ty = types.real(payloads[case as usize].expect("its case has a payload"));
        constant = payload;
    };
    for (place, cases) in layers.into_iter().rev() {
        matches = Matches::Case {
            place,
            cases,
            payload: Box::new(matches),
        };
    }
    let right = builder.body.add(checked, span);
    let test = thir::Expr {
        ty: semantic_types::TypeId::BOOL,
        kind: thir::ExprKind::Binary {
            op: equal,
            left: value,
            right,
        },
    };
    Some(CheckedPattern {
        test: Some(builder.body.add(test, span)),
        bindings: Vec::new(),
        matches,
    })
}

/// That `value`, a place of a value with `cases` cases, is of the case at
/// `place`, written at `span`, with `inner` matched against its payload of
/// the type given with it: the test, then the payload's own test.
pub(crate) fn check_case(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<thir::Expr>,
    place: u32,
    cases: usize,
    inner: Option<(Id<ast::Pattern>, semantic_types::TypeId)>,
    binds: Binds,
    span: Span,
) -> Option<CheckedPattern> {
    let test = thir::Expr {
        ty: semantic_types::TypeId::BOOL,
        kind: thir::ExprKind::IsCase { value, case: place },
    };
    let test = builder.body.add(test, span);
    let matched = |payload| Matches::Case {
        place,
        cases,
        payload: Box::new(payload),
    };
    let Some((inner, payload_type)) = inner else {
        return Some(CheckedPattern {
            test: Some(test),
            bindings: Vec::new(),
            matches: matched(Matches::Every),
        });
    };
    let inner_span = builder.checker.module().ast.patterns.span(inner);
    let payload = thir::Expr {
        ty: payload_type,
        kind: thir::ExprKind::Part { value, place },
    };
    let payload = builder.body.add(payload, inner_span);
    let inner = check_pattern(builder, payload, inner, binds)?;
    Some(CheckedPattern {
        test: both_tests(builder, Some(test), inner.test, span),
        bindings: inner.bindings,
        matches: matched(inner.matches),
    })
}

/// How many parts `items`, the items of an array or tuple pattern written
/// at `span`, name: all but a last `...`. Without one they name each of the
/// `count` parts (`what`: "elements") of a value of the type `ty`; with one,
/// at most as many. `None` after reporting that they do not; a count each
/// copy decides (`None`) is checked in each copy.
pub(crate) fn named_parts(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    items: &[Id<ast::Pattern>],
    ty: semantic_types::TypeId,
    count: Option<u64>,
    what: &str,
    span: Span,
) -> Option<usize> {
    let tree = &builder.checker.module().ast;
    let rest = matches!(
        items.last().map(|&item| &tree.patterns[item]),
        Some(ast::Pattern::Rest)
    );
    let named = items.len() - usize::from(rest);
    let Some(count) = count else {
        return Some(named);
    };
    if named as u64 == count || rest && (named as u64) < count {
        return Some(named);
    }
    let message = format!(
        "`{}` has {count} {what}, and this pattern names {named}",
        builder.checker.type_text(ty)
    );
    let help = if named as u64 > count {
        "name fewer"
    } else {
        "name each, or end the pattern with `...`"
    };
    builder.checker.report(
        Diagnostic::new(diagnostics::TYPE_MISMATCH, message)
            .label(builder.checker.current_declaration(), span, "")
            .help(help, Vec::new()),
    );
    None
}

/// Adds to `checked` what `item` gives, matched against the part of
/// `value`, a place, at `place`, of the type `ty` (`ExprKind::Part`): its
/// test, after the ones before; its names; and, unless it matches every
/// value, that `checked` matches only some, which it does not list. `false`
/// after an error in it, with each name it gives declared.
pub(crate) fn check_part(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<thir::Expr>,
    (place, ty): (u32, semantic_types::TypeId),
    item: Id<ast::Pattern>,
    binds: Binds,
    checked: &mut CheckedPattern,
) -> bool {
    let span = builder.checker.module().ast.patterns.span(item);
    let part = thir::Expr {
        ty,
        kind: thir::ExprKind::Part { value, place },
    };
    let part = builder.body.add(part, span);
    let Some(part) = check_pattern(builder, part, item, binds) else {
        return false;
    };
    if !matches!(part.matches, Matches::Every) {
        checked.matches = Matches::Unlisted;
    }
    checked.bindings.extend(part.bindings);
    checked.test = both_tests(builder, checked.test, part.test, span);
    true
}

/// The test that passes when `first` and then `second` do, of a pattern
/// written at `span`; a missing one passes every value.
pub(crate) fn both_tests(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    first: Option<Id<thir::Expr>>,
    second: Option<Id<thir::Expr>>,
    span: Span,
) -> Option<Id<thir::Expr>> {
    let (Some(left), Some(right)) = (first, second) else {
        return first.or(second);
    };
    let both = thir::Expr {
        ty: semantic_types::TypeId::BOOL,
        kind: thir::ExprKind::Binary {
            op: operators::BinaryOp::LogicalAnd,
            left,
            right,
        },
    };
    Some(builder.body.add(both, span))
}

/// The statement that declares `name` in the current block and sets it to
/// `value`, or to a reference into it, as `binds` says.
pub(crate) fn bind(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<thir::Expr>,
    binds: Binds,
    name: ast::Ident,
) -> Id<thir::Stmt> {
    let value = match binds.lends {
        None => value,
        Some(mutable) => {
            let target = builder.body.exprs[value].ty;
            let ty = (builder.checker.tables.types)
                .intern(semantic_types::Type::Reference { mutable, target });
            let borrow = thir::Expr {
                ty,
                kind: thir::ExprKind::Borrow(value),
            };
            builder.body.add(borrow, name.span)
        }
    };
    let ty = builder.body.exprs[value].ty;
    let variable = builder.declare_block_variable(ty, name, binds.visible_from);
    builder.body.add(
        thir::Stmt::Let {
            variable,
            value: Some(value),
        },
        name.span,
    )
}

/// Declares, in the current block, each name `pattern` gives, of no known
/// type, visible from `visible_from`, so their uses report nothing more
/// after an error.
pub(crate) fn declare_unknown_names(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    pattern: Id<ast::Pattern>,
    visible_from: u32,
) {
    let tree = &builder.checker.module().ast;
    let unknown = semantic_types::TypeId::INVALID;
    let span = tree.patterns.span(pattern);
    match tree.patterns[pattern] {
        ast::Pattern::Binding if !names_constant(builder, span) => {
            builder.declare_block_variable(unknown, ast::Ident { span }, visible_from);
        }
        ast::Pattern::Path {
            inner: Some(inner), ..
        }
        | ast::Pattern::Present(inner) => declare_unknown_names(builder, inner, visible_from),
        ast::Pattern::Array(parts) | ast::Pattern::Tuple(parts) | ast::Pattern::Struct(parts) => {
            for part in tree.children.lists.items(parts) {
                declare_unknown_names(builder, part, visible_from);
            }
        }
        ast::Pattern::Field {
            pattern: Some(pattern),
            ..
        } => declare_unknown_names(builder, pattern, visible_from),
        // Without a pattern, the field's own name is bound.
        ast::Pattern::Field {
            field,
            pattern: None,
        } => {
            builder.declare_block_variable(unknown, field, visible_from);
        }
        ast::Pattern::Wildcard
        | ast::Pattern::Binding
        | ast::Pattern::None
        | ast::Pattern::Value(_)
        | ast::Pattern::Path { inner: None, .. }
        | ast::Pattern::Rest
        | ast::Pattern::Invalid => {}
    }
}

/// `bindings`, the statements that set the names a pattern of `subject`
/// gives, then, when one of them takes a value that moves, a statement that
/// moves the whole value: a pattern reads its parts without moving them
/// (`ExprKind::Part`), and no value is left with a part moved. Moving it
/// out of what a reference points to is reported where it is lowered.
pub(crate) fn with_whole_moved(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    subject: Subject,
    mut bindings: Vec<Id<thir::Stmt>>,
) -> Vec<Id<thir::Stmt>> {
    if subject.lends.is_some() {
        return bindings; // each name is a reference
    }
    let types = &builder.checker.tables.types;
    let moving = bindings.iter().find(|&&binding| {
        let thir::Stmt::Let { variable, .. } = builder.body.stmts[binding] else {
            unreachable!("a pattern's name is set by a `let`")
        };
        !types.is_copy(builder.body.variables[variable].ty)
    });
    if let Some(&moving) = moving {
        let span = builder.body.stmts.span(moving);
        let whole = subject.place(builder, span);
        bindings.push(builder.body.add(thir::Stmt::Expression(whole), span));
    }
    bindings
}

/// The value a pattern takes apart, as `match` and a destructuring `let`
/// read it: held by a variable, a field of one, or a reference in an
/// unnamed variable, from which a place of the value is made again for each
/// use.
#[derive(Clone, Copy)]
pub(crate) struct Subject {
    /// A read of the variable, or of fields of the variable, that holds it.
    held: Id<thir::Expr>,
    /// `Some(mutable)` when `held` is a reference to the value.
    through: Option<bool>,
    /// `Some(mutable)` when names are given references into the value: one
    /// written `&value` or `&mut value`, or held by a reference.
    pub(crate) lends: Option<bool>,
    /// The type of the value: the reference's target when held by one.
    pub(crate) value_type: semantic_types::TypeId,
}

impl Subject {
    /// The value, a place, for the code at `span`.
    pub(crate) fn place(
        self,
        builder: &mut builder::ThirBuilder<'_, '_, '_>,
        span: Span,
    ) -> Id<thir::Expr> {
        // `held` read again, from its variable out through its fields.
        let mut fields = Vec::new();
        let mut held = self.held;
        while let thir::ExprKind::Field { value, index } = builder.body.exprs[held].kind {
            fields.push((builder.body.exprs[held].ty, index));
            held = value;
        }
        let mut read = builder.body.add(builder.body.exprs[held].clone(), span);
        for (ty, index) in fields.into_iter().rev() {
            let field = thir::Expr {
                ty,
                kind: thir::ExprKind::Field { value: read, index },
            };
            read = builder.body.add(field, span);
        }
        if self.through.is_none() {
            return read;
        }
        let value = thir::Expr {
            ty: self.value_type,
            kind: thir::ExprKind::Dereference(read),
        };
        builder.body.add(value, span)
    }
}

/// The value a value of the type `ty` gives to take apart, and
/// `Some(mutable)` when it is reached through a reference, which then lends
/// its parts instead of giving them.
pub(crate) fn reached(
    types: &semantic_types::Types,
    ty: semantic_types::TypeId,
) -> (semantic_types::TypeId, Option<bool>) {
    match types[ty] {
        semantic_types::Type::Reference { target, mutable } => (target, Some(mutable)),
        _ => (ty, None),
    }
}

/// The value `checked` as a pattern reads it, with the statement that sets
/// its unnamed variable added to `statements` when it needs one: a variable
/// and fields of one are read where they are, a reference's target through
/// it; another part of a place (an element, what a reference points to) is
/// lent, not moved out of the place, so its place is found once.
pub(crate) fn subject(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    checked: Id<thir::Expr>,
    statements: &mut Vec<num::NonZeroU32>,
) -> Subject {
    let span = builder.body.exprs.span(checked);
    let ty = builder.body.exprs[checked].ty;
    let (value_type, written_through) = reached(&builder.checker.tables.types, ty);
    let mut root = checked;
    while let thir::ExprKind::Field { value, .. } = builder.body.exprs[root].kind {
        root = value;
    }
    if written_through.is_none()
        && matches!(builder.body.exprs[root].kind, thir::ExprKind::Variable(_))
    {
        return Subject {
            held: checked,
            through: None,
            lends: None,
            value_type,
        };
    }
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
                target: value_type,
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
    let held_type = builder.body.exprs[value].ty;
    let variable = builder.add_hidden_variable(held_type, false, span);
    builder.body.keep_temporaries(value, variable);
    let set = builder.body.add(
        thir::Stmt::Let {
            variable,
            value: Some(value),
        },
        span,
    );
    statements.push(set.into());
    let held = thir::Expr {
        ty: held_type,
        kind: thir::ExprKind::Variable(variable),
    };
    Subject {
        held: builder.body.add(held, span),
        through,
        lends: written_through,
        value_type,
    }
}
