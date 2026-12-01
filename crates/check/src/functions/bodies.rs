//! A function's body built to checked MIR (THIR, lowering, the path checks),
//! and checked expressions run at compile time (`evaluate_constant`).

use arena::Id;
use diagnostics::Diagnostic;
use eval::interpreter;
use flow::loans::CalleeLoans;
use flow::loans::LoanSummary;
use model::ConstArguments;
use model::DeclarationCopy;
use model::DefId;
use model::ModuleId;
use model::constant;
use model::entries;
use model::layout;
use model::mir;
use model::semantic_types;
use model::thir;
use rustc_hash::FxHashSet;
use source::Span;

use crate::Checker;
use crate::State;

/// How far the body of a function is built (`Checker::build_function`),
/// once it is.
pub(crate) enum Built {
    /// Built once, so what its checks found is reported.
    Reported,
    /// Built for a run at compile time and kept for the next run: its MIR
    /// of core concepts, `None` when it has no body or had an error.
    Kept(Option<Box<mir::Body>>),
}

impl Checker<'_> {
    /// Builds the body of the function `copy`, asked for at `used_at`, into
    /// `thir`, recording its facts when `records_facts` (not when it is
    /// built only to run at compile time, `evaluate_constant`): checks it
    /// (`check_body`), lowers it to MIR and runs the path checks. `None` when
    /// it has no body or its signature had an error; else its MIR, `None`
    /// when it had an error, naming the debug types of the table in use
    /// (`debug_types`). What it finds is reported by its first build only:
    /// a later one (the compile's, after a run at compile time, or the other
    /// way round) finds the same and drops it.
    pub fn build_function(
        &mut self,
        copy: DeclarationCopy,
        used_at: Span,
        thir: &mut thir::Body,
        records_facts: bool,
    ) -> Option<Option<mir::Body>> {
        let module = copy.definition.module.index();
        let ty = self.copy_type(copy, used_at);
        // Decided now: a run at compile time inside this build builds it too.
        let first = !self.table_work.built_bodies.contains_key(&copy);
        if first {
            self.table_work.built_bodies.insert(copy, Built::Reported);
        }
        let reported = self.module_checks[module].diagnostics.len();
        let checked = self.check_body(copy, used_at, thir, records_facts);
        let mir = checked.then(|| self.lower_function(copy.definition, ty, thir));
        // A later build finds what the first did: a summary, or a wait.
        if first {
            match &mir {
                Some(Some(body)) => self.check_loans(copy, body),
                Some(None) | None => self.record_loan_summary(copy, None),
            }
        }
        let found = &mut self.module_checks[module].diagnostics;
        let failed = found[reported..].iter().any(Diagnostic::is_error);
        if first {
            self.report_from_body(copy, reported);
        } else {
            found.truncate(reported);
        }
        mir.map(|mir| mir.filter(|_| !failed))
    }

    /// Reports what checking the body of `copy` found, the diagnostics of
    /// its declaration's module past the first `reported`: a copy's where it
    /// was made (`Copied::reported_in`), a function's where they are.
    fn report_from_body(&mut self, copy: DeclarationCopy, reported: usize) {
        if copy.arguments != ConstArguments::NONE {
            let copied = &self.table_work.copies[&copy];
            self.report_from_copy(
                copy,
                reported,
                (copied.used_in, copied.used_at),
                copied.reported_in,
            );
        }
    }

    /// The MIR of the checked THIR `thir` of the function `definition`, of
    /// type `ty`, path-checked but for its loans; `None` when it has an
    /// error.
    fn lower_function(
        &mut self,
        definition: DefId,
        ty: semantic_types::TypeId,
        thir: &thir::Body,
    ) -> Option<mir::Body> {
        let modules = self.modules;
        let module = definition.module.index();
        let semantic_types::Type::Function { result, .. } = &self.types[ty] else {
            unreachable!("a checked body has a function type")
        };
        let debug_types = &mut self.debug_types;
        let mir = lower::lower_function(thir, ty, &self.types, self.target, modules, debug_types)?;
        let file = &modules[module].ast.file;
        let diagnostics = &mut self.module_checks[module].diagnostics;
        let types = &self.types;
        flow::variable_state::report_variable_state_errors(&mir, file, diagnostics);
        flow::unreachable::warn_unreachable_code(&mir, file, diagnostics);
        // Last: it points at the closing brace.
        let result_text = || model::program::type_text(modules, types, *result);
        flow::missing_return::report_missing_return(&mir, file, result_text, diagnostics);
        Some(mir)
    }

    /// Runs the loan check of the body `mir` of `copy` and keeps its
    /// summary for the calls of it, or keeps the body until the module's
    /// end when it must wait for a body it calls (`finish_loan_checks`). A
    /// summary restored from an earlier compile stands.
    fn check_loans(&mut self, copy: DeclarationCopy, mir: &mir::Body) {
        if !matches!(self.callee_loans(copy), CalleeLoans::Unchecked) {
            return;
        }
        let module = copy.definition.module.index();
        let mut found = Vec::new();
        let summary = flow::loans::report_loan_errors(
            mir,
            self.target.pointer_bytes(),
            &|callee| self.callee_loans(callee),
            &self.modules[module].ast.file,
            &mut found,
        );
        self.module_checks[module].diagnostics.extend(found);
        match summary {
            Some(summary) => self.record_loan_summary(copy, Some(summary)),
            None => self
                .table_work
                .waiting_loan_checks
                .push((copy, mir.clone())),
        }
    }

    /// What a caller's loan check knows of the function `callee`, from its
    /// loan summary, kept by its module, or by its copy, which is removed
    /// when it has an error (`copy_type`).
    fn callee_loans(&self, callee: DeclarationCopy) -> CalleeLoans<'_> {
        let definition = callee.definition;
        let summary = if callee.arguments == ConstArguments::NONE {
            let module = &self.module_checks[definition.module.index()];
            Some(&module.loan_summaries[definition.index as usize])
        } else {
            (self.table_work.copies.get(&callee)).map(|copied| &copied.loan_summary)
        };
        match summary {
            Some(State::Done(Some(summary))) => CalleeLoans::Summary(summary),
            Some(State::Done(None)) | None => CalleeLoans::Signature,
            Some(State::NotStarted)
                if model::program::entry(self.modules, definition)
                    .function()
                    .runs
                    != entries::Runs::Body =>
            {
                CalleeLoans::Signature
            }
            Some(State::NotStarted) => CalleeLoans::Unchecked,
        }
    }

    /// Keeps `summary` as the loan summary of the function `copy`
    /// (`callee_loans`), `None` when none will come.
    fn record_loan_summary(&mut self, copy: DeclarationCopy, summary: Option<LoanSummary>) {
        let definition = copy.definition;
        let kept = if copy.arguments == ConstArguments::NONE {
            let module = &mut self.module_checks[definition.module.index()];
            &mut module.loan_summaries[definition.index as usize]
        } else {
            match self.table_work.copies.get_mut(&copy) {
                Some(copied) => &mut copied.loan_summary,
                None => return, // removed with its error
            }
        };
        *kept = State::Done(summary);
    }

    /// Runs the loan checks of the bodies that waited for each other
    /// (`check_loans`), keeps each one's summary for the calls of it, and
    /// reports what each found: a copy's where it was made.
    pub fn finish_loan_checks(&mut self) {
        let waiting = std::mem::take(&mut self.table_work.waiting_loan_checks);
        let modules = self.modules;
        let found = flow::loans::report_waiting_loan_errors(
            &waiting,
            self.target.pointer_bytes(),
            &|callee| self.callee_loans(callee),
            &|copy| &modules[copy.definition.module.index()].ast.file,
        );
        for (&(copy, _), (summary, found)) in waiting.iter().zip(found) {
            self.record_loan_summary(copy, Some(summary));
            let module = copy.definition.module.index();
            let reported = self.module_checks[module].diagnostics.len();
            self.module_checks[module].diagnostics.extend(found);
            self.report_from_body(copy, reported);
        }
    }

    /// Run a checked expression through ordinary MIR and retain only its result.
    pub(crate) fn evaluate_constant(
        &mut self,
        body: &thir::Body,
        expression: Id<thir::Expr>,
        captures: &[Id<thir::Variable>],
        temporaries: &[Id<thir::Variable>],
    ) -> Option<constant::Value> {
        let span = body.exprs.span(expression);
        let ty = body.exprs[expression].ty;
        let mut remaining = constant::AGGREGATE_BUDGET + constant::AGGREGATE_VALUE_COST;
        let Ok(result) = constant_shape(
            &self.types,
            ty,
            self.target,
            constant::MAX_AGGREGATE_DEPTH,
            &mut remaining,
        )
        .inspect_err(|message| {
            self.error(diagnostics::INVALID_OPERATION, *message, span);
        }) else {
            return None;
        };
        let mir = lower::lower_constant(
            body,
            expression,
            captures,
            temporaries,
            &self.types,
            self.target,
            self.modules,
            &mut self.debug_types,
        )?;
        let definition = self
            .stack
            .last()
            .expect("a compile-time demand belongs to a declaration")
            .definition;
        let table = self.prepare_const_callees(&mir, span)?;
        let module = self.current_module().index();
        let file = &self.modules[module].ast.file;
        let mut found = Vec::new();
        flow::variable_state::report_variable_state_errors(&mir, file, &mut found);
        flow::loans::report_loan_errors(
            &mir,
            self.target.pointer_bytes(),
            &|callee| match self.callee_loans(callee) {
                CalleeLoans::Unchecked => CalleeLoans::Signature,
                checked => checked,
            },
            file,
            &mut found,
        );
        let failed = found.iter().any(Diagnostic::is_error);
        self.module_checks[module].diagnostics.extend(found);
        if failed {
            return None;
        }
        let mir_of = |_, copy: DeclarationCopy| match self.table_work.built_bodies.get(&copy) {
            Some(Built::Kept(mir)) => mir.as_deref().map(|body| (body, table)),
            None | Some(Built::Reported) => None,
        };
        match interpreter::run_function(
            definition,
            &mir,
            table,
            &result,
            captures.len(),
            self.target,
            &mir_of,
        ) {
            Ok(value) => value,
            Err(failure) => {
                self.report_const_failure(body, expression, captures, table, failure);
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
        table: ModuleId,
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
            if let Some(start) = (self.stack.iter()).position(|frame| frame.is(table, callee)) {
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

    /// Prepare every possible callee for validation and execution, and record
    /// its body dependency in the same table where its MIR is cached.
    fn prepare_const_callees(&mut self, mir: &mir::Body, span: Span) -> Option<ModuleId> {
        let mut reached = FxHashSet::default();
        let mut pending: Vec<_> = mir.named_functions().collect();
        while let Some(next) = pending.pop() {
            if self.grew_too_deep(next) {
                return None; // reported
            }
            if !reached.insert(next) {
                continue;
            }
            if !matches!(
                self.table_work.built_bodies.get(&next),
                Some(Built::Kept(_))
            ) {
                // Only an executed call to a declaration still being checked is a cycle.
                if self.stack.iter().any(|frame| frame.is(self.table, next)) {
                    continue;
                }
                let mut thir = thir::Body::default();
                let body = self.build_function(next, span, &mut thir, false).flatten();
                self.table_work
                    .built_bodies
                    .insert(next, Built::Kept(body.map(Box::new)));
            }
            let Some(Built::Kept(Some(body))) = self.table_work.built_bodies.get(&next) else {
                continue;
            };
            pending.extend(body.named_functions());
        }
        // A generic copy is cached in the caller's table, even while the
        // checker reads the declaration in the provider's source module.
        let table = self.table;
        let dependencies = &mut self.module_checks[table.index()].const_body_dependencies;
        for copy in reached {
            let path = &self.modules[copy.definition.module.index()].ast.file.path;
            if !dependencies.contains(path) {
                dependencies.push(path.clone());
            }
        }
        Some(table)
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

/// The type's layout as seen by the evaluator, without a checker-local type ID.
fn constant_shape(
    types: &semantic_types::Types,
    ty: semantic_types::TypeId,
    target: &model::machine::Machine,
    depth: usize,
    remaining: &mut usize,
) -> Result<interpreter::ConstantShape, &'static str> {
    use interpreter::ConstantShape;
    use semantic_types::Type;

    *remaining = remaining
        .checked_sub(constant::AGGREGATE_VALUE_COST)
        .ok_or(interpreter::AGGREGATE_LIMIT)?;
    let aggregate = matches!(
        types[ty],
        Type::Array { .. } | Type::Struct { .. } | Type::Range { .. }
    );
    if aggregate && depth == 0 {
        return Err(interpreter::AGGREGATE_LIMIT);
    }
    let mut nested = |ty| constant_shape(types, ty, target, depth.saturating_sub(1), remaining);
    Ok(match &types[ty] {
        Type::Bool => ConstantShape::Bool,
        Type::Integer(integer) => ConstantShape::Integer(integer.bits),
        Type::Float(float) => ConstantShape::Float(float.class()),
        Type::RawPointer { .. } => ConstantShape::RawPointer,
        Type::CString => ConstantShape::CString,
        Type::Str => ConstantShape::Str,
        Type::Array {
            element, length, ..
        } => {
            let length = length.laid_out_length();
            if length == 0 {
                return Ok(ConstantShape::Record(Box::default()));
            }
            ConstantShape::Array {
                length,
                stride: layout::layout(types, *element, target).0,
                element: Box::new(nested(*element)?),
            }
        }
        Type::Struct {
            internals, fields, ..
        } => ConstantShape::Record(
            internals
                .offsets
                .iter()
                .copied()
                .zip(fields)
                .map(|(offset, &ty)| Ok((offset, nested(ty)?)))
                .collect::<Result<_, _>>()?,
        ),
        Type::Range { element } => {
            let fields = types.range_fields(*element).map(|(_, ty)| ty);
            let (offsets, ..) = layout::struct_layout(types, &fields, target);
            ConstantShape::Record(
                offsets
                    .into_iter()
                    .zip(fields)
                    .map(|(offset, ty)| Ok((offset, nested(ty)?)))
                    .collect::<Result<_, _>>()?,
            )
        }
        ty if ty.borrows() == Some(true) => {
            return Err(
                "a constant cannot hold a mutable reference, as all its uses would share one value",
            );
        }
        _ => return Err(interpreter::ADDRESS_NOT_KNOWN),
    })
}
