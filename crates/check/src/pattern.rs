//! Patterns: what a `match` arm tests of a value of any type, the names it
//! gives, and what it matches, for the `match` to cover. A pattern takes a
//! value apart as destructuring does (`destructure.rs`) and adds its own
//! tests: a value, a `const`, a case (`Case::(inner)`, of enums), `none`
//! and `?inner` (of optionals).

use arena::Id;
use diagnostics::Diagnostic;
use mir::constant;
use model::semantic_types;
use model::thir;
use source::Span;
use tree::ast;
use tree::operators;

use crate::base::builder;
use crate::concepts::enums;
use crate::concepts::optionals;
use crate::destructure;

/// What a pattern matches of its value: every value; one value of a type
/// with `of` values, if they can be listed (`Types::value_count`); one
/// case of a type with `cases` cases, and what the inner pattern matches of
/// its payload; or, of a struct, array or tuple, what it matches of each
/// part it tests, by the part's place, any other part matching every value.
pub(crate) enum Matches {
    Every,
    Shape(Vec<(u64, Matches)>),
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

/// The pattern `pattern` of the value `value`, a place, its names bound as
/// `binds` says. `None` after an error, with each name it gives declared of
/// no known type.
pub(crate) fn check_pattern(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<thir::Expr>,
    pattern: Id<ast::Pattern>,
    binds: destructure::Binds,
) -> Option<CheckedPattern> {
    // Patterns in patterns, however deep, are a deep recursion.
    source::grow_stack(|| {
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
                bindings: vec![destructure::bind(
                    builder,
                    value,
                    binds,
                    ast::Ident { span },
                )],
                matches: Matches::Every,
            }),
            // A field named without `as` gives its own name.
            ast::Pattern::Field {
                field,
                pattern: None,
            } => Some(CheckedPattern {
                test: None,
                bindings: vec![destructure::bind(builder, value, binds, field)],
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
                    _ => enums::check_case_pattern(
                        builder, value, resolved, path, inner, binds, span,
                    ),
                }
            }
            ast::Pattern::Struct(_) | ast::Pattern::Array(_) | ast::Pattern::Tuple(_) => {
                let shape = destructure::shape_parts(builder, value, pattern);
                for &item in &shape.unplaced {
                    declare_unknown_arm_names(builder, item, binds.visible_from);
                }
                let mut checked = CheckedPattern {
                    test: None,
                    bindings: Vec::new(),
                    matches: Matches::Every,
                };
                let mut failed = !shape.complete;
                // Each part is checked after an error, for its own errors and
                // names.
                for (part, item) in shape.placed {
                    failed |= !check_part(builder, part, item, binds, &mut checked);
                }
                (!failed).then_some(checked)
            }
            ast::Pattern::None => {
                optionals::check_optional_pattern(builder, value, None, binds, span)
            }
            ast::Pattern::Present(inner) => {
                optionals::check_optional_pattern(builder, value, Some(inner), binds, span)
            }
            // The parser reported it.
            ast::Pattern::Invalid => None,
            ast::Pattern::Field {
                pattern: Some(_), ..
            }
            | ast::Pattern::Rest => unreachable!("a shape gives what its fields and `...` name"),
        }
    })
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
    let mut matches = constant_matches(types, constant, held.ty);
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

/// What `constant`, a value of the type `ty`, matches as a pattern: what the
/// same value written out does. An optional's is its case, then its
/// payload's, if the case has one; a tuple's or an array's, its parts'; any
/// other value's, itself.
fn constant_matches(
    types: &semantic_types::Types,
    constant: &constant::Value,
    ty: semantic_types::TypeId,
) -> Matches {
    let ty = types.real(ty);
    if let Some(cases) = types.builtin_cases(ty) {
        let constant::Value::Aggregate(parts) = constant else {
            unreachable!("an optional's constant is its case and payload")
        };
        let [constant::Value::Integer(case), payload @ ..] = &parts[..] else {
            unreachable!("an optional's constant starts with its case")
        };
        let case = (bigint::to_u64(64, false, case).and_then(|case| u32::try_from(case).ok()))
            .expect("a case fits 32 bits");
        let payload = match payload {
            [] => Matches::Every,
            [payload] => {
                let payloads = types.payloads(ty).expect("an optional has payloads");
                let payload_type = payloads[case as usize].expect("its case has a payload");
                constant_matches(types, payload, payload_type)
            }
            _ => unreachable!("a case holds at most one payload"),
        };
        return Matches::Case {
            place: case,
            cases: cases.len(),
            payload: Box::new(payload),
        };
    }
    let part_type = |place: usize| match &types[ty] {
        semantic_types::Type::Tuple { parts } => Some(parts[place]),
        semantic_types::Type::Array { element, .. } => Some(*element),
        _ => None,
    };
    if let constant::Value::Aggregate(parts) = constant
        && let Some(parts) = (parts.iter().enumerate())
            .map(|(place, part)| {
                let matches = constant_matches(types, part, part_type(place)?);
                Some((place as u64, matches))
            })
            .collect()
    {
        return Matches::Shape(parts);
    }
    // Kept as `==` tells values apart: `-0.0` equals `0.0`.
    let value = match *constant {
        constant::Value::Float(bits) if f64::from_bits(bits) == 0.0 => constant::Value::Float(0),
        _ => constant.clone(),
    };
    Matches::Value {
        value,
        of: types.value_count(ty),
    }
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
    binds: destructure::Binds,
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
    let payload =
        destructure::read_part(builder, value, u64::from(place), payload_type, inner_span);
    let inner = check_pattern(builder, payload, inner, binds)?;
    Some(CheckedPattern {
        test: both_tests(builder, Some(test), inner.test, span),
        bindings: inner.bindings,
        matches: matched(inner.matches),
    })
}

/// Adds to `checked`, a shape's, what `item` gives, matched against
/// `part`, the part of the value it is written for (`shape_parts`): its
/// test, after the ones before; its names; and, unless it matches every
/// value, what it matches of that part. `false` after an error in it, with
/// each name it gives declared.
fn check_part(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    part: Id<thir::Expr>,
    item: Id<ast::Pattern>,
    binds: destructure::Binds,
    checked: &mut CheckedPattern,
) -> bool {
    let span = builder.checker.module().ast.patterns.span(item);
    let thir::ExprKind::Part { place, .. } = builder.body.exprs[part].kind else {
        unreachable!("a shape's part is read where it is (`read_part`)")
    };
    let Some(part) = check_pattern(builder, part, item, binds) else {
        return false;
    };
    if !matches!(part.matches, Matches::Every) {
        match &mut checked.matches {
            Matches::Shape(parts) => parts.push((place, part.matches)),
            whole => *whole = Matches::Shape(vec![(place, part.matches)]),
        }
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

/// Declares, in the current block, each name `pattern`, a `match` arm's or
/// a part of one, gives, of no known type, visible from `visible_from`, so
/// their uses report nothing more after an error. A `const`'s name gives
/// none: it still names the constant.
pub(crate) fn declare_unknown_arm_names(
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
        | ast::Pattern::Present(inner) => declare_unknown_arm_names(builder, inner, visible_from),
        ast::Pattern::Array(parts) | ast::Pattern::Tuple(parts) | ast::Pattern::Struct(parts) => {
            for part in tree.children.lists.items(parts) {
                declare_unknown_arm_names(builder, part, visible_from);
            }
        }
        ast::Pattern::Field {
            pattern: Some(pattern),
            ..
        } => declare_unknown_arm_names(builder, pattern, visible_from),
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
