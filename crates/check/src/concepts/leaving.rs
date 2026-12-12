//! Leaving: `return`, `break`, `continue` and `panic` are expressions of
//! the type `never`, which converts to any type, as no value arrives.

use arena::Id;
use diagnostics::Diagnostic;
use model::semantic_types::TypeId;
use model::thir;
use source::Span;
use tree::ast;

use crate::base::builder;

/// `return` or `return value`, at `span`: it leaves the innermost function,
/// whose result the value is checked against, and no value run at compile
/// time on its own (`report_no_value_produced`).
pub(crate) fn check_return(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Option<Id<ast::Expr>>,
    span: Span,
) -> thir::Expr {
    let function = (builder.leave_targets.iter().rev())
        .find(|target| !matches!(target, builder::LeaveTarget::Loop));
    // Every builder's outermost target is a function or a compile-time value.
    let Some(&builder::LeaveTarget::Function { result }) = function else {
        report_no_value_produced(builder, "return", diagnostics::INVALID_RETURN, span);
        if let Some(value) = value {
            builder.add_expr(value, None); // for its own errors
        }
        return thir::Expr::INVALID;
    };
    let value = match value {
        Some(value) if result == TypeId::VOID => {
            let message = "this function has no result, so `return` takes no value";
            builder.checker.error(
                diagnostics::INVALID_RETURN,
                message,
                builder.checker.module().ast.exprs.span(value),
            );
            builder.add_expr(value, None); // for its own errors
            None
        }
        Some(value) => {
            let value = builder.add_required(value, result);
            // `@place` of the function's own storage, gone once it returns.
            // shortcut: only a written `return @x`; an address kept in a
            // variable or a field first (`let p = @x; return p;`) is
            // missed. Track where addresses flow in MIR, as loans do,
            // when that is decided.
            if let thir::ExprKind::Address(place) = builder.body.exprs[value].kind
                && let (start, None) = builder.place_root(place)
                && let thir::ExprKind::Variable(variable) = builder.body.exprs[start].kind
            {
                let file = &builder.checker.module().ast.file;
                let owner = builder.checker.current_declaration();
                let declared = builder.body.variables.span(variable);
                let name = file.slice(declared);
                let message = format!(
                    "returns a pointer to `{name}`, which is gone once the function returns"
                );
                builder.checker.report(
                    Diagnostic::new(diagnostics::LOCAL_ADDRESS_RETURNED, message)
                        .label(owner, builder.body.exprs.span(value), "")
                        .label(owner, declared, "declared here"),
                );
            }
            Some(value)
        }
        None => {
            if result != TypeId::VOID && result != TypeId::INVALID {
                let result = builder.checker.type_text(result);
                let message = format!("`return` needs a value of type `{result}`");
                builder
                    .checker
                    .error(diagnostics::INVALID_RETURN, message, span);
            }
            None
        }
    };
    thir::Expr {
        ty: TypeId::NEVER,
        kind: thir::ExprKind::Return(value),
    }
}

/// `panic message`: the message is a plain string literal.
pub(crate) fn check_panic(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    message: Id<ast::Expr>,
) -> thir::Expr {
    let tree = &builder.checker.module().ast;
    let message = tree.unparenthesized(message);
    let span = tree.exprs.span(message);
    // shortcut: a plain string literal only, as there are no run-time
    // strings; take a string value once there are.
    if !matches!(
        tree.exprs[message],
        ast::Expr::String(ast::StringKind::Plain)
    ) {
        let checked = builder.add_expr(message, None);
        if builder.body.exprs[checked].ty != TypeId::INVALID {
            let what = "`panic` messages other than string literals";
            builder.checker.not_supported(span, what);
        }
        return thir::Expr::INVALID;
    }
    let message = builder.string_literal(span, TypeId::STR);
    thir::Expr {
        ty: TypeId::NEVER,
        kind: thir::ExprKind::Panic(builder.body.add(message, span)),
    }
}

/// `break` or `continue`, `jump`, at `span`: it leaves the innermost loop,
/// which must be inside the innermost function or value run on its own.
pub(crate) fn check_jump(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    jump: thir::ExprKind,
    span: Span,
) -> thir::Expr {
    let word = if let thir::ExprKind::Break = jump {
        "break"
    } else {
        "continue"
    };
    match builder.leave_targets.last() {
        Some(builder::LeaveTarget::Loop) => {}
        Some(builder::LeaveTarget::ConstantValue) => {
            report_no_value_produced(builder, word, diagnostics::INVALID_STATEMENT, span);
            return thir::Expr::INVALID;
        }
        Some(builder::LeaveTarget::Function { .. }) | None => {
            let message = format!("`{word}` outside a loop");
            builder
                .checker
                .error(diagnostics::INVALID_STATEMENT, message, span);
            return thir::Expr::INVALID;
        }
    }
    thir::Expr {
        ty: TypeId::NEVER,
        kind: jump,
    }
}

/// Reports `word`, a `return`, `break` or `continue` at `span`, stopped by a
/// value worked out at compile time: it would leave that value without one.
fn report_no_value_produced(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    word: &str,
    code: diagnostics::Code,
    span: Span,
) {
    let owner = builder.checker.current_declaration();
    let diagnostic = Diagnostic::new(code, format!("`{word}` never produces a value")).label(
        owner,
        span,
        "a compile-time value needs one",
    );
    builder.checker.report(diagnostic);
}
