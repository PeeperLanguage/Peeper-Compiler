//! Checking `let` and `const` statements: the variable or constant each
//! declares, and its value.

use arena::Id;
use diagnostics::Diagnostic;

use model::semantic_types;
use model::thir;
use source::Span;
use tree::ast;

use crate::base::builder;

impl builder::ThirBuilder<'_, '_, '_> {
    /// `let mut name: ty = value;`. The variable is declared after its value is
    /// checked, so the value cannot use it, and is visible from
    /// `visible_from` (`thir::Variable::visible_from`).
    pub(crate) fn check_let_statement(
        &mut self,
        mutable: bool,
        name: ast::Ident,
        ty: Option<Id<ast::Type>>,
        value: Option<Id<ast::Expr>>,
        visible_from: Option<u32>,
    ) -> thir::Stmt {
        let declared = ty.map(|ty| self.checker.resolve_value_type(ty));
        let initialized = value.is_some();
        let (ty, value) = match (declared, value) {
            (Some(ty), value) => (ty, value.map(|value| self.add_required(value, ty))),
            (None, Some(value)) => {
                let value = self.add_expr(value, None);
                let ty = self.body.exprs[value].ty;
                if ty == semantic_types::TypeId::VOID {
                    let span = self.body.exprs.span(value);
                    let message = "this expression has no value to bind";
                    self.checker
                        .error(diagnostics::INVALID_OPERATION, message, span);
                    (semantic_types::TypeId::INVALID, None)
                } else {
                    (ty, Some(value))
                }
            }
            (None, None) => {
                let text = name.text(&self.checker.module().ast.file);
                let message = format!("`{text}` needs a type or a value");
                self.checker
                    .error(diagnostics::MISSING_TYPE, message, name.span);
                (semantic_types::TypeId::INVALID, None)
            }
        };
        let declared_variable = thir::Variable {
            ty,
            mutable,
            initialized,
            scope: self.block,
            visible_from: None,
            name: Some(name.text(&self.checker.module().ast.file).into()),
        };
        let text = name.text(&self.checker.module().ast.file);
        if let Some(&position) = self.innermost.get(text)
            && position < self.block_start
            && let thir::Local::Variable(outer) = self.names[position].local
            && self.body.variables[outer].mutable
        {
            // Likely meant as `x = ...`: the outer local stays unchanged.
            let owner = self.checker.current_declaration();
            self.checker.report(
                Diagnostic::new(
                    diagnostics::HIDDEN_MUTABLE,
                    format!("this `let` hides the outer `mut {text}`"),
                )
                .label(
                    owner,
                    name.span,
                    format!("a new `{text}`, only inside this block"),
                )
                .label(
                    owner,
                    self.body.variables.span(outer),
                    format!("the outer `{text}`, declared `mut` here"),
                )
                .help(
                    format!("to change the outer `{text}`, write `{text} = ...` without `let`"),
                    Vec::new(),
                ),
            );
        }
        let variable = self.body.add(declared_variable, name.span);
        if let Some(value) = value {
            self.body.keep_temporaries(value, variable);
        }
        self.declare(name, thir::Local::Variable(variable), visible_from);
        thir::Stmt::Let { variable, value }
    }

    /// `const name: ty = value;`: a name for a value known at compile time.
    /// Without a type, the constant takes its value's type. Gives it as the
    /// check knows it (`known_constant`), or `None` after an error.
    pub(crate) fn check_const_statement(
        &mut self,
        declaration: Id<ast::Decl>,
    ) -> Option<semantic_types::CheckedConstant> {
        let ast::Decl::Const {
            name, ty, value, ..
        } = self.checker.module().ast.decls[declaration]
        else {
            unreachable!("`{declaration:?}` is a const declaration")
        };
        let declared = ty.map(|ty| self.checker.resolve_value_type(ty));
        let Some(value) = value else {
            let text = name.text(&self.checker.module().ast.file);
            let message = format!("constant `{text}` needs a value");
            self.checker
                .error(diagnostics::INVALID_OPERATION, message, name.span);
            return None;
        };
        let checked = self.check_in_constant(|builder| match declared {
            Some(ty) => builder.check_required(value, ty),
            None => builder.check_expr(value, None),
        });
        let span = self.checker.module().ast.exprs.span(value);
        self.known_constant(checked, span)
    }

    /// Check a compile-time demand, rejecting it if its check reports an
    /// error. Only the errors filed under the result being built count: a
    /// declaration checked on the way files its own under its own result,
    /// and whether it was checked before or now must not change this one.
    pub(crate) fn check_in_constant(
        &mut self,
        check: impl FnOnce(&mut Self) -> thir::Expr,
    ) -> thir::Expr {
        let module = self.checker.current_module().index();
        let reported = self.checker.tables.module_checks[module].findings.len();

        let outer = std::mem::replace(&mut self.in_constant, true);
        let checked = check(self);
        self.in_constant = outer;
        let by = self.checker.tables.building();
        if self.checker.tables.module_checks[module].findings[reported..]
            .iter()
            .any(|finding| Some(finding.by) == by && finding.diagnostic.is_error())
        {
            return thir::Expr::INVALID;
        }
        checked
    }

    /// Resolve a checked value at a compile-time demand. An open check rejects
    /// required runtime reads; the concrete copy evaluates conditional reads.
    pub(crate) fn known_constant(
        &mut self,
        checked: thir::Expr,
        span: Span,
    ) -> Option<semantic_types::CheckedConstant> {
        match checked.kind {
            thir::ExprKind::Constant(value) => {
                let ty = checked.ty;
                Some(semantic_types::CheckedConstant::Known(
                    semantic_types::Constant { ty, value },
                ))
            }
            thir::ExprKind::Invalid => None, // reported
            // An invalid type, as a call of a function whose signature has
            // an error gives, was reported where it arose.
            _ if checked.ty == semantic_types::TypeId::INVALID => None,
            _ => {
                let ty = checked.ty;
                let per_copy = self.checker.tables.types.is_open(ty)
                    || self.body.holds_undecided(&checked.kind);
                let (captures, temporaries) =
                    self.body.expression_variables(&checked.kind, !per_copy);
                if per_copy {
                    if let Some(&variable) = captures.first() {
                        self.checker
                            .report_runtime_constant_read(self.body.variables.span(variable), span);
                        return None;
                    }
                    return Some(semantic_types::CheckedConstant::PerCopy(ty));
                }
                if ty == semantic_types::TypeId::VOID {
                    self.checker.error(
                        diagnostics::INVALID_OPERATION,
                        "this value cannot be worked out at compile time",
                        span,
                    );
                    return None;
                }
                let expression = self.body.add(checked, span);
                let value = self.checker.evaluate_constant(
                    self.body,
                    expression,
                    &captures,
                    &temporaries,
                )?;
                Some(semantic_types::CheckedConstant::Known(
                    semantic_types::Constant { ty, value },
                ))
            }
        }
    }
}
