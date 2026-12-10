//! Checking operators: number literals, `as`, unary and binary operators,
//! folded when their operands are constants.

use arena::Id;
use bigint::Limbs;
use mir::constant;
use model::editor_facts::FactKind;
use model::semantic_types::Conversion;
use model::semantic_types::Float;
use model::semantic_types::Type;
use model::semantic_types::TypeId;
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
        let fits = |ty: &Type| match op {
            UnaryOp::Negate => ty.is_number(),
            UnaryOp::LogicalNot => *ty == Type::Bool,
            UnaryOp::BitNot => matches!(ty, Type::Integer(_)),
        };
        // On a type each copy decides, each copy decides whether it applies.
        if !ty.is_decided_per_copy() && !fits(&ty) {
            return self.report_invalid_operand(op.symbol(), checked.ty, operand, span, fits);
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
        // An offset of `none` is an address, which cannot be folded.
        if let (ExprKind::Constant(left_value), ExprKind::Constant(right_value)) =
            (&left.kind, &right.kind)
            && !matches!((op, left_value), (BinaryOp::Add, constant::Value::Null))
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
        let fits = |ty: &Type| operator_takes(op, ty);
        let left_fits = fits(&left_type);
        // Matching the right operand to a left one the operator rejects would
        // blame the right one.
        let right = if shift || !left_fits {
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
        if left == TypeId::INVALID || right.ty == TypeId::INVALID {
            return None;
        }
        if !left_fits {
            self.report_invalid_operand(op.symbol(), left, left_operand, span, fits);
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

    /// Reports `op` in the expression at `span` applied to `operand` of the
    /// type `ty`, which `fits` rejects.
    pub(super) fn report_invalid_operand(
        &mut self,
        op: &str,
        ty: TypeId,
        operand: Id<ast::Expr>,
        span: Span,
        fits: impl Fn(&Type) -> bool,
    ) -> Expr {
        let message = self.invalid_operand_message(op, ty);
        let types = &self.checker.tables.types;
        let diagnostic = self.type_error(
            diagnostics::INVALID_OPERATION,
            message,
            span,
            operand,
            ty,
            |ty| fits(&types[ty]),
        );
        self.checker.report(diagnostic);
        Expr::INVALID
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
            |ty| types.conversion(ty, to) != Conversion::Never,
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
pub(crate) fn operator_takes(op: BinaryOp, ty: &Type) -> bool {
    if ty.is_decided_per_copy() {
        return true;
    }
    match op {
        BinaryOp::Add => ty.is_number() || matches!(ty, Type::RawPointer { target: None }),
        BinaryOp::Subtract
        | BinaryOp::Multiply
        | BinaryOp::Divide
        | BinaryOp::Remainder
        | BinaryOp::LessThan
        | BinaryOp::LessOrEqual
        | BinaryOp::GreaterThan
        | BinaryOp::GreaterOrEqual => ty.is_number(),
        BinaryOp::ShiftLeft
        | BinaryOp::ShiftRight
        | BinaryOp::BitAnd
        | BinaryOp::BitOr
        | BinaryOp::BitXor => matches!(ty, Type::Integer(_)),
        BinaryOp::EqualTo | BinaryOp::NotEqualTo => {
            ty.is_number() || matches!(ty, Type::Bool | Type::RawPointer { .. })
        }
        BinaryOp::LogicalAnd | BinaryOp::LogicalOr => *ty == Type::Bool,
    }
}
