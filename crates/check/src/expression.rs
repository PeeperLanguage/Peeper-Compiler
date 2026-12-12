//! Checking expressions into THIR. Each expression gets its type, and an
//! operation on values known at compile time is folded to its value.

mod borrows;
mod literals;
mod names;
pub(crate) mod operators;
mod places;

use arena::Id;
use diagnostics::Code;
use diagnostics::Diagnostic;
use diagnostics::fix::Fix;
use mir::constant;
use model::semantic_types::CheckedConstant;
use model::semantic_types::Constant;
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
use crate::conformance::Conformance;

/// The value of a constant as an expression: each copy's, when only its
/// type is known.
pub(crate) fn constant_expr(constant: Option<CheckedConstant>) -> Expr {
    match constant {
        Some(CheckedConstant::Known(Constant { ty, value })) => Expr {
            ty,
            kind: ExprKind::Constant(value),
        },
        Some(CheckedConstant::PerCopy(ty)) => Expr {
            ty,
            kind: ExprKind::Undecided,
        },
        None => Expr::INVALID,
    }
}

impl builder::ThirBuilder<'_, '_, '_> {
    /// `expression` (`check_expr`), added to the body.
    pub(crate) fn add_expr(
        &mut self,
        expression: Id<ast::Expr>,
        expected: Option<TypeId>,
    ) -> Id<Expr> {
        let checked = self.check_expr(expression, expected);
        self.body
            .add(checked, self.checker.module().ast.exprs.span(expression))
    }

    /// Whether `value` gives no value, as a call of a function without a
    /// result does, or a `return`, after reporting that it has none to
    /// `purpose`.
    pub(crate) fn reports_no_value(&mut self, value: Id<Expr>, purpose: &str) -> bool {
        if !self.body.exprs[value].ty.gives_no_value() {
            return false;
        }
        let span = self.body.exprs.span(value);
        let message = format!("this expression has no value to {purpose}");
        self.checker
            .error(diagnostics::INVALID_OPERATION, message, span);
        true
    }

    /// `expression` (`check_required`), added to the body.
    pub(crate) fn add_required(&mut self, expression: Id<ast::Expr>, ty: TypeId) -> Id<Expr> {
        let checked = self.check_required(expression, ty);
        self.body
            .add(checked, self.checker.module().ast.exprs.span(expression))
    }

    /// `expr`, checked from `expression`, as a value of the type `to`, which
    /// its type converts to without `as` (`Types::conversion`), else the
    /// mismatch to report. An error already reported on either side gives an
    /// invalid expression and nothing to report.
    fn coerce(
        &mut self,
        expr: Expr,
        expression: Id<ast::Expr>,
        to: TypeId,
    ) -> Result<Expr, Diagnostic> {
        let span = self.checker.module().ast.exprs.span(expression);
        let found = match self.convert_implicitly(expr, span, to) {
            Ok(converted) => return Ok(converted),
            Err(found) => found,
        };
        let message = self.mismatch_message(to, found);
        let types = &self.checker.tables.types;
        Err(self.type_error(
            diagnostics::TYPE_MISMATCH,
            message,
            span,
            expression,
            found,
            |ty| {
                matches!(
                    types.conversion(ty, to),
                    Conversion::Same | Conversion::Implicit(_)
                )
            },
        ))
    }

    /// `expr`, written at `span`, as a value of the type `to`, which its
    /// type converts to without `as` (`Types::conversion`); else `Err` with
    /// its type, which does not. An error already reported on either side
    /// gives an invalid expression.
    pub(crate) fn convert_implicitly(
        &mut self,
        expr: Expr,
        span: Span,
        to: TypeId,
    ) -> Result<Expr, TypeId> {
        if expr.ty == TypeId::INVALID || to == TypeId::INVALID {
            return Ok(Expr::INVALID);
        }
        if expr.ty == to {
            return Ok(expr); // most values already have the type: skip the lookup
        }
        let found = expr.ty;
        let conversion = self.checker.tables.types.conversion(found, to);
        if !matches!(conversion, Conversion::NeedsCast(_))
            && let Some(converted) = self.convert(expr, span, to, conversion)
        {
            return Ok(converted);
        }
        Err(found)
    }

    /// The message for a value of the type `found` where one of `expected`
    /// is needed.
    pub(crate) fn mismatch_message(&self, expected: TypeId, found: TypeId) -> String {
        let (expected, found) = self.checker.type_texts(expected, found);
        format!("mismatched types: expected `{expected}`, found `{found}`")
    }

    /// `mismatch`, made by `coerce` for `expression` of the type `found`,
    /// with a guess that converts it with `as` when only `as` converts it to
    /// `to`. Its callers add it, not `coerce`: a mismatched left literal has
    /// a better fix, which keeps the value (`1i64 + x`).
    fn help_cast(
        &self,
        mismatch: Diagnostic,
        expression: Id<ast::Expr>,
        found: TypeId,
        to: TypeId,
    ) -> Diagnostic {
        let types = &self.checker.tables.types;
        if !matches!(types.conversion(found, to), Conversion::NeedsCast(_)) {
            return mismatch;
        }
        // The type itself, as an alias's text is not a type to write.
        let target = self.checker.type_text(types.real(to));
        let suffix = format!(" as {target}");
        let fixes = self.append_fixes(expression, &suffix, Precedence::Cast);
        let help = format!("add `as {target}` to convert, which can change the value");
        mismatch.guess(help, fixes)
    }

    /// `expr`, written at `span`, as a value of the type `to` by
    /// `conversion` (`Types::conversion`): given the type, converted (folded
    /// when it is a constant), lent again as a `&`, or made an interface.
    /// `None` when it never converts.
    pub(crate) fn convert(
        &mut self,
        expr: Expr,
        span: Span,
        to: TypeId,
        conversion: Conversion,
    ) -> Option<Expr> {
        let kind = match conversion {
            Conversion::Same => expr.kind,
            Conversion::Implicit(cast) | Conversion::NeedsCast(cast) => match expr.kind {
                ExprKind::Constant(constant) => {
                    let types = &self.checker.tables.types;
                    ExprKind::Constant(crate::fold::conversions::convert(
                        cast,
                        &types[expr.ty],
                        &types[to],
                        &constant,
                    ))
                }
                _ => ExprKind::Convert(self.body.add(expr, span)),
            },
            Conversion::Undecided => ExprKind::Convert(self.body.add(expr, span)),
            Conversion::Reborrow => return Some(self.reborrow(expr, span, to)),
            Conversion::ToInterface => return Some(self.interface_conversion(expr, span, to)),
            Conversion::ToOptional => {
                let Type::Optional { value } = self.checker.tables.types[to] else {
                    unreachable!("a value is held only by an optional")
                };
                let held = self.checker.tables.types.conversion(expr.ty, value);
                let held = self.convert(expr, span, value, held)?;
                ExprKind::Variant {
                    case: model::layout::OPTIONAL_HOLDS,
                    payload: Some(self.body.add(held, span)),
                }
            }
            Conversion::FromNever => ExprKind::Convert(self.body.add(expr, span)),
            Conversion::Refused => return None,
        };
        Some(Expr { ty: to, kind })
    }

    /// Check conformance for either interface conversion. An own check has
    /// no method table when it only checked signatures, and is not lowered.
    fn interface_conversion(&mut self, expr: Expr, span: Span, to: TypeId) -> Expr {
        let types = &self.checker.tables.types;
        let (target, interface, share_mutable) = match (&types[expr.ty], &types[to]) {
            (_, Type::Interface { .. }) => (expr.ty, to, false),
            (
                &Type::Reference {
                    mutable: from_mutable,
                    target,
                },
                &Type::InterfaceReference { mutable, interface },
            ) => (target, interface, from_mutable && !mutable),
            _ => unreachable!("a reference converts to an interface reference"),
        };
        let implementation = match self.checker.interface_conformance(
            target,
            interface,
            span,
            self.defers_function_copies(),
        ) {
            None => return Expr::INVALID, // reported
            Some(Conformance::SignatureOnly) => {
                return Expr {
                    ty: to,
                    kind: ExprKind::Undecided,
                };
            }
            Some(Conformance::Implemented(id)) => id,
        };
        let reference = if to == interface {
            self.owned_interface_reference(expr, span)
        } else if share_mutable {
            // A `&mut T` made a `&I` is lent as `&T`, so it can be lent twice.
            let shared = self.checker.tables.types.intern(Type::Reference {
                mutable: false,
                target,
            });
            let expr = self.reborrow(expr, span, shared);
            self.body.add(expr, span)
        } else {
            let reference = self.body.add(expr, span);
            self.reborrow_in_place(reference);
            reference
        };
        Expr {
            ty: to,
            kind: ExprKind::ToInterface {
                reference,
                implementation,
            },
        }
    }

    /// Move a struct into the hidden place an owned interface views through
    /// a `&mut` reference. A binding or assignment can extend that place.
    fn owned_interface_reference(&mut self, expr: Expr, span: Span) -> Id<Expr> {
        let target = expr.ty;
        let variable = self.add_hidden_variable(target, true, span);
        let value = self.body.add(expr, span);
        let kind = ExprKind::Temporary {
            variable,
            value,
            kept_by: None,
        };
        let stored = self.body.add(Expr { ty: target, kind }, span);
        let ty = (self.checker.tables.types).intern(Type::Reference {
            mutable: true,
            target,
        });
        let reference = Expr {
            ty,
            kind: ExprKind::Borrow(stored),
        };
        self.body.add(reference, span)
    }

    /// The THIR of `expression`, as a value of the type `ty`, or that
    /// converts to it without `as` (`coerce`); a mismatch is reported.
    pub(crate) fn check_required(&mut self, expression: Id<ast::Expr>, ty: TypeId) -> Expr {
        let checked = self.check_expr(expression, Some(ty));
        self.require(checked, expression, ty)
    }

    /// The THIR of `expression`, not yet added to the body, so that a folded
    /// operation leaves no nodes for its operands. `expected` is the type a
    /// number literal without a suffix takes, if any; the value may have
    /// another type.
    #[deny(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants
    )]
    pub(crate) fn check_expr(
        &mut self,
        expression: Id<ast::Expr>,
        expected: Option<TypeId>,
    ) -> Expr {
        // A long chain of operators, calls or parentheses is a deep recursion.
        source::grow_stack(|| {
            let tree = &self.checker.module().ast;
            let span = tree.exprs.span(expression);
            // Where a `?T` is expected, a value is a `T`, made one by
            // `Conversion::ToOptional`; only `none` is the optional itself.
            let mut expected = expected;
            if !matches!(
                tree.exprs[expression],
                ast::Expr::None | ast::Expr::Parentheses(_)
            ) {
                while let Some(Type::Optional { value }) =
                    expected.map(|ty| &self.checker.tables.types[ty])
                {
                    expected = Some(*value);
                }
            }
            match tree.exprs[expression] {
                ast::Expr::ArrayLiteral(entries) => {
                    crate::concepts::arrays::check_array_literal(self, entries, expected, span)
                }
                ast::Expr::Tuple(parts) => {
                    crate::concepts::tuples::check_tuple_literal(self, parts, expected, span)
                }
                ast::Expr::CaseTest { value, case } => {
                    crate::concepts::enums::check_case_test(self, value, case)
                }
                ast::Expr::Char { .. } => crate::concepts::chars::check_char_literal(self, span),
                ast::Expr::OrElse { value, fallback } => {
                    crate::concepts::optionals::check_or_else(self, value, fallback)
                }
                ast::Expr::Pipe { value, target } => {
                    crate::concepts::pipes::check_pipe(self, value, target, span)
                }
                ast::Expr::Return(value) => {
                    crate::concepts::leaving::check_return(self, value, span)
                }
                ast::Expr::Panic(message) => crate::concepts::leaving::check_panic(self, message),
                ast::Expr::Break => {
                    crate::concepts::leaving::check_jump(self, ExprKind::Break, span)
                }
                ast::Expr::Continue => {
                    crate::concepts::leaving::check_jump(self, ExprKind::Continue, span)
                }
                ast::Expr::Block(block) => {
                    let block = self.check_block(block);
                    let ty = if self.block_leaves(block) {
                        TypeId::NEVER
                    } else {
                        TypeId::VOID
                    };
                    Expr {
                        ty,
                        kind: ExprKind::Block(block),
                    }
                }
                ast::Expr::Print { newline, values } => {
                    crate::concepts::printing::check_print(self, newline, values, span)
                }
                ast::Expr::Range(written) => {
                    crate::concepts::ranges::check_range(self, written, span, expected)
                }
                ast::Expr::RawAddress(place) => {
                    crate::concepts::raw_pointers::check_raw_address(self, place, span)
                }
                ast::Expr::StructLiteral { fields } => {
                    crate::concepts::structs::check_struct_literal(self, fields, span, expected)
                }
                // The path names the literal's type, or an enum case the
                // literal is the payload of.
                ast::Expr::TypedLiteral { path, literal } => {
                    let written = tree.types.span(path);
                    let ty = if let ast::Type::Path(_) = tree.types[path] {
                        match self.checker.resolve_path(path) {
                            None => TypeId::INVALID, // reported
                            Some(resolved @ (model::thir::Symbol::Case { .. }, _, _)) => {
                                let Some((model::thir::Symbol::Case { place, .. }, Some(owner))) =
                                    self.checker.as_value_path(path, resolved)
                                else {
                                    // Reported; its fields still are checked.
                                    return self.check_expr(literal, Some(TypeId::INVALID));
                                };
                                return crate::concepts::enums::check_case_payload(
                                    self, owner, place, written, literal, span,
                                );
                            }
                            Some((symbol, _, arguments)) => {
                                let named = self.checker.path_type(path, symbol, arguments);
                                self.checker.value_type_at(named, written)
                            }
                        }
                    } else {
                        self.checker.resolve_value_type(path)
                    };
                    self.check_expr(literal, Some(ty))
                }
                ast::Expr::PathValue { path, value } => {
                    crate::concepts::enums::check_variant_literal(self, path, value, span)
                }
                ast::Expr::Name => {
                    let symbol = self.resolve(span);
                    self.check_symbol_value(symbol, span)
                }
                ast::Expr::Number => self.check_number(span, None, expected),
                ast::Expr::Parentheses(inner) => self.check_expr(inner, expected),
                ast::Expr::Unary { op, value } => self.check_unary(op, value, span, expected),
                ast::Expr::Binary { op, left, right } => {
                    self.check_binary(op, left, right, span, expected)
                }
                ast::Expr::Invalid => Expr::INVALID, // the parser reported it
                // Only an argument that takes a type reads one.
                ast::Expr::Type(ty) => {
                    let message = format!("`{}` is a type, not a value", tree.file.slice(span));
                    let mut diagnostic = Diagnostic::new(diagnostics::INVALID_OPERATION, message)
                        .label(self.checker.current_declaration(), span, "");
                    // `*p` of a variable `p` reads as C's dereference, which
                    // is written `p.*`.
                    if let ast::Type::Pointer {
                        target: Some(target),
                    } = tree.types[ty]
                        && let ast::Type::Name = tree.types[target]
                        && let name = tree.file.slice(tree.types.span(target))
                        && self.innermost.contains_key(name)
                    {
                        let help = format!("write `{name}.*` to use the value `{name}` points to");
                        diagnostic = diagnostic.help(help, Vec::new());
                    }
                    self.checker.report(diagnostic);
                    Expr::INVALID
                }
                // A function as a value is refused, so a type's arguments
                // before it are needed only by a case.
                ast::Expr::Path(path) => match self.checker.resolve_value_path(path) {
                    Some((model::thir::Symbol::Case { place, .. }, Some(owner))) => {
                        crate::concepts::enums::check_case_value(self, owner, place, span)
                    }
                    found => self.check_symbol_value(found.map(|(symbol, _)| symbol), span),
                },
                ast::Expr::Call {
                    callee,
                    type_arguments,
                    arguments,
                } => {
                    let arguments: Vec<Id<ast::Expr>> =
                        tree.children.lists.items(arguments).collect();
                    self.check_call(callee, type_arguments, &arguments, span)
                }
                ast::Expr::Selector { value, field } => self.check_field(value, field),
                ast::Expr::Spread(values) => {
                    self.add_expr(values, None); // for its own errors
                    let message = "`...` spreads into an array literal or a `...` parameter";
                    self.checker
                        .error(diagnostics::INVALID_OPERATION, message, span);
                    Expr::INVALID
                }
                ast::Expr::Index { value, index } => self.check_index(value, index, span),
                ast::Expr::Dereference(value) => self.check_dereference(value, span),
                ast::Expr::Reference { mutable, value } => {
                    self.check_reference(mutable, value, span, expected)
                }
                ast::Expr::None => self.check_none(span, expected),
                ast::Expr::Bool(value) => Expr {
                    ty: TypeId::BOOL,
                    kind: ExprKind::Constant(constant::Value::Bool(value)),
                },
                ast::Expr::String(kind) => {
                    let ty = match kind {
                        ast::StringKind::Plain => TypeId::STR,
                        ast::StringKind::C => TypeId::CSTR,
                    };
                    self.string_literal(span, ty)
                }
                ast::Expr::Cast { value, ty } => self.check_cast(value, ty, span),
            }
        })
    }

    /// The expression `&value`, or `&mut value` when `mutable`, at `span`.
    fn check_reference(
        &mut self,
        mutable: bool,
        value: Id<ast::Expr>,
        span: Span,
        expected: Option<TypeId>,
    ) -> Expr {
        let tree = &self.checker.module().ast;
        if let ast::Expr::Index { index, .. } = tree.exprs[value]
            && tree.written_range(index).is_some()
        {
            return self.check_slice(mutable, value);
        }
        // `&5` where a `&i64` is wanted lends an `i64`, and `&[5]` where a
        // `&[]i64` is wanted an array of `i64`s.
        let target = expected.and_then(|ty| {
            let types = &self.checker.tables.types;
            let slice = matches!(types[ty], Type::Slice { .. });
            types[ty].pointee().or(slice.then_some(ty))
        });
        let place = self.add_expr(value, target);
        // A constant has no storage: each use is a new value, so a
        // write through the reference would not change it.
        let named = tree.unparenthesized(value);
        if mutable
            && let ast::Expr::Name | ast::Expr::Path(_) = tree.exprs[named]
            && let ExprKind::Constant(_) = self.body.exprs[place].kind
        {
            let name = tree.file.slice(tree.exprs.span(named));
            let message = format!("cannot mutably borrow constant `{name}`");
            self.checker
                .error(diagnostics::CONSTANT_REASSIGNMENT, message, span);
            return Expr::INVALID;
        }
        // `len` has no storage either.
        if mutable
            && let ast::Expr::Selector { .. } = tree.exprs[named]
            && let Some(message) = self.fixed_length(place)
        {
            self.checker
                .error(diagnostics::INVALID_ASSIGNMENT, message, span);
            return Expr::INVALID;
        }
        self.check_borrow(mutable, place)
    }

    /// `checked`, from `expression`, as a value of the type `ty` (`coerce`);
    /// a mismatch is reported, with a guess that adds `as` when only `as`
    /// converts it.
    pub(crate) fn require(&mut self, checked: Expr, expression: Id<ast::Expr>, ty: TypeId) -> Expr {
        let found = checked.ty;
        self.coerce(checked, expression, ty)
            .unwrap_or_else(|mismatch| {
                let mismatch = self.help_cast(mismatch, expression, found, ty);
                self.checker.report(mismatch);
                Expr::INVALID
            })
    }

    /// The error `message` with `code` at `span`, for `operand` of the type
    /// `found`, which is not what is needed there. When `found` is a
    /// reference to a value of a type `accepts` takes, it helps to read that
    /// value with `.*`. An error that a value's type is not one its place
    /// takes is made here, so each such error gets the same help.
    pub(crate) fn type_error(
        &self,
        code: Code,
        message: String,
        span: Span,
        operand: Id<ast::Expr>,
        found: TypeId,
        accepts: impl Fn(TypeId) -> bool,
    ) -> Diagnostic {
        let diagnostic =
            Diagnostic::new(code, message).label(self.checker.current_declaration(), span, "");
        // Not a raw pointer's: it may be `none`, so `.*` is no safe fix.
        let Type::Reference { target, .. } = self.checker.tables.types[found] else {
            return diagnostic;
        };
        if !accepts(target) {
            return diagnostic;
        }
        let fixes = self.append_fixes(operand, ".*", Precedence::Call);
        diagnostic.help("add `.*` to use the value it points to", fixes)
    }

    /// The fixes that write `suffix`, an operator of the precedence
    /// `precedence`, after `operand`, in parentheses when it would join only
    /// the operand's last part: `&n.*` reads `n`, so `&n` needs `(&n).*`.
    fn append_fixes(
        &self,
        operand: Id<ast::Expr>,
        suffix: &str,
        precedence: Precedence,
    ) -> Vec<Fix> {
        let tree = &self.checker.module().ast;
        let span = tree.exprs.span(operand);
        let insert = |at: u32, new_text: String| Fix {
            at: Origin {
                owner: Owner::Declaration(self.checker.current_declaration()),
                span: Span { start: at, end: at },
            },
            new_text,
        };
        if tree.exprs[operand].precedence() >= precedence {
            vec![insert(span.end, suffix.to_string())]
        } else {
            vec![
                insert(span.start, "(".to_string()),
                insert(span.end, format!("){suffix}")),
            ]
        }
    }
}

/// The text of `expression` if it is a number literal without a suffix.
pub(crate) fn unsuffixed_literal(tree: &ast::Tree, expression: Id<ast::Expr>) -> Option<&str> {
    let text = tree.file.slice(tree.exprs.span(expression));
    let number = matches!(tree.exprs[expression], ast::Expr::Number);
    (number && literal::numeric::split(text).suffix.is_empty()).then_some(text)
}
