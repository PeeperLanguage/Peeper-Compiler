//! A function's constraints, after `where`: what its type parameters and
//! `const` values must satisfy. The declaration's own signature and a
//! materialized copy check its constraints. A known runtime signature in
//! a generic own check does not make a copy or check its constraints.

use arena::Id;
use arena::List;
use diagnostics::Diagnostic;
use model::constant;
use model::semantic_types;
use model::thir;
use tree::ast;

use crate::Checker;
use crate::base::builder;

impl Checker<'_, '_> {
    /// Whether the constraints of `signature`, after `where`, hold for what
    /// is being checked, whose parameters are of the types `parameters`
    /// (`constraint_value`). Its `const` values are declared as in a body.
    /// In a function's own check, given nothing (`own_arguments`), one that
    /// names what no call gave is unknown and holds. One false is reported,
    /// for a copy at the call it was made for: each such call has the error.
    pub(crate) fn constraints_hold(
        &mut self,
        signature: ast::Signature,
        parameters: &[semantic_types::TypeId],
    ) -> bool {
        let frame = (self.tables.stack.last()).expect("a declaration is being checked");
        let (arguments, copy) = (frame.arguments, frame.copy());
        let known = !self.in_own_check();
        let module = copy.definition.module.index();
        let tree = &self.module().ast;
        let constraints: Vec<Id<ast::Constraint>> =
            tree.children.lists.items(signature.constraints).collect();
        let span = tree.children.constraints.span(constraints[0]);
        let mut body = thir::Body::default();
        let mut builder = builder::ThirBuilder::new(self, &mut body, semantic_types::TypeId::VOID);
        let block = thir::Block {
            parent: None,
            statements: List::EMPTY,
        };
        let scope = builder.body.add(block, span);
        builder.declare_parameters(signature, arguments, parameters, scope);
        let mut holds = true;
        let mut false_ones = Vec::new();
        for constraint in constraints {
            let reported = builder.checker.tables.module_checks[module]
                .diagnostics
                .len();
            match builder.constraint_value(constraint) {
                Some(true) => {}
                Some(false) => false_ones.push(constraint),
                None if known => holds = false, // reported
                None => {
                    let found =
                        &builder.checker.tables.module_checks[module].diagnostics[reported..];
                    holds &= !found.iter().any(Diagnostic::is_error);
                }
            }
        }
        let used = (self.tables.work[self.tables.checking.index()]
            .copies
            .get(&copy))
        .map(|copied| (copied.used_in, copied.used_at));
        let made = used.map_or(String::new(), |_| {
            let name = model::program::copy_name(self.modules, &self.tables.types, copy);
            format!(" for `{name}`")
        });
        for constraint in false_ones {
            holds = false;
            let tree = &self.module().ast;
            let span = tree.children.constraints.span(constraint);
            let text = tree.file.slice(span);
            let message = format!("`{text}` is false{made}");
            let mut diagnostic = Diagnostic::new(diagnostics::INVALID_OPERATION, message);
            if let Some((used_in, used_at)) = used {
                let file = &self.modules[used_in.index()].ast.file;
                diagnostic = diagnostic.label(file, used_at, "");
            }
            // A copy's is moved to the use's module (`report_from_copy`).
            self.report(diagnostic.label(&tree.file, span, ""));
        }
        holds
    }
}

impl builder::ThirBuilder<'_, '_, '_> {
    /// Whether `constraint`, after a function's `where`, holds: its subject,
    /// a type, implements the interface its bound names, or the function its
    /// bound names gives `true` when called at compile time with the subject
    /// first, then the constraint's arguments. `None` when that is not
    /// known: after an error, reported, or for an open subject
    /// (`Types::is_open`), which each copy decides.
    fn constraint_value(&mut self, constraint: Id<ast::Constraint>) -> Option<bool> {
        let tree = &self.checker.module().ast;
        let span = tree.children.constraints.span(constraint);
        let ast::Constraint {
            subject,
            bound,
            arguments,
        } = tree.children.constraints[constraint];
        let bound_span = tree.exprs.span(bound);
        let bound_text = tree.file.slice(bound_span);
        let given: Vec<Id<ast::Expr>> = std::iter::once(subject)
            .chain(tree.children.lists.items(arguments))
            .collect();
        let (symbol, written_owner) = match tree.exprs[bound] {
            ast::Expr::Path(path) => self.checker.resolve_value_path(path),
            _ => self.resolve(bound_span).map(|symbol| (symbol, None)),
        }?;
        match symbol {
            thir::Symbol::Function(_) => {
                let checked = self.check_in_constant(|builder| {
                    let found = builder.function_called(Some(symbol), bound_span);
                    builder.call_found(
                        found,
                        None,
                        written_owner,
                        bound_span,
                        List::EMPTY,
                        &given,
                        span,
                    )
                });
                if checked.ty == semantic_types::TypeId::INVALID {
                    return None; // reported
                }
                if checked.ty != semantic_types::TypeId::BOOL {
                    let ty = self.checker.type_text(checked.ty);
                    let message =
                        format!("`{bound_text}` gives `{ty}`, but a constraint needs `bool`");
                    self.checker
                        .error(diagnostics::TYPE_MISMATCH, message, bound_span);
                    return None;
                }
                match self.known_constant(checked, span)? {
                    semantic_types::CheckedConstant::Known(semantic_types::Constant {
                        value: constant::Value::Bool(holds),
                        ..
                    }) => Some(holds),
                    semantic_types::CheckedConstant::Known(_) => {
                        unreachable!("a `bool` constant is a `Value::Bool`")
                    }
                    // Each copy works it out.
                    semantic_types::CheckedConstant::PerCopy(_) => None,
                }
            }
            thir::Symbol::Type(definition) => {
                let interface = self.checker.declared_type(definition, bound_span);
                if interface == semantic_types::TypeId::INVALID {
                    return None; // reported
                }
                if !self.checker.is_interface(interface) {
                    let message = format!("`{bound_text}` is not an interface or a function");
                    self.checker
                        .error(diagnostics::INVALID_OPERATION, message, bound_span);
                    return None;
                }
                if !arguments.is_empty() {
                    let message =
                        format!("`{bound_text}` is an interface, which takes no arguments");
                    self.checker
                        .error(diagnostics::WRONG_ARGUMENT_COUNT, message, span);
                    return None;
                }
                let ty = self.written_type_argument(subject);
                // Reported, or each copy knows it.
                if ty == semantic_types::TypeId::INVALID || self.checker.tables.types.is_open(ty) {
                    return None;
                }
                if self.checker.tables.types.members(ty).is_none() {
                    return Some(false);
                }
                // `None` after reporting what the type lacks.
                self.checker
                    .interface_conformance(ty, interface, span, false)
                    .map(|_| true)
            }
            _ => {
                let message = format!("`{bound_text}` is not an interface or a function");
                self.checker
                    .error(diagnostics::INVALID_OPERATION, message, bound_span);
                None
            }
        }
    }
}
