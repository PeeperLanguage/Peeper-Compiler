//! A function's body checked for the session, which lowers and
//! flow-checks it, and checked expressions run at compile time
//! (`evaluate_constant`), which the session runs.

use arena::Id;
use diagnostics::Diagnostic;
use eval::interpreter;
use model::ConstArguments;
use model::DeclarationCopy;
use model::constant;
use model::entries;
use model::semantic_types::TypeId;
use model::thir;
use source::Span;

use crate::Checker;

impl Checker<'_, '_> {
    /// Checks the body of the function `copy`, of the type `signature`
    /// (`copy_type`), asked for at `used_at`, into `thir`, and reports what
    /// it finds: a copy's at its use. Whether it found an error; `None` when
    /// there is no body or the signature had an error.
    pub fn check_function_body(
        &mut self,
        copy: DeclarationCopy,
        signature: TypeId,
        used_at: Span,
        thir: &mut thir::Body,
    ) -> Option<bool> {
        let module = copy.definition.module.index();
        let reported = self.tables.module_checks[module].diagnostics.len();
        let checked = self.check_body(copy, signature, used_at, thir, false);
        let found = &self.tables.module_checks[module].diagnostics[reported..];
        let failed = found.iter().any(Diagnostic::is_error);
        self.report_from_body(copy, reported);
        checked.then_some(failed)
    }

    /// Reports `found`, what the phases after checking found in the body
    /// of the function `copy`: a copy's at its use. Whether one is an
    /// error.
    pub fn report_found(&mut self, copy: DeclarationCopy, found: Vec<Diagnostic>) -> bool {
        let failed = found.iter().any(Diagnostic::is_error);
        let module = copy.definition.module.index();
        let reported = self.tables.module_checks[module].diagnostics.len();
        self.tables.module_checks[module].diagnostics.extend(found);
        self.report_from_body(copy, reported);
        failed
    }

    /// Reports what checking the body of `copy` found, the diagnostics of
    /// its declaration's module past the first `reported`: a copy's where it
    /// was made (`Copied::reported_in`), a function's where they are. A
    /// reused module's are kept whole: a function of it is checked again
    /// only for a run, and finds what they hold.
    fn report_from_body(&mut self, copy: DeclarationCopy, reported: usize) {
        let module = copy.definition.module.index();
        if copy.arguments != ConstArguments::NONE {
            let copied = &self.tables.work[self.tables.checking.index()].copies[&copy];
            self.report_from_copy(
                copy,
                reported,
                (copied.used_in, copied.used_at),
                copied.reported_in,
            );
        } else if self.tables.module_checks[module].reused {
            self.tables.module_checks[module]
                .diagnostics
                .truncate(reported);
        }
    }

    /// Records that a run at compile time of the module being checked
    /// needed the bodies of `functions`, so it is checked again when their
    /// modules are.
    pub fn record_run_bodies(&mut self, functions: impl IntoIterator<Item = DeclarationCopy>) {
        let dependencies =
            &mut self.tables.module_checks[self.tables.checking.index()].const_body_dependencies;
        for copy in functions {
            let path = &self.modules[copy.definition.module.index()].ast.file.path;
            if !dependencies.contains(path) {
                dependencies.push(path.clone());
            }
        }
    }

    /// The value of the checked expression `expression` of `body`, run at
    /// compile time by the session; `None` when it cannot be, reported.
    pub(crate) fn evaluate_constant(
        &mut self,
        body: &thir::Body,
        expression: Id<thir::Expr>,
        captures: &[Id<thir::Variable>],
        temporaries: &[Id<thir::Variable>],
    ) -> Option<constant::Value> {
        let definition = (self.tables.stack.last())
            .expect("a compile-time demand belongs to a declaration")
            .definition;
        let ran = (self.demands).evaluate(
            self.tables,
            definition,
            body,
            expression,
            captures,
            temporaries,
        );
        match ran {
            Ok(value) => value,
            Err(failure) => {
                self.report_const_failure(body, expression, captures, failure);
                None
            }
        }
    }

    /// Report a failed run at the demand and the operation that stopped it.
    fn report_const_failure(
        &mut self,
        body: &thir::Body,
        expression: Id<thir::Expr>,
        captures: &[Id<thir::Variable>],
        failure: interpreter::Failure,
    ) {
        let span = body.exprs.span(expression);
        let (place, message) = 'failed: {
            let (callee, place) = match failure {
                interpreter::Failure::RuntimeVariable { index } => {
                    self.report_runtime_constant_read(body.variables.span(captures[index]), span);
                    return;
                }
                interpreter::Failure::Stopped {
                    message,
                    function,
                    span,
                } => {
                    break 'failed ((function, span), message);
                }
                interpreter::Failure::NoMir {
                    callee,
                    function,
                    span,
                } => (callee, (function, span)),
            };
            // Another copy of a function being checked is no cycle.
            if let Some(start) = (self.tables.stack.iter()).position(|frame| frame.copy() == callee)
            {
                self.report_cycle(start, span);
                return;
            }
            if model::program::entry(self.modules, callee.definition)
                .function()
                .runs
                == entries::Runs::Body
            {
                return; // its error was reported
            }
            let message = "an `extern` function cannot run at compile time";
            (place, message.to_string())
        };
        let complaint = if matches!(body.exprs[expression].kind, thir::ExprKind::Call { .. }) {
            "this call cannot be evaluated at compile time"
        } else {
            "this expression cannot be evaluated at compile time"
        };
        let (function, stopped) = place;
        let (_, stopped_file) = model::program::declared_name(self.modules, function);
        self.report(
            Diagnostic::new(diagnostics::EVALUATION_FAILED, complaint)
                .label(&self.module().ast.file, span, "")
                .label(stopped_file, stopped, message),
        );
    }

    pub(crate) fn report_runtime_constant_read(&mut self, declared: Span, span: Span) {
        let file = &self.module().ast.file;
        let name = file.slice(declared);
        self.report(
            Diagnostic::new(
                diagnostics::INVALID_OPERATION,
                "the value of a constant must be known at compile time",
            )
            .label(file, span, "")
            .label(
                file,
                declared,
                format!("`{name}` gets its value only when the program runs"),
            ),
        );
    }
}
