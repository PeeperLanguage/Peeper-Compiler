//! A function's body checked for the session, which lowers and
//! flow-checks it, and checked expressions run at compile time
//! (`evaluate_constant`), which the session runs.

use arena::Id;
use diagnostics::Diagnostic;
use eval::interpreter;
use ids::ConstArguments;
use ids::DeclarationCopy;
use mir::constant;
use model::entries;
use model::semantic_types::TypeId;
use model::thir;
use source::Span;

use crate::Checker;
use crate::Checking;
use crate::Finding;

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
        let reported = self.tables.module_checks[module].findings.len();
        let checked = self.check_body(copy, signature, used_at, thir, false);
        let found = &self.tables.module_checks[module].findings[reported..];
        let failed = found.iter().any(|finding| finding.diagnostic.is_error());
        self.report_from_body(copy, reported);
        checked.then_some(failed)
    }

    /// Reports `found`, what the phases after checking found in the body
    /// of the function `copy`: a copy's at its use. Whether one is an
    /// error.
    pub fn report_found(&mut self, copy: DeclarationCopy, found: Vec<Diagnostic>) -> bool {
        let failed = found.iter().any(Diagnostic::is_error);
        let module = copy.definition.module.index();
        let reported = self.tables.module_checks[module].findings.len();
        let by = self.tables.result_of(copy);
        let found = found
            .into_iter()
            .map(|diagnostic| Finding { by, diagnostic });
        self.tables.module_checks[module].findings.extend(found);
        self.report_from_body(copy, reported);
        failed
    }

    /// Reports what checking the body of `copy` found, the findings of its
    /// declaration's module past the first `reported`: a copy's where it was
    /// made (`Copied::reported_in`), a function's where they are. A reused
    /// body's are kept whole: it is checked again only for a run, and finds
    /// what they hold.
    fn report_from_body(&mut self, copy: DeclarationCopy, reported: usize) {
        let module = copy.definition.module.index();
        if copy.arguments != ConstArguments::NONE {
            let copied = &self.tables.current_work().copies[&copy];
            let (used_by, used_at, reported_in) =
                (copied.used_by, copied.used_at, copied.reported_in);
            self.report_from_copy(copy, reported, (used_by, used_at), reported_in);
        } else if (self.tables.module_checks[module].results)
            .get(&Checking::Body(copy.definition))
            .is_some_and(|kept| kept.reused)
        {
            self.tables.module_checks[module]
                .findings
                .truncate(reported);
        }
    }

    /// Records that a run at compile time of the result being built needed
    /// the bodies of `functions`, so it is checked again when one changes.
    pub fn record_run_bodies(&mut self, functions: impl IntoIterator<Item = DeclarationCopy>) {
        for copy in functions {
            self.read_body(copy.definition);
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
        self.report(
            Diagnostic::new(diagnostics::EVALUATION_FAILED, complaint)
                .label(self.current_declaration(), span, "")
                .label(function, stopped, message),
        );
    }

    pub(crate) fn report_runtime_constant_read(&mut self, declared: Span, span: Span) {
        let name = self.module().ast.file.slice(declared);
        let owner = self.current_declaration();
        self.report(
            Diagnostic::new(
                diagnostics::INVALID_OPERATION,
                "the value of a constant must be known at compile time",
            )
            .label(owner, span, "")
            .label(
                owner,
                declared,
                format!("`{name}` gets its value only when the program runs"),
            ),
        );
    }
}
