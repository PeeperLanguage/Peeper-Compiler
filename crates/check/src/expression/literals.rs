//! Checking literals that build a value: strings, `none`, and the entries
//! and spreads of arrays.

use std::num::NonZeroU32;

use arena::Id;
use diagnostics::Diagnostic;
use diagnostics::fix::Fix;
use mir::constant;
use model::editor_facts::FactKind;
use model::semantic_types::CheckedConstant;
use model::semantic_types::Conversion;
use model::semantic_types::Type;
use model::semantic_types::TypeId;
use model::thir::Expr;
use model::thir::ExprKind;
use source::Origin;
use source::Owner;
use source::Span;
use tree::ast;
use tree::operators::Precedence;

use crate::base::builder;
use crate::expression::unsuffixed_literal;

/// How many values the entries of an array literal give, or one spread
/// (`count_spread`).
#[derive(Clone, Copy)]
pub(crate) struct EntryCount {
    /// Counted now.
    known: u128,
    /// The first entry counted only when the program runs, and why: a
    /// literal with no length given cannot count it.
    later: Option<(Span, &'static str)>,
    /// Whether a spread of a type each copy decides gives more, as many as
    /// each copy finds.
    per_copy: bool,
}

impl EntryCount {
    /// As many values as each copy finds.
    fn per_copy() -> EntryCount {
        EntryCount {
            per_copy: true,
            ..EntryCount::known(0)
        }
    }

    /// `known` values, all counted now.
    fn known(known: u64) -> EntryCount {
        EntryCount {
            known: u128::from(known),
            later: None,
            per_copy: false,
        }
    }

    /// Values counted when the program runs, from the entry written at
    /// `entry`, which a literal with no length given cannot count, for
    /// `reason`.
    fn later(entry: Span, reason: &'static str) -> EntryCount {
        EntryCount {
            later: Some((entry, reason)),
            ..EntryCount::known(0)
        }
    }
}

impl builder::ThirBuilder<'_, '_, '_> {
    /// The string literal at `span`, a `&str` or with its `c` a `&cstr` (`ty`):
    /// its bytes.
    pub(crate) fn string_literal(&mut self, span: Span, ty: TypeId) -> Expr {
        self.checker.record(span, FactKind::Literal(ty));
        let bytes = literal::value(self.checker.module().ast.file.slice(span));
        Expr {
            ty,
            kind: ExprKind::Constant(constant::Value::Bytes(bytes.into())),
        }
    }

    /// `none`, written at `span`: the null raw pointer of the type
    /// `expected`, which must be a raw pointer type.
    pub(crate) fn check_none(&mut self, span: Span, expected: Option<TypeId>) -> Expr {
        match expected.map(|ty| (ty, &self.checker.tables.types[ty])) {
            Some((ty, Type::RawPointer { .. })) => Expr {
                ty,
                kind: ExprKind::Constant(constant::Value::Null),
            },
            Some((ty, Type::Optional { .. })) => Expr {
                ty,
                kind: ExprKind::Variant {
                    case: model::layout::OPTIONAL_NONE,
                    payload: None,
                },
            },
            Some((_, Type::Invalid)) => Expr::INVALID,
            Some((ty, _)) => {
                let message = format!(
                    "mismatched types: expected `{}`, found `none`",
                    self.checker.type_text(ty)
                );
                self.checker
                    .error(diagnostics::TYPE_MISMATCH, message, span);
                Expr::INVALID
            }
            None => {
                let message =
                    "`none` needs its type from where it is used: write `let p: ?T = none`";
                self.checker.error(diagnostics::MISSING_TYPE, message, span);
                Expr::INVALID
            }
        }
    }

    /// The `entries` of an array of `element`s, each a value or a spread
    /// (`count_spread`), checked, with how many values they give, `None`
    /// after an error in a spread, and the element type: `element`, or,
    /// when it is not known, the first entry's (a spread's elements'), with
    /// a number literal's default type; `None` for no entries. A value that
    /// mismatches is reported, with how to spread it when it holds
    /// `element`s (`help_spread`, given `alone_in`). With an invalid element
    /// type, each entry is checked for its own errors.
    pub(crate) fn check_entries(
        &mut self,
        entries: impl Iterator<Item = Id<ast::Expr>>,
        element: Option<TypeId>,
        alone_in: Option<TypeId>,
        infer_length: bool,
    ) -> (Vec<NonZeroU32>, Option<EntryCount>, Option<TypeId>) {
        let tree = &self.checker.module().ast;
        let mut element = element;
        let mut parts: Vec<NonZeroU32> = Vec::with_capacity(entries.size_hint().0);
        let mut total = Some(EntryCount::known(0));
        for entry in entries {
            let hint = element.filter(|&element| element != TypeId::INVALID);
            let (part, count) = if let ast::Expr::Spread(values) = tree.exprs[entry] {
                let demand = infer_length && self.in_constant;
                let values = tree.unparenthesized(values);
                let spread = self.add_spread(values, element.unwrap_or(TypeId::INVALID));
                let types = &self.checker.tables.types;
                let element =
                    *element.get_or_insert_with(|| match types[self.body.exprs[spread].ty] {
                        Type::Array { element, .. }
                        | Type::Slice { element, .. }
                        | Type::Range { element } => element,
                        _ => TypeId::INVALID,
                    });
                let Some(checked) =
                    self.count_spread(spread, element, tree.exprs.span(entry), demand)
                else {
                    total = None;
                    continue;
                };
                checked
            } else {
                let value = self.add_expr(entry, hint);
                // The first value decides the element type: it must be one.
                if element.is_none() && self.reports_no_value(value, "hold") {
                    element = Some(TypeId::INVALID);
                    total = None;
                    continue;
                }
                let found = self.body.exprs[value].ty;
                let element = *element.get_or_insert(found);
                if found != element {
                    let checked = self.body.exprs[value].clone();
                    let coerced = self
                        .coerce(checked, entry, element)
                        .unwrap_or_else(|mismatch| {
                            let types = &self.checker.tables.types;
                            let viewed = match types[found] {
                                Type::Reference { target, .. } => target,
                                _ => found,
                            };
                            let holds_elements =
                                types[viewed].elements().is_some_and(|(from, _)| {
                                    types.conversion(from, element) == Conversion::Same
                                });
                            let mismatch = if holds_elements {
                                self.help_spread(mismatch, entry, value, alone_in)
                            } else {
                                self.help_cast(mismatch, entry, found, element)
                            };
                            self.checker.report(mismatch);
                            Expr::INVALID
                        });
                    self.body.exprs[value] = coerced;
                }
                (value, EntryCount::known(1))
            };
            // Each count fits a `usize`, so their sum fits a `u128`.
            total = total.map(|total| EntryCount {
                known: total.known + count.known,
                later: total.later.or(count.later),
                per_copy: total.per_copy || count.per_copy,
            });
            parts.push(part.into());
        }
        (parts, total, element)
    }

    /// `mismatch`, for `written`, the array, slice or reference to one `value`
    /// where one of its elements goes, with how to spread it: a sure fix only
    /// when `value` is alone in the `...` parameter `alone_in` and nothing is
    /// lost, else a guess, or nothing when `...` would mismatch too, as a
    /// reference does unless it converts to the parameter. A writing parameter
    /// lends what can be written, so writes reach it, and takes a value in no
    /// variable, which nothing else can see; a reading one needs a slice, or
    /// an array that copies, so its array is not moved.
    fn help_spread(
        &self,
        mismatch: Diagnostic,
        written: Id<ast::Expr>,
        value: Id<Expr>,
        alone_in: Option<TypeId>,
    ) -> Diagnostic {
        let types = &self.checker.tables.types;
        let spread = "add `...` to spread its values";
        // `...` takes the whole expression before it, so nothing is wrapped.
        let fixes = self.append_fixes(written, "...", Precedence::Lowest);
        let found = self.body.exprs[value].ty;
        if let Type::Reference { .. } = types[found] {
            let lends = alone_in.is_some_and(|parameter| {
                types.conversion(found, parameter) == Conversion::Reborrow
            });
            return if lends {
                mismatch.help(spread, fixes)
            } else {
                mismatch
            };
        }
        let Some(parameter) = alone_in else {
            return mismatch.guess(spread, fixes);
        };
        let writes = types[parameter].borrows() == Some(true);
        match (&types[found], writes) {
            (Type::Slice { mutable: false, .. }, true) => mismatch,
            (Type::Slice { .. }, _) => mismatch.help(spread, fixes),
            (_, false) if types.is_copy(found) => mismatch.help(spread, fixes),
            (_, false) => mismatch.guess(spread, fixes),
            (_, true) => {
                let (start, decider) = self.place_root(value);
                let writable = match (decider, &self.body.exprs[start].kind) {
                    (Some(decider), _) => self.writes_through(decider),
                    (None, &ExprKind::Variable(variable)) => self.body.variables[variable].mutable,
                    (None, _) => return mismatch.help(spread, fixes),
                };
                if !writable {
                    return mismatch.guess(spread, fixes);
                }
                let tree = &self.checker.module().ast;
                let span = tree.exprs.span(written);
                let lend = Fix {
                    at: Origin {
                        owner: Owner::Declaration(self.checker.current_declaration()),
                        span,
                    },
                    new_text: format!("&mut {}...", tree.file.slice(span)),
                };
                mismatch.help("add `&mut` and `...` to write to it", vec![lend])
            }
        }
    }

    /// The slice a `...` `parameter` takes from `values`, the last arguments
    /// of the call written at `span`: a slice spread alone, passed as it is,
    /// else a slice of an array made from them, as `&[values]` would be.
    /// That array holds what is listed, so writes through a `...mut T` never
    /// reach the variables named.
    pub(crate) fn check_variadic(
        &mut self,
        values: &[Id<ast::Expr>],
        parameter: TypeId,
        span: Span,
    ) -> Id<Expr> {
        let tree = &self.checker.module().ast;
        let element = self.checker.tables.types[parameter]
            .elements()
            .map_or(TypeId::INVALID, |(element, _)| element);
        let (parts, count) = if let [only] = *values
            && let ast::Expr::Spread(spread) = tree.exprs[only]
        {
            let written = tree.unparenthesized(spread);
            let spread = self.add_spread(written, element);
            if matches!(
                self.checker.tables.types[self.body.exprs[spread].ty],
                Type::Slice { .. } | Type::Reference { .. }
            ) {
                let slice = self.body.exprs[spread].clone();
                self.body.exprs[spread] = self.require(slice, written, parameter);
                return spread;
            }
            match self.count_spread(spread, element, tree.exprs.span(written), false) {
                Some((
                    _,
                    EntryCount {
                        later: Some((first, reason)),
                        ..
                    },
                )) => {
                    self.checker
                        .error(diagnostics::TYPE_MISMATCH, reason, first);
                    (Vec::new(), None)
                }
                Some((part, count)) => (vec![part.into()], Some(count)),
                None => (Vec::new(), None),
            }
        } else {
            let alone_in = (values.len() == 1).then_some(parameter);
            let (parts, count, _) =
                self.check_entries(values.iter().copied(), Some(element), alone_in, false);
            (parts, count)
        };
        let Some(count) = count.filter(|_| element != TypeId::INVALID) else {
            return self.body.add(Expr::INVALID, span);
        };
        if let Some((spread, reason)) = count.later {
            let message = format!(
                "{reason}, so a call cannot build an array around it; pass a slice as the \
                 only argument for `...`"
            );
            self.checker
                .error(diagnostics::TYPE_MISMATCH, message, spread);
            return self.body.add(Expr::INVALID, span);
        }
        let Some(ty) = self.array_literal_type(element, None, count, span) else {
            return self.body.add(Expr::INVALID, span);
        };
        let kind = ExprKind::ArrayLiteral(self.body.children.lists.add(&parts));
        let array = self.body.add(Expr { ty, kind }, span);
        let slice = self.borrow_as(parameter, array);
        self.body.add(slice, span)
    }

    /// The type of the array literal written at `span`, of `element`s, with
    /// `length` when given (`[N]`, as its type), whose entries give `count`
    /// values; `None` after reporting that they do not fit it
    /// (`arrays::check_array_literal`). Without a length, a spread counted
    /// when the program runs cannot be counted, and one each copy counts
    /// makes the length each copy's (`CheckedConstant::PerCopy`).
    pub(crate) fn array_literal_type(
        &mut self,
        element: TypeId,
        length: Option<(TypeId, u64)>,
        count: EntryCount,
        span: Span,
    ) -> Option<TypeId> {
        let EntryCount {
            known,
            later,
            per_copy,
        } = count;
        match (length, later) {
            (None, Some((spread, reason))) => {
                let message = format!("{reason}; give the array a type with its length");
                self.checker
                    .error(diagnostics::TYPE_MISMATCH, message, spread);
                None
            }
            (None, None) if per_copy => {
                let length = CheckedConstant::PerCopy(self.checker.tables.types.usize);
                Some(self.checker.array_type(element, length, span))
            }
            (None, None) => {
                if !self
                    .checker
                    .length_fits(&[known as u64, (known >> 64) as u64], span)
                {
                    return None;
                }
                let length = self.checker.tables.types.array_length(known as u64);
                Some(self.checker.array_type(element, length, span))
            }
            (Some((ty, length)), later) => {
                let length = u128::from(length);
                // More values come from a spread counted later.
                let more = later.is_some() || per_copy;
                if known == length || more && known < length {
                    return Some(ty);
                }
                let found = if more { "at least " } else { "" };
                let message = format!(
                    "`{}` needs {length} values, found {found}{known}",
                    self.checker.type_text(ty)
                );
                self.checker
                    .error(diagnostics::TYPE_MISMATCH, message, span);
                None
            }
        }
    }

    /// The written `values` of a spread into `element`s, checked.
    fn add_spread(&mut self, values: Id<ast::Expr>, element: TypeId) -> Id<Expr> {
        // Only an integer element has ranges, whose ends then take its type.
        let hint = self.checker.tables.types.range(element);
        self.add_expr(values, hint)
    }

    /// `spread`, the values of a `values...` written at `entry` going into
    /// an array of `element`s, with how many it gives; `None` after an
    /// error. An array gives its elements, which must be `element`s; a slice
    /// copies its elements, which must copy; a range its values, counted now
    /// when it is written with constant ends and step; a count no array can
    /// hold is reported. A value of a type each copy decides gives as many
    /// as each copy finds.
    fn count_spread(
        &mut self,
        spread: Id<Expr>,
        element: TypeId,
        entry: Span,
        demand: bool,
    ) -> Option<(Id<Expr>, EntryCount)> {
        let span = self.body.exprs.span(spread);
        let ty = self.body.exprs[spread].ty;
        let types = &self.checker.tables.types;
        // An element of a type each copy decides may be one in some copy.
        let gives = |from: TypeId| {
            element == TypeId::INVALID
                || matches!(
                    types.conversion(from, element),
                    Conversion::Same | Conversion::Undecided
                )
        };
        match types[ty] {
            Type::Invalid => return None,
            Type::Array { element: from, .. } if gives(from) => {
                let length = types[ty].elements().and_then(|(_, length)| length);
                let count = length.map_or(EntryCount::per_copy(), EntryCount::known);
                return Some((spread, count));
            }
            Type::Slice {
                mutable,
                element: from,
            } if gives(from) => {
                if !types.is_copy(from) {
                    let owner = self.checker.current_declaration();
                    let slice_text = self.checker.type_text(ty);
                    let element_text = self.checker.type_text(from);
                    let diagnostic = Diagnostic::new(
                        diagnostics::PARTIAL_MOVE,
                        "cannot move an element out of a slice",
                    )
                    .label(
                        owner,
                        span,
                        format!(
                            "`...` copies each element of this `{slice_text}`, and \
                             `{element_text}` moves"
                        ),
                    );
                    self.checker.report(diagnostic);
                    return None;
                }
                // Read only, as Rust's `<[T; N]>::try_from(&*s)`, so a
                // `&mut []` in a variable is usable after.
                if mutable && let ExprKind::Variable(_) = self.body.exprs[spread].kind {
                    let shared = self.checker.tables.types.intern(Type::Slice {
                        mutable: false,
                        element: from,
                    });
                    let reference = self.body.exprs[spread].clone();
                    self.body.exprs[spread] = self.reborrow(reference, span, shared);
                }
                let reason = "a slice has a length known only when the program runs";
                return Some((spread, EntryCount::later(entry, reason)));
            }
            Type::Range { element: from, .. } if gives(from) => {}
            _ if types[ty].is_decided_per_copy() => {
                return Some((spread, EntryCount::per_copy()));
            }
            // Without an element type yet, the spread was to give one.
            _ if element == TypeId::INVALID => {
                let found = self.checker.type_text(ty);
                let message =
                    format!("`...` here spreads a range, an array or a slice, found `{found}`");
                self.checker
                    .error(diagnostics::TYPE_MISMATCH, message, span);
                return None;
            }
            _ => {
                let (expected, found) = self.checker.type_texts(element, ty);
                let message = format!(
                    "`...` here spreads a range, an array or a slice of `{expected}`, \
                     found `{found}`"
                );
                self.checker
                    .error(diagnostics::TYPE_MISMATCH, message, span);
                return None;
            }
        }
        let uncounted = "a range needs constant ends and step";
        let exprs = &self.body.exprs;
        let constant = |id: Id<Expr>| match &exprs[id].kind {
            ExprKind::Constant(constant::Value::Integer(limbs)) => Some(limbs),
            _ => None,
        };
        let Type::Range {
            element: range_element,
        } = types[ty]
        else {
            unreachable!("only range counts are left")
        };
        let Type::Integer(integer) = types[range_element] else {
            return Some((spread, EntryCount::per_copy()));
        };
        // Keep static counts cheap. If typing needs an inferred length, retain the
        // evaluated value in THIR so lowering doesn't execute the spread twice.
        let count = if let ExprKind::Range {
            start,
            end,
            step,
            inclusive,
        } = exprs[spread].kind
            && let (Some(first), Some(last), Some(by)) =
                (constant(start), constant(end), constant(step))
        {
            integer.range_count(first, last, by, inclusive)? // zero step was reported
        } else {
            if !matches!(exprs[spread].kind, ExprKind::Constant(_)) {
                if !demand {
                    return Some((spread, EntryCount::later(entry, uncounted)));
                }
                let value = self.known_constant(self.body.exprs[spread].clone(), span)?;
                let CheckedConstant::Known(value) = value else {
                    return Some((spread, EntryCount::per_copy()));
                };
                self.body.exprs[spread].kind = ExprKind::Constant(value.value);
            }
            let ExprKind::Constant(constant::Value::Aggregate(fields)) =
                &self.body.exprs[spread].kind
            else {
                unreachable!("a constant range holds its walk")
            };
            use model::semantic_types::ranges::field;
            let (
                constant::Value::Integer(distance),
                constant::Value::Integer(step),
                constant::Value::Bool(inclusive),
            ) = (
                &fields[field::LEFT],
                &fields[field::STEP],
                &fields[field::INCLUSIVE],
            )
            else {
                unreachable!("the shape of a checked range matches its walk")
            };
            integer.count_over(distance, step, *inclusive)?
        };
        if !self.checker.length_fits(count.as_slice(), span) {
            return None;
        }
        Some((spread, EntryCount::known(count.as_slice()[0]))) // it fits a `usize`
    }

    /// A range's or slice's ends `start` and `end`, of one type: a literal
    /// without a suffix takes the other end's type, or `hint` when both are
    /// such literals. Also the type the end checked first gave, which the
    /// caller judges.
    pub(crate) fn check_range_ends(
        &mut self,
        start: Id<ast::Expr>,
        end: Id<ast::Expr>,
        hint: Option<TypeId>,
    ) -> (Id<Expr>, Id<Expr>, TypeId) {
        let tree = &self.checker.module().ast;
        let literal_start = unsuffixed_literal(tree, start).is_some();
        let (first, second) = if literal_start {
            (end, start)
        } else {
            (start, end)
        };
        let first = self.add_expr(first, hint);
        let ty = self.body.exprs[first].ty;
        // Only a type a range holds is given to the other end: matching it
        // to one the range rejects would blame that end too.
        let second = if self.checker.tables.types.range_holds(ty) {
            self.add_required(second, ty)
        } else {
            self.add_expr(second, hint)
        };
        if literal_start {
            (second, first, ty)
        } else {
            (first, second, ty)
        }
    }
}
