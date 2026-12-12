//! Checking operators: number literals, `as`, unary and binary operators,
//! folded when their operands are constants.

use std::fmt;

use arena::Id;
use bigint::Limbs;
use diagnostics::Diagnostic;
use mir::constant;
use model::editor_facts::FactKind;
use model::semantic_types::Conversion;
use model::semantic_types::Float;
use model::semantic_types::Type;
use model::semantic_types::TypeId;
use model::semantic_types::Types;
use model::thir::Expr;
use model::thir::ExprKind;
use source::Span;
use tree::ast;
use tree::operators::BinaryOp;
use tree::operators::UnaryOp;

use crate::base::builder;
use crate::expression::unsuffixed_literal;

impl builder::ThirBuilder<'_, '_, '_> {
    /// The number literal at `number`, or its negation written at `negated`
    /// (`-128`, which fits `i8` where `128` does not). It takes its suffix's
    /// type, else the type `expected` if it can (`takes_type`), else `i32` or
    /// `f64`. Its type is recorded even when its value does not fit.
    pub(super) fn check_number(
        &mut self,
        number: Span,
        negated: Option<Span>,
        expected: Option<TypeId>,
    ) -> Expr {
        let tree = &self.checker.module().ast;
        let literal = literal::numeric::split(tree.file.slice(number));
        let types = &mut self.checker.tables.types;
        let ty = if literal.suffix.is_empty() {
            match expected {
                Some(ty) if takes_type(&literal, &types[ty]) => ty,
                _ if literal.is_float() => TypeId::F64,
                _ => TypeId::I32,
            }
        } else if let Some(ty) = types.builtin(literal.suffix) {
            ty
        } else {
            let message = format!("unsupported numeric literal suffix `{}`", literal.suffix);
            self.checker
                .error(diagnostics::INVALID_NUMBER_SUFFIX, message, number);
            return Expr::INVALID;
        };
        self.checker.record(number, FactKind::Literal(ty));
        let negative = negated.is_some();
        let value = match self.checker.tables.types[ty] {
            Type::Integer(integer) => {
                let magnitude = literal.integer_value();
                integer.fits(&magnitude, negative).then(|| {
                    let value = Limbs::new(integer.bits, &magnitude);
                    constant::Value::Integer(if negative {
                        bigint::negate(integer.bits, &value)
                    } else {
                        value
                    })
                })
            }
            Type::Float(float) => {
                let value = match float {
                    Float::F32 => literal.float_value::<f32>().map(f64::from),
                    Float::F64 => literal.float_value::<f64>(),
                };
                value.map(|value| {
                    constant::Value::Float(if negative { -value } else { value }.to_bits())
                })
            }
            _ => unreachable!("a number literal's type is a number type"),
        };
        let Some(value) = value else {
            let written = negated.unwrap_or(number);
            let message = format!(
                "literal `{}` does not fit `{}`",
                tree.file.slice(written),
                self.checker.type_text(ty)
            );
            self.checker
                .error(diagnostics::INVALID_NUMBER, message, written);
            return Expr::INVALID;
        };
        Expr {
            ty,
            kind: ExprKind::Constant(value),
        }
    }

    /// `op operand`, written at `span`.
    pub(super) fn check_unary(
        &mut self,
        op: UnaryOp,
        operand: Id<ast::Expr>,
        span: Span,
        expected: Option<TypeId>,
    ) -> Expr {
        let tree = &self.checker.module().ast;
        let operand_span = tree.exprs.span(operand);
        // Only a literal right after `-` is a negative literal: `-(128)`
        // negates `128`, which does not fit `i8`.
        if op == UnaryOp::Negate && matches!(tree.exprs[operand], ast::Expr::Number) {
            return self.check_number(operand_span, Some(span), expected);
        }
        let checked = match op {
            UnaryOp::LogicalNot => self.check_expr(operand, Some(TypeId::BOOL)),
            _ => self.check_expr(operand, expected),
        };
        if checked.ty == TypeId::INVALID {
            return Expr::INVALID;
        }
        let ty = self.checker.tables.types[checked.ty].clone();
        let fits = |types: &Types, ty: TypeId| match op {
            UnaryOp::Negate => types[ty].is_number(),
            UnaryOp::LogicalNot => types[ty] == Type::Bool,
            UnaryOp::BitNot => matches!(types[ty], Type::Integer(_)),
        };
        // On a type each copy decides, each copy decides whether it applies.
        if !ty.is_decided_per_copy() && !fits(&self.checker.tables.types, checked.ty) {
            let diagnostic = self.invalid_operand(op.symbol(), checked.ty, operand, span, fits);
            self.checker.report(diagnostic);
            return Expr::INVALID;
        }
        let result = if op == UnaryOp::LogicalNot {
            TypeId::BOOL
        } else {
            checked.ty
        };
        let kind = match checked.kind {
            ExprKind::Constant(constant) => {
                ExprKind::Constant(crate::fold::operators::unary(op, &ty, &constant))
            }
            kind => ExprKind::Unary {
                op,
                value: self.body.add(Expr { ty: result, kind }, operand_span),
            },
        };
        Expr { ty: result, kind }
    }

    /// `left op right`, written at `span`. The operation has the left
    /// operand's type, and the right operand is converted to it, except that a
    /// shift count keeps its own integer type. The left operand takes the type
    /// the whole expression is expected to have, unless the operator gives a
    /// `bool` from other types (`==`, `<`), and the right operand takes the
    /// left one's.
    pub(super) fn check_binary(
        &mut self,
        op: BinaryOp,
        left_operand: Id<ast::Expr>,
        right_operand: Id<ast::Expr>,
        span: Span,
        expected: Option<TypeId>,
    ) -> Expr {
        let tree = &self.checker.module().ast;
        let (left_span, right_span) = (
            tree.exprs.span(left_operand),
            tree.exprs.span(right_operand),
        );
        let comparison = matches!(
            op,
            BinaryOp::EqualTo
                | BinaryOp::NotEqualTo
                | BinaryOp::LessThan
                | BinaryOp::LessOrEqual
                | BinaryOp::GreaterThan
                | BinaryOp::GreaterOrEqual
        );
        // `none` takes its type from the other operand, so `none == p` is
        // checked as `p == none`: the same result, and `none` does nothing.
        if matches!(op, BinaryOp::EqualTo | BinaryOp::NotEqualTo)
            && matches!(tree.exprs[left_operand], ast::Expr::None)
            && !matches!(tree.exprs[right_operand], ast::Expr::None)
        {
            return self.check_binary(op, right_operand, left_operand, span, expected);
        }
        let left = self.check_expr(left_operand, if comparison { None } else { expected });
        // Comparing with `none` reads only whether a value is held, so the
        // inner type needs no `==`.
        let equality = matches!(op, BinaryOp::EqualTo | BinaryOp::NotEqualTo);
        if equality
            && matches!(
                self.checker.module().ast.exprs[right_operand],
                ast::Expr::None
            )
            && matches!(self.checker.tables.types[left.ty], Type::Optional { .. })
        {
            let case = if op == BinaryOp::EqualTo {
                model::layout::OPTIONAL_NONE
            } else {
                model::layout::OPTIONAL_HOLDS
            };
            return Expr {
                ty: TypeId::BOOL,
                kind: ExprKind::IsCase {
                    value: self.body.add(left, left_span),
                    case,
                },
            };
        }
        // In a constant's value, `false && x` and `true || x` are the left
        // operand: `x` is checked but, as when the program runs, not run.
        let skips_right = self.in_constant
            && matches!(
                (op, &left.kind),
                (
                    BinaryOp::LogicalAnd,
                    ExprKind::Constant(constant::Value::Bool(false))
                ) | (
                    BinaryOp::LogicalOr,
                    ExprKind::Constant(constant::Value::Bool(true))
                )
            );
        let in_constant = self.in_constant;
        self.in_constant = in_constant && !skips_right;
        let right = self.check_binary_right(op, left.ty, left_operand, right_operand, span);
        self.in_constant = in_constant;
        let Some(right) = right else {
            return Expr::INVALID;
        };
        if skips_right {
            return left;
        }
        let ty = if comparison { TypeId::BOOL } else { left.ty };
        // An offset of `none` is an address, which cannot be folded. Values
        // made of parts, and text, are compared when the program runs, part
        // by part, as `==` compares each part's type: a float part is not
        // equal to itself when it is NaN, which equal constants would not show.
        if let (ExprKind::Constant(left_value), ExprKind::Constant(right_value)) =
            (&left.kind, &right.kind)
            && !matches!((op, left_value), (BinaryOp::Add, constant::Value::Null))
            && !matches!(
                left_value,
                constant::Value::Aggregate(_) | constant::Value::Bytes(_)
            )
        {
            let folded = crate::fold::operators::binary(
                op,
                &self.checker.tables.types[left.ty],
                left_value,
                &self.checker.tables.types[right.ty],
                right_value,
            )
            .expect("known traps were reported before folding");
            return Expr {
                ty,
                kind: ExprKind::Constant(folded),
            };
        }
        Expr {
            ty,
            kind: ExprKind::Binary {
                op,
                left: self.body.add(left, left_span),
                right: self.body.add(right, right_span),
            },
        }
    }

    /// Validates `op` and converts its right operand for a checked left type.
    /// `None` means a diagnostic was reported. The caller owns the binary result.
    pub(crate) fn check_binary_right(
        &mut self,
        op: BinaryOp,
        left: TypeId,
        left_operand: Id<ast::Expr>,
        right_operand: Id<ast::Expr>,
        span: Span,
    ) -> Option<Expr> {
        let left_type = self.checker.tables.types[left].clone();
        let shift = matches!(op, BinaryOp::ShiftLeft | BinaryOp::ShiftRight);
        // `rawptr + usize` is the address that many bytes further on.
        let pointer_offset =
            op == BinaryOp::Add && matches!(left_type, Type::RawPointer { target: None });
        let fits = |types: &Types, ty: TypeId| operator_takes(types, op, ty);
        let left_fits = fits(&self.checker.tables.types, left);
        // `==` compares two values of one type, so its right operand is
        // matched to the left one even when that type does not define `==`,
        // but has values. Matching another operator's to a left one it
        // rejects would blame the right one.
        let equality = matches!(op, BinaryOp::EqualTo | BinaryOp::NotEqualTo);
        let right_is_none = matches!(
            self.checker.module().ast.exprs[right_operand],
            ast::Expr::None
        );
        let right = if equality && !left_fits && right_is_none {
            // `none` holds nothing to check: the left operand's error is the
            // one mistake.
            Expr::INVALID
        } else if shift || !left_fits && (!equality || left.gives_no_value()) {
            // Beside a left operand of no known type, the right one's is
            // not known either: a `none` there needs none.
            let unknown = (left == TypeId::INVALID).then_some(TypeId::INVALID);
            self.check_expr(right_operand, unknown)
        } else {
            let right_type = if pointer_offset {
                self.checker.tables.types.usize
            } else {
                left
            };
            let checked = self.check_expr(right_operand, Some(right_type));
            let found = checked.ty;
            match self.coerce(checked, right_operand, right_type) {
                Ok(right) => right,
                Err(mut mismatch) => {
                    let checker = &self.checker;
                    let fixable = unsuffixed_literal(&checker.module().ast, left_operand).filter(
                        |&literal| {
                            takes_type(
                                &literal::numeric::split(literal),
                                &checker.tables.types[found],
                            )
                        },
                    );
                    if let Some(literal) = fixable {
                        // The suffix names the type itself, not an alias.
                        let found = checker.type_text(checker.tables.types.real(found));
                        let help =
                            format!("write `{literal}{found}` to give the left literal that type");
                        mismatch = mismatch.help(help, Vec::new());
                    } else {
                        mismatch = self.help_cast(mismatch, right_operand, found, right_type);
                    }
                    self.checker.report(mismatch);
                    Expr::INVALID
                }
            }
        };
        if left == TypeId::INVALID {
            return None;
        }
        // An error in the right operand does not make the left one fit.
        if !left_fits {
            let mut diagnostic = self.invalid_operand(op.symbol(), left, left_operand, span, fits);
            if equality {
                diagnostic = self.explain_uncompared(diagnostic, left);
            }
            self.checker.report(diagnostic);
            return None;
        }
        if right.ty == TypeId::INVALID {
            return None;
        }
        let right_span = self.checker.module().ast.exprs.span(right_operand);
        let right_type = &self.checker.tables.types[right.ty];
        if shift && !matches!(right_type, Type::Integer(_)) && !right_type.is_decided_per_copy() {
            let count = self.checker.type_text(right.ty);
            let message = format!("a shift count must be an integer, found `{count}`");
            let types = &self.checker.tables.types;
            let diagnostic = self.type_error(
                diagnostics::INVALID_OPERATION,
                message,
                right_span,
                right_operand,
                right.ty,
                |ty| matches!(types[ty], Type::Integer(_)),
            );
            self.checker.report(diagnostic);
            return None;
        }
        if let ExprKind::Constant(value) = &right.kind
            && let Some(message) =
                crate::fold::operators::known_trap(op, &left_type, right_type, value)
        {
            self.checker
                .error(diagnostics::INVALID_OPERATION, message, right_span);
            return None;
        }
        Some(right)
    }

    /// The error for `op` in the expression at `span` applied to `operand`
    /// of the type `ty`, which `fits` rejects.
    fn invalid_operand(
        &self,
        op: &str,
        ty: TypeId,
        operand: Id<ast::Expr>,
        span: Span,
        fits: impl Fn(&Types, TypeId) -> bool,
    ) -> Diagnostic {
        let message = self.invalid_operand_message(op, ty);
        let types = &self.checker.tables.types;
        self.type_error(
            diagnostics::INVALID_OPERATION,
            message,
            span,
            operand,
            ty,
            |ty| fits(types, ty),
        )
    }

    /// `diagnostic`, which says `==` cannot compare a value of the type
    /// `ty`, with why: the part that does not define `==`, and the path that
    /// reaches it in the value. The note stays true once a type can define
    /// `==`; only the help would change.
    pub(crate) fn explain_uncompared(&self, diagnostic: Diagnostic, ty: TypeId) -> Diagnostic {
        let Some((path, part)) = uncompared_part(&self.checker.tables.types, ty) else {
            return diagnostic;
        };
        let part = self.checker.type_text(part);
        if path.is_empty() {
            return diagnostic.note(format!("`{part}` does not define `==`"));
        }
        let note = format!("its part `{path}` is of the type `{part}`, which does not define `==`");
        let help = "compare the parts that can be compared, one by one";
        diagnostic.note(note).help(help, Vec::new())
    }

    /// The message for the operator `op` used on a value of the type `ty`,
    /// which it does not apply to.
    pub(crate) fn invalid_operand_message(&self, op: &str, ty: TypeId) -> String {
        format!(
            "operator `{op}` cannot be applied to `{}`",
            self.checker.type_text(ty)
        )
    }

    /// `value as ty`, written at `span`: `value` as a value of the type
    /// `ty`, which its type converts to with `as` or without it
    /// (`Types::conversion`). A number literal takes the type `ty` if it
    /// can, so `300 as u8` is an error.
    pub(super) fn check_cast(
        &mut self,
        value: Id<ast::Expr>,
        ty: Id<ast::Type>,
        span: Span,
    ) -> Expr {
        let to = self.checker.resolve_value_type(ty);
        let checked = self.check_expr(value, Some(to));
        if checked.ty == TypeId::INVALID || to == TypeId::INVALID {
            return Expr::INVALID;
        }
        let value_span = self.checker.module().ast.exprs.span(value);
        let found = checked.ty;
        let conversion = self.checker.tables.types.conversion(found, to);
        if let Some(converted) = self.convert(checked, value_span, to, conversion) {
            return converted;
        }
        let (found_text, to_text) = self.checker.type_texts(found, to);
        let message = format!("`{found_text}` cannot be converted to `{to_text}`");
        let types = &self.checker.tables.types;
        let diagnostic = self.type_error(
            diagnostics::INVALID_CAST,
            message,
            span,
            value,
            found,
            |ty| types.conversion(ty, to) != Conversion::Refused,
        );
        self.checker.report(diagnostic);
        Expr::INVALID
    }
}

/// Whether a number literal without a suffix can have the type `ty`: an
/// integer literal any number type, a decimal float literal a float type.
/// Hexadecimal, octal and binary literals are never floats.
fn takes_type(literal: &literal::numeric::Literal, ty: &Type) -> bool {
    match ty {
        Type::Integer(_) => !literal.is_float(),
        Type::Float(_) => literal.base == 10,
        _ => false,
    }
}

/// Whether the binary operator `op` applies to a left operand of the type
/// `ty`: `==` and a `match` pattern's value compare alike. On a type each
/// copy decides, each copy decides whether it applies.
pub(crate) fn operator_takes(types: &Types, op: BinaryOp, ty: TypeId) -> bool {
    let operand = &types[ty];
    if operand.is_decided_per_copy() {
        return true;
    }
    match op {
        BinaryOp::Add => {
            operand.is_number() || matches!(operand, Type::RawPointer { target: None })
        }
        BinaryOp::Subtract
        | BinaryOp::Multiply
        | BinaryOp::Divide
        | BinaryOp::Remainder
        | BinaryOp::LessThan
        | BinaryOp::LessOrEqual
        | BinaryOp::GreaterThan
        | BinaryOp::GreaterOrEqual => operand.is_number(),
        BinaryOp::ShiftLeft
        | BinaryOp::ShiftRight
        | BinaryOp::BitAnd
        | BinaryOp::BitOr
        | BinaryOp::BitXor => matches!(operand, Type::Integer(_)),
        BinaryOp::EqualTo | BinaryOp::NotEqualTo => uncompared_part(types, ty).is_none(),
        BinaryOp::LogicalAnd | BinaryOp::LogicalOr => *operand == Type::Bool,
    }
}

/// The first part of a value of the type `ty` that `==` cannot compare,
/// with the path that reaches it (`.0`, `[_]`, `?`, `.*`, joined), or the type
/// itself with an empty path: `None` when `==` compares the type. A tuple,
/// an array, a slice, an optional or a reference compares when every part
/// does; `&str` and `&cstr` compare by content; a number, `bool` or raw
/// pointer compares; another type does not define `==`. A type each
/// copy decides, each copy decides.
fn uncompared_part(types: &Types, ty: TypeId) -> Option<(String, TypeId)> {
    // A step becomes text only on the way back from a part that does not
    // compare, so a type that compares, the common case, builds none.
    let within = |step: &dyn fmt::Display, part: TypeId| {
        uncompared_part(types, part).map(|(path, found)| (format!("{step}{path}"), found))
    };
    match &types[ty] {
        Type::Tuple { parts } => (parts.iter().enumerate())
            .find_map(|(place, &part)| within(&format_args!(".{place}"), part)),
        &Type::Array { element, .. } | &Type::Slice { element, .. } => within(&"[_]", element),
        &Type::Optional { value } => within(&"?", value),
        &Type::Reference { target, .. } => within(&".*", target),
        Type::Str | Type::CString => None,
        found if found.is_decided_per_copy() || found.compares_held() => None,
        _ => Some((String::new(), types.real(ty))),
    }
}

#[cfg(test)]
mod tests {
    //! `==` on values made of parts.

    use crate::testing;

    /// A tuple, an array and an optional compare when every part does, at
    /// any depth, beside `none` too.
    #[test]
    fn parts_that_compare() {
        let text = "fn f(a: (i32, [2]?bool), b: ?(u8, *i32)) -> bool {\n\
                    let empty: ?(u8, *i32) = none;\n\
                    return a == a && a != a && b == none && b == empty && none != b;\n\
                    }\n\
                    fn g(r: &i32, m: &mut (i32, bool)) -> bool {\n\
                    return r == r && m != m && (r, 1) == (r, 1);\n\
                    }";
        let (_, reported) = testing::bodies(text);
        assert_eq!(reported, []);
    }

    /// A slice, `&str` and `&cstr` compare by content.
    #[test]
    fn slices_and_text_compare() {
        let text = "fn f(a: &[]i32, b: &mut [](u8, bool), s: &str, c: &cstr) -> bool {\n\
                    return a == a && b != b && s == \"x\" && c == c\"y\" && c != c;\n\
                    }";
        let (_, reported) = testing::bodies(text);
        assert_eq!(reported, []);
    }

    /// Comparing with `none` asks only whether a value is held, so the inner
    /// type needs no `==`.
    #[test]
    fn none_beside_a_part_that_does_not_compare() {
        let text = "struct P { x: i32 }\n\
                    fn f(maybe: ?P) -> bool {\n\
                    return maybe == none && none == maybe && maybe != none;\n\
                    }";
        let (_, reported) = testing::bodies(text);
        assert_eq!(reported, []);
    }

    /// One part that does not define `==`, at any depth, refuses the whole
    /// type, left of a `none` or of a right operand with its own error too.
    #[test]
    fn a_part_that_does_not_compare() {
        let text = "struct P { x: i32 }\n\
                    fn f(p: P, maybe: ?P, rows: [1](i32, P)) {\n\
                    let e = &p == &p;\n\
                    let a = maybe == maybe;\n\
                    let b = rows != rows;\n\
                    let c = (p, 1) == (p, true);\n\
                    let d = (1, 2) < (1, 2);\n\
                    }";
        let (_, reported) = testing::bodies(text);
        let expected = testing::reported(&[
            (
                "T0004",
                "operator `==` cannot be applied to `&P`",
                "&p == &p",
            ),
            (
                "T0004",
                "operator `==` cannot be applied to `?P`",
                "maybe == maybe",
            ),
            (
                "T0004",
                "operator `!=` cannot be applied to `[1](i32, P)`",
                "rows != rows",
            ),
            (
                "T0001",
                "mismatched types: expected `i32`, found `bool`",
                "true",
            ),
            (
                "T0004",
                "operator `==` cannot be applied to `(P, i32)`",
                "(p, 1) == (p, true)",
            ),
            (
                "T0004",
                "operator `<` cannot be applied to `(i32, i32)`",
                "(1, 2) < (1, 2)",
            ),
        ]);
        assert_eq!(reported, expected);
    }
}
