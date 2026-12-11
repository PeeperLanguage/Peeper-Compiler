//! Arrays: the checker's file for `[N]T` and the array literal `[ ... ]`,
//! as the parser reads them. The checker gives a
//! `Type::Array` and an `ExprKind::ArrayLiteral`, so the phases after it know
//! nothing of this file. A literal's entries and their `...` spreads are
//! checked in `expression/literals.rs`, as a call to a `...` parameter checks
//! them too; slices in `slices.rs`. Indexing an array or a slice and their
//! `.len` are here; which values take them, the dispatch decides
//! (`expression/places.rs`).

use crate::Checker;
use crate::base::builder;
use crate::pattern;
use arena::Id;
use arena::List;
use diagnostics::suggest::nearest_name;
use mir::constant;
use model::semantic_types;
use model::thir;
use source::Span;
use tree::ast;
use tree::ast::Ident;

/// The type `[length]element`, written at `span`: the length is a whole
/// number without a suffix that an array can hold.
pub(crate) fn resolve_array_type(
    checker: &mut Checker<'_, '_>,
    length: Span,
    element: Id<ast::Type>,
    span: Span,
) -> semantic_types::TypeId {
    let literal = literal::numeric::split(checker.module().ast.file.slice(length));
    let value = literal.integer_value();
    if !literal.suffix.is_empty() || literal.is_float() {
        let message = "an array length is a whole number without a suffix";
        return checker.error(diagnostics::INVALID_TYPE, message, length);
    }
    if !checker.length_fits(&value, length) {
        return semantic_types::TypeId::INVALID;
    }
    let element = checker.resolve_value_type(element);
    let length = checker.tables.types.array_length(value[0]);
    checker.array_type(element, length, span)
}

/// `[entries]`, written at `span`: an array of the values its entries
/// give, each a `T`, or a spread of a range, an array or a slice
/// (`count_spread`). `T` and the length are those of the `expected` array
/// type, if one is expected (a slice gives only `T`); else `T` is the first
/// entry's type, and the length the number of values they give. A slice,
/// or a range whose count is not known now, is counted when the program
/// runs, so its literal needs an expected length, which the entries known
/// now must not already pass.
pub(crate) fn check_array_literal(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    entries: List<ast::Expr>,
    expected: Option<semantic_types::TypeId>,
    span: Span,
) -> thir::Expr {
    let types = &builder.checker.tables.types;
    let given = expected
        .map(|ty| types.real(ty))
        .and_then(|ty| Some((ty, types[ty].elements()?)));
    let element = given.map(|(_, (element, _))| element);
    let length = given.and_then(|(ty, (_, length))| Some((ty, length?)));
    let entries = builder.checker.module().ast.children.lists.items(entries);
    let (parts, count, element) = builder.check_entries(entries, element, None, length.is_none());
    let Some(element) = element else {
        let message = "`[]` has no values to give its type: write the type it is \
                       given, as `let values: [0]i32 = [];`";
        builder
            .checker
            .error(diagnostics::MISSING_TYPE, message, span);
        return thir::Expr::INVALID;
    };
    let Some(count) = count.filter(|_| element != semantic_types::TypeId::INVALID) else {
        return thir::Expr::INVALID;
    };
    let Some(ty) = builder.array_literal_type(element, length, count, span) else {
        return thir::Expr::INVALID;
    };
    thir::Expr {
        ty,
        kind: thir::ExprKind::ArrayLiteral(builder.body.children.lists.add(&parts)),
    }
}

/// `value.len`, written `value.field`, where `viewed` is the type of `value`
/// or of what it points to: an array's, a slice's or a `&str`'s length, its
/// only field. An array's type gives it, so the array is not read where
/// computing it runs nothing.
pub(crate) fn check_length(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<thir::Expr>,
    viewed: semantic_types::TypeId,
    field: Ident,
) -> thir::Expr {
    // shortcut: `len` as a field until the language can write it as a free
    // function over any array; then move it there.
    let text = field.text(&builder.checker.module().ast.file);
    if text != "len" {
        let viewed = builder.checker.type_text(viewed);
        let message = format!("`{viewed}` has no field `{text}`");
        let meant = nearest_name(text, [("len", 0)]).map(str::to_string);
        builder
            .checker
            .report_unknown(diagnostics::UNKNOWN_FIELD, field.span, message, meant);
        return thir::Expr::INVALID;
    }
    // An array's length is folded only where computing the array runs
    // nothing: a variable or constant, its fields and dereferences, and
    // elements at constant indexes, which are checked here. A call, a
    // run-time index or a literal's parts still run, and may fail.
    let mut part = value;
    let runs_nothing = loop {
        match builder.body.exprs[part].kind {
            thir::ExprKind::Variable(_) | thir::ExprKind::Constant(_) => break true,
            thir::ExprKind::Field { value, .. } | thir::ExprKind::Dereference(value) => {
                part = value;
            }
            thir::ExprKind::Index { array, index }
                if matches!(builder.body.exprs[index].kind, thir::ExprKind::Constant(_))
                    && !builder.checker.tables.types[builder.body.exprs[array].ty]
                        .is_slice_shaped() =>
            {
                part = array;
            }
            _ => break false,
        }
    };
    // An array's length is its type's constant, each copy's when only its
    // type is known; a slice's or a `&str`'s is known only when the program
    // runs: read from the value, so through the reference to it, as an
    // array's that must still be computed.
    if runs_nothing
        && let semantic_types::Type::Array { length, .. } = &builder.checker.tables.types[viewed]
    {
        return crate::expression::constant_expr(Some(length.clone()));
    }
    let value = builder.through_pointer(value, builder.body.exprs.span(value));
    thir::Expr {
        ty: builder.checker.tables.types.usize,
        kind: thir::ExprKind::Length(value),
    }
}

/// `array[index]`, written at `span`: the element at the checked integer
/// `index` of `array`, a checked array or slice in a place. A constant index
/// must be inside an array; a slice's must be at least 0 and fit a `u64`,
/// and is checked when the program runs.
pub(crate) fn check_element(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    array: Id<thir::Expr>,
    index: Id<thir::Expr>,
) -> thir::Expr {
    let ty = builder.body.exprs[array].ty;
    let (element, length) = builder.checker.tables.types[ty]
        .elements()
        .expect("only an array or a slice is indexed");
    let Some(integer) = builder.integer_index(index) else {
        return thir::Expr::INVALID;
    };
    // A negative constant, or one past `u64`, is outside every slice.
    if let thir::ExprKind::Constant(constant::Value::Integer(value)) =
        &builder.body.exprs[index].kind
    {
        let position = bigint::to_u64(integer.bits, integer.signed, value);
        if position.is_none_or(|at| length.is_some_and(|length| at >= length)) {
            let index_span = builder.body.exprs.span(index);
            let written = builder.checker.module().ast.file.slice(index_span);
            let viewed = builder.checker.type_text(ty);
            let message = match length {
                Some(length) => {
                    format!("index `{written}` is outside `{viewed}`, whose length is {length}")
                }
                None => format!("index `{written}` is outside every `{viewed}`"),
            };
            builder
                .checker
                .error(diagnostics::INVALID_OPERATION, message, index_span);
            return thir::Expr::INVALID;
        }
    }
    let kind = thir::ExprKind::Index { array, index };
    let (start, _) = builder.place_root(array);
    // A known projection read needs no parent storage. A borrow still calls `make_place`.
    if !matches!(
        builder.body.exprs[start].kind,
        thir::ExprKind::Constant(constant::Value::Aggregate(_))
    ) || builder
        .body
        .constant_value(&kind, &builder.checker.tables.types)
        .is_none()
    {
        builder.place_variable(start);
    }
    thir::Expr { ty: element, kind }
}

/// `[a, _, ...]`, the array pattern `pattern`, written at `span`, taking
/// apart `value`, a place of an array: each element it names, in order, is
/// bound, read as a part of `value` (`ExprKind::Part`), as `binds` says.
/// Without a last `...` it names every element; with one, at most as many
/// as there are. `None` after an error, with each name declared.
pub(crate) fn check_array_pattern(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<thir::Expr>,
    pattern: Id<ast::Pattern>,
    binds: pattern::Binds,
    span: Span,
) -> Option<pattern::CheckedPattern> {
    let tree = &builder.checker.module().ast;
    let ast::Pattern::Array(items) = tree.patterns[pattern] else {
        unreachable!("only an array pattern is checked here")
    };
    let ty = builder.body.exprs[value].ty;
    let types = &builder.checker.tables.types;
    let semantic_types::Type::Array { element, .. } = types[ty] else {
        // An invalid one was reported, and each copy decides an open one.
        if ty != semantic_types::TypeId::INVALID && !types[ty].is_decided_per_copy() {
            let message = format!(
                "`[ ]` takes apart an array, found `{}`",
                builder.checker.type_text(ty)
            );
            builder
                .checker
                .error(diagnostics::TYPE_MISMATCH, message, span);
        }
        pattern::declare_unknown_names(builder, pattern, binds.visible_from);
        return None;
    };
    let items: Vec<Id<ast::Pattern>> = tree.children.lists.items(items).collect();
    let rest = matches!(
        items.last().map(|&item| &tree.patterns[item]),
        Some(ast::Pattern::Rest)
    );
    let named = (items.len() - usize::from(rest)) as u64;
    // A length each copy decides is checked in each copy.
    let length = types[ty].elements().and_then(|(_, length)| length);
    if let Some(length) = length
        && (named > length || !rest && named < length)
    {
        let message = format!(
            "`{}` has {length} elements, and this pattern names {named}",
            builder.checker.type_text(ty)
        );
        let help = if rest {
            "name fewer"
        } else {
            "name each, or end the pattern with `...`"
        };
        builder.checker.report(
            diagnostics::Diagnostic::new(diagnostics::TYPE_MISMATCH, message)
                .label(builder.checker.current_declaration(), span, "")
                .help(help, Vec::new()),
        );
        pattern::declare_unknown_names(builder, pattern, binds.visible_from);
        return None;
    }
    let mut bindings = Vec::with_capacity(items.len());
    for (position, &item) in items.iter().enumerate() {
        let ast::Pattern::Binding = tree.patterns[item] else {
            continue; // `_` and `...` read nothing
        };
        let item_span = tree.patterns.span(item);
        let element = thir::Expr {
            ty: element,
            kind: thir::ExprKind::Part {
                value,
                place: position as u32,
            },
        };
        let element = builder.body.add(element, item_span);
        let name = ast::Ident { span: item_span };
        bindings.push(pattern::bind(builder, element, binds, name));
    }
    Some(pattern::CheckedPattern {
        test: None,
        bindings,
        matches: pattern::Matches::Every,
    })
}

#[cfg(test)]
mod tests {
    //! Checking arrays: the literals' lengths and entries, temporaries, and
    //! `const` values whose type names a type parameter.

    use crate::testing;

    /// A literal takes its element type and length from the array type it is
    /// given; without one, its first entry's type, and the number of values
    /// its entries give, a spread's too.
    #[test]
    fn literals() {
        let (bodies, reported) = testing::bodies(
            "fn f(a: [2]i32) {
                let b = [1, a..., 4];
                let c: [3]i32 = [1, 2];
                let d: [2]u8 = [1, 2];
                let e = [1u8, 2];
            }",
        );
        assert_eq!(
            reported,
            [(
                "T0001",
                "`[3]i32` needs 3 values, found 2".to_string(),
                "[1, 2]".to_string()
            )]
        );
        assert_eq!(
            bodies,
            [
                "    let b.1 = [4]i32{ 1:i32, (a.0)..., 4:i32 }\n    let c.2 = invalid\n    \
              let d.3 = [2]u8{ 1:u8, 2:u8 }\n    let e.4 = [2]u8{ 1:u8, 2:u8 }\n"
            ]
        );
    }

    /// A temporary is stored where it is computed, and each one a `let`'s
    /// value makes is marked to last with it; one in a plain statement is not.
    /// An array's temporary is indexed and looped over as a variable is.
    #[test]
    fn temporaries() {
        let (bodies, reported) = testing::bodies(
            "fn make() -> [2]i32 { return [1, 2]; }
            fn id(r: &mut i32) -> &mut i32 in r { return r; }
            fn sum(values: &[]i32) -> i32 { return values[0]; }
            fn f() {
                let total = sum(&make());
                let kept = &make();
                let first = make()[0];
                let mut x = 1;
                id(&mut x).* = 2;
                for v in &make() { }
            }",
        );
        assert!(reported.is_empty(), "{reported:?}");
        assert_eq!(
            bodies[3],
            "    let total.1 = call f2(&(kept _.0 = call f0():[2]i32)):i32
    let kept.3 = &(kept _.2 = call f0():[2]i32)
    let first.5 = (kept _.4 = call f0():[2]i32)[at 0:u64]
    let mut x.6 = 1:i32
    (_.7 = call f1(&mut x.6):&mut i32).* = 2:i32
    {
        let _.9 = &(kept _.8 = call f0():[2]i32)
        for _.10 in 0:u64..2:u64 by 1:u64 {
            let v.11 = &_.9.*[at _.10]
        }
    }
"
        );
    }

    /// A `const` value's type may name a type parameter through an array:
    /// each call gives it the type. Only one before the value, as a call
    /// gives those first.
    #[test]
    fn const_array_of_a_type_parameter() {
        let check = |text| {
            let ((), reported) = testing::with_functions(text, |checker, functions| {
                let (definition, name) = functions[0];
                checker.function_type(definition, name);
            });
            reported
        };
        assert_eq!(check("fn Typed(const T: type, const a: [2]T) {}"), []);
        assert_eq!(
            check("fn Typed(const a: [2]T, const T: type) {}"),
            [(
                "P0005",
                "a `const` value's type names only the type parameters before it".to_string(),
                "[2]T".to_string()
            )]
        );
    }
}
