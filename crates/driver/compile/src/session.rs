//! The session of one compile: it holds what the phases after checking make
//! of the compile's bodies, and decides when they make it. A checker asks it
//! for a value at compile time (`check::Demands`); the compile asks it for
//! each function in order (`hand_on`). Each body is checked, lowered and
//! path-checked once, by whichever comes first.

use std::sync::Arc;

use arena::Id;
use check::Checker;
use check::Checking;
use check::Tables;
use diagnostics::Diagnostic;
use eval::interpreter;
use flow::loans::CalleeLoans;
use flow::loans::LoanSummary;
use ids::ConstArguments;
use ids::DeclarationCopy;
use ids::DefId;
use ids::ModuleId;
use lower::TableDebugTypes;
use mir::constant;
use model::entries;
use model::layout;
use model::program;
use model::semantic_types;
use model::thir;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use source::Span;

use crate::CheckedFunction;

/// What the phases after checking made of a compile's bodies.
pub struct Session<'p> {
    modules: &'p [program::Module],
    /// By the module whose compile builds them (`builder`).
    builds: Vec<Builds>,
    /// Bodies whose loan check waits for a body they call, until the end of
    /// the module being checked (`finish_loan_checks`).
    waiting_loan_checks: Vec<(DeclarationCopy, mir::Body)>,
    /// The compile's debug types, in a debug build alone.
    debug_types: Option<TableDebugTypes>,
    /// Each copy given to the output of a module other than the one that
    /// built it, which calls it: a module's machine code holds each copy it
    /// calls, and holds it once.
    handed: FxHashSet<(ModuleId, DeclarationCopy)>,
}

/// What the compile of one module built: the bodies of its functions and of
/// the copies it made. A session that keeps its results keeps them for the
/// next compile, which takes back each body whose result it reuses
/// (`reuse_body`), so a run of it at compile time checks nothing again.
#[derive(Default)]
pub(crate) struct Builds {
    bodies: FxHashMap<DeclarationCopy, Built>,
    /// What each lends a caller; `None` when no summary will come (no body,
    /// or an error first). Kept between compiles with the module's checks.
    loan_summaries: FxHashMap<DeclarationCopy, Option<LoanSummary>>,
}

struct Built {
    /// Path-checked; `None` when it has no body or an error.
    mir: Option<Arc<mir::Body>>,
    /// The checked body, when a run at compile time built it before the
    /// compile reached it, until the compile hands it on.
    thir: Option<thir::Body>,
}

impl<'p> Session<'p> {
    /// Nothing built yet of `modules`; with `debug_info`, each function
    /// built also gets what a debugger shows of its variables.
    pub fn new(modules: &'p [program::Module], debug_info: bool) -> Session<'p> {
        Session {
            modules,
            builds: (0..modules.len()).map(|_| Builds::default()).collect(),
            waiting_loan_checks: Vec::new(),
            debug_types: debug_info.then(TableDebugTypes::default),
            handed: FxHashSet::default(),
        }
    }

    /// The modules of the program compiled.
    pub(crate) fn modules(&self) -> &'p [program::Module] {
        self.modules
    }

    /// Takes back what `kept`, an earlier compile's, built of `function`,
    /// whose body result this compile reuses: its MIR, which a run at compile
    /// time reads, and what it lends. A body it reuses is not handed on: the
    /// session that keeps results writes no machine code.
    pub(crate) fn reuse_body(&mut self, tables: &Tables, function: DeclarationCopy, kept: &Builds) {
        let builds = &mut self.builds[builder(tables, function).index()];
        if let Some(summary) = kept.loan_summaries.get(&function) {
            builds.loan_summaries.insert(function, summary.clone());
        }
        if let Some(built) = kept.bodies.get(&function) {
            let mir = built.mir.clone();
            builds.bodies.insert(function, Built { mir, thir: None });
        }
    }

    /// What the compile built of each module, by module id.
    pub(crate) fn into_builds(self) -> impl Iterator<Item = Builds> {
        self.builds.into_iter()
    }

    /// Gives the function `function`, in the compile of the module being
    /// checked, to `use_output` with its MIR: built now into `thir`, or
    /// kept from a run at compile time that built it first; then each copy
    /// it calls that another module built (`hand_on_copies`). Nothing when
    /// it has no body or its signature has an error.
    pub(crate) fn hand_on(
        &mut self,
        tables: &mut Tables,
        function: DeclarationCopy,
        thir: &mut thir::Body,
        use_output: &mut dyn FnMut(CheckedFunction),
    ) {
        let module = builder(tables, function);
        let mir = if let Some(built) = self.builds[module.index()].bodies.get_mut(&function) {
            let Some(kept) = built.thir.take() else {
                return; // no body
            };
            *thir = kept;
            built.mir.clone()
        } else if tables.is_settled(Checking::Body(function))
            && function.arguments == ConstArguments::NONE
        {
            return; // reused from an earlier compile, not built (`settle_kept`)
        } else {
            let used_at = program::declared_name(self.modules, function.definition)
                .0
                .span;
            let built = self.build(tables, function, used_at, thir);
            let mir = built.clone().flatten();
            let kept = Built {
                mir: mir.clone(),
                thir: None,
            };
            self.builds[module.index()].bodies.insert(function, kept);
            if built.is_none() {
                return;
            }
            mir
        };
        let calls = (mir.as_deref()).map(|mir| mir.named_functions().collect::<Vec<_>>());
        use_output(CheckedFunction {
            function,
            module,
            thir: Some(thir),
            mir,
            types: &tables.types,
            debug_types: self
                .debug_types
                .as_ref()
                .map(|debug_types| &debug_types.table),
        });
        self.hand_on_copies(tables, module, calls.unwrap_or_default(), use_output);
    }

    /// Gives each copy of `calls`, and each copy those call, that a module
    /// other than `module` built, to `use_output` for `module` too, once:
    /// built once for the program, a copy is written into each module that
    /// calls it (docs/reuse-per-declaration.md, 3.3).
    fn hand_on_copies(
        &mut self,
        tables: &Tables,
        module: ModuleId,
        mut calls: Vec<DeclarationCopy>,
        use_output: &mut dyn FnMut(CheckedFunction),
    ) {
        while let Some(copy) = calls.pop() {
            if copy.arguments == ConstArguments::NONE || !tables.made_copy(copy) {
                continue;
            }
            let built_by = builder(tables, copy);
            if built_by == module || !self.handed.insert((module, copy)) {
                continue;
            }
            let built = self.builds[built_by.index()].bodies.get(&copy);
            let Some(mir) = built.and_then(|built| built.mir.clone()) else {
                continue; // no body, or an error
            };
            calls.extend(mir.named_functions());
            use_output(CheckedFunction {
                function: copy,
                module,
                thir: None,
                mir: Some(mir),
                types: &tables.types,
                debug_types: self
                    .debug_types
                    .as_ref()
                    .map(|debug_types| &debug_types.table),
            });
        }
    }

    /// Checks the body of the function `function`, asked for at `used_at`,
    /// into `thir`, lowers it, runs the path checks and its loan check, and
    /// reports what they find. Gives its MIR, `None` when it has an error;
    /// `None` when it has no body or its signature has an error.
    fn build(
        &mut self,
        tables: &mut Tables,
        function: DeclarationCopy,
        used_at: Span,
        thir: &mut thir::Body,
    ) -> Option<Option<Arc<mir::Body>>> {
        let modules = self.modules;
        // A reused body comes back with its MIR (`reuse_body`): checking it
        // again would report what its kept findings hold a second time.
        assert!(
            !tables.is_settled(Checking::Body(function)),
            "a body is built once a compile"
        );
        let mut checker = Checker::new(modules, tables, self);
        let signature = checker.copy_type(function, used_at);
        let checked = checker.check_function_body(function, signature, used_at, thir);
        let Some(mut failed) = checked else {
            self.record_loan_summary(tables, function, None);
            return None;
        };
        let types = &tables.types;
        let mir = lower::lower_function(
            thir,
            function.definition,
            signature,
            types,
            modules,
            self.debug_types.as_mut(),
        );
        let mut found = Vec::new();
        match &mir {
            Some(mir) => {
                let semantic_types::Type::Function { result, .. } = &types[signature] else {
                    unreachable!("a checked body has a function type")
                };
                flow::variable_state::report_variable_state_errors(mir, &mut found);
                flow::unreachable::warn_unreachable_code(mir, &mut found);
                // Last: it points at the closing brace.
                let result_text = || program::type_text(modules, types, *result);
                flow::missing_return::report_missing_return(mir, result_text, &mut found);
                // A summary kept from an earlier compile stands.
                if matches!(self.callee_loans(tables, function), CalleeLoans::Unchecked) {
                    let summary = flow::loans::report_loan_errors(
                        mir,
                        types.target.pointer_bytes(),
                        &|callee| self.callee_loans(tables, callee),
                        &mut found,
                    );
                    match summary {
                        Some(summary) => self.record_loan_summary(tables, function, Some(summary)),
                        None => self.waiting_loan_checks.push((function, mir.clone())),
                    }
                }
            }
            None => self.record_loan_summary(tables, function, None),
        }
        if let Some(mir) = &mir {
            // Its loan check read what each function it calls lends.
            let by = Checking::Body(function);
            tables.read_loans(by, mir.named_functions());
        }
        failed |= Checker::new(modules, tables, self).report_found(function, found);
        Some(mir.filter(|_| !failed).map(Arc::new))
    }

    /// What a caller's loan check knows of the function `callee`: its loan
    /// summary, or only its signature when no summary will come, as for a
    /// copy removed with its error (`Checker::copy_type`).
    fn callee_loans(&self, tables: &Tables, callee: DeclarationCopy) -> CalleeLoans<'_> {
        if callee.arguments != ConstArguments::NONE && !tables.made_copy(callee) {
            return CalleeLoans::Signature;
        }
        let summaries = &self.builds[builder(tables, callee).index()].loan_summaries;
        match summaries.get(&callee) {
            Some(Some(summary)) => CalleeLoans::Summary(summary),
            Some(None) => CalleeLoans::Signature,
            None if program::entry(self.modules, callee.definition)
                .function()
                .runs
                != entries::Runs::Body =>
            {
                CalleeLoans::Signature
            }
            None => CalleeLoans::Unchecked,
        }
    }

    /// Keeps `summary` as the loan summary of the function `function`
    /// (`callee_loans`), `None` when none will come.
    fn record_loan_summary(
        &mut self,
        tables: &Tables,
        function: DeclarationCopy,
        summary: Option<LoanSummary>,
    ) {
        let summaries = &mut self.builds[builder(tables, function).index()].loan_summaries;
        summaries.insert(function, summary);
    }

    /// Runs the loan checks of the bodies that waited for each other, keeps
    /// each one's summary for the calls of it, and reports what each found:
    /// a copy's at its use.
    pub(crate) fn finish_loan_checks(&mut self, tables: &mut Tables) {
        let waiting = std::mem::take(&mut self.waiting_loan_checks);
        let modules = self.modules;
        let found = flow::loans::report_waiting_loan_errors(
            &waiting,
            tables.types.target.pointer_bytes(),
            &|callee| self.callee_loans(tables, callee),
        );
        for (&(copy, _), (summary, found)) in waiting.iter().zip(found) {
            self.record_loan_summary(tables, copy, Some(summary));
            Checker::new(modules, tables, self).report_found(copy, found);
        }
    }
}

impl<'p> check::Demands<'p> for Session<'p> {
    /// Lowers the expression, builds each function the run may call that
    /// is not built yet, runs flow on the expression and runs it.
    fn evaluate(
        &mut self,
        tables: &mut Tables,
        definition: DefId,
        body: &thir::Body,
        expression: Id<thir::Expr>,
        captures: &[Id<thir::Variable>],
        temporaries: &[Id<thir::Variable>],
    ) -> Result<Option<constant::Value>, interpreter::Failure> {
        let modules = self.modules;
        let span = body.exprs.span(expression);
        let ty = body.exprs[expression].ty;
        let mut remaining = constant::AGGREGATE_BUDGET + constant::AGGREGATE_VALUE_COST;
        let depth = constant::MAX_AGGREGATE_DEPTH;
        let result = match constant_shape(&tables.types, ty, depth, &mut remaining) {
            Ok(result) => result,
            Err(message) => {
                let mut checker = Checker::new(modules, tables, self);
                checker.error(diagnostics::INVALID_OPERATION, message, span);
                return Ok(None);
            }
        };
        let types = &tables.types;
        let lowered = lower::lower_constant(
            body,
            definition,
            expression,
            captures,
            temporaries,
            types,
            modules,
        );
        let Some(mir) = lowered else {
            return Ok(None);
        };
        let mut reached = FxHashSet::default();
        let mut pending: Vec<_> = mir.named_functions().collect();
        while let Some(next) = pending.pop() {
            if tables.grew_too_deep(next) {
                return Ok(None); // reported
            }
            if !reached.insert(next) {
                continue;
            }
            let module = builder(tables, next).index();
            if !self.builds[module].bodies.contains_key(&next) {
                // Only an executed call to a declaration still being checked
                // is a cycle.
                if tables.is_checking(next) {
                    continue;
                }
                let mut thir = thir::Body::default();
                let built = self.build(tables, next, span, &mut thir);
                let kept = Built {
                    mir: built.clone().flatten(),
                    thir: built.is_some().then_some(thir),
                };
                self.builds[module].bodies.insert(next, kept);
            }
            if let Some(callee) = &self.builds[module].bodies[&next].mir {
                pending.extend(callee.named_functions());
            }
        }
        Checker::new(modules, tables, self).record_run_bodies(reached);
        let mut found = Vec::new();
        flow::variable_state::report_variable_state_errors(&mir, &mut found);
        flow::loans::report_loan_errors(
            &mir,
            tables.types.target.pointer_bytes(),
            &|callee| match self.callee_loans(tables, callee) {
                CalleeLoans::Unchecked => CalleeLoans::Signature,
                checked => checked,
            },
            &mut found,
        );
        let failed = found.iter().any(Diagnostic::is_error);
        let mut checker = Checker::new(modules, tables, self);
        found.into_iter().for_each(|found| checker.report(found));
        if failed {
            return Ok(None);
        }
        let mir_of = |copy| {
            let built = self.builds[builder(tables, copy).index()]
                .bodies
                .get(&copy)?;
            built.mir.as_deref()
        };
        let target = tables.types.target;
        interpreter::run_function(definition, &mir, &result, captures.len(), target, &mir_of)
    }

    fn loans_fingerprint(&self, function: DefId) -> u64 {
        let function = DeclarationCopy {
            definition: function,
            arguments: ConstArguments::NONE,
        };
        let summaries = &self.builds[function.definition.module.index()].loan_summaries;
        let summary = summaries.get(&function).and_then(Option::as_ref);
        let mut hasher = std::hash::DefaultHasher::new();
        std::hash::Hash::hash(&summary, &mut hasher);
        std::hash::Hasher::finish(&hasher)
    }
}

/// The module whose compile builds the body of `function`: its own; a copy's,
/// the module that made it, once for the program.
fn builder(tables: &Tables, function: DeclarationCopy) -> ModuleId {
    tables.result_module(Checking::Body(function))
}

/// How the interpreter holds a value of `ty`, aggregates at most `depth`
/// deep and within the `remaining` budget; the error says why no constant
/// can hold one.
fn constant_shape(
    types: &semantic_types::Types,
    ty: semantic_types::TypeId,
    depth: usize,
    remaining: &mut usize,
) -> Result<interpreter::ConstantShape, &'static str> {
    use interpreter::ConstantShape;
    use semantic_types::Type;

    *remaining = remaining
        .checked_sub(constant::AGGREGATE_VALUE_COST)
        .ok_or(interpreter::AGGREGATE_LIMIT)?;
    let aggregate = matches!(
        types.representation(ty),
        Some(
            layout::Representation::Record { .. }
                | layout::Representation::Repeat { .. }
                | layout::Representation::Variants { .. }
        )
    );
    if aggregate && depth == 0 {
        return Err(interpreter::AGGREGATE_LIMIT);
    }
    let mut nested = |ty| constant_shape(types, ty, depth.saturating_sub(1), remaining);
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
                stride: layout::layout(types, *element).0,
                element: Box::new(nested(*element)?),
            }
        }
        _ if let Some(layout::Representation::Record {
            fields, offsets, ..
        }) = types.representation(ty) =>
        {
            ConstantShape::Record(
                (offsets.iter().copied().zip(fields))
                    .map(|(offset, &ty)| Ok((offset, nested(ty)?)))
                    .collect::<Result<_, _>>()?,
            )
        }
        _ if let Some(layout::Representation::Variants {
            payloads,
            payload_offset,
            ..
        }) = types.representation(ty) =>
        {
            let (tag, _) = layout::enum_placed(types, ty);
            let semantic_types::Type::Integer(tag) = types[tag] else {
                unreachable!("a tag is an integer")
            };
            ConstantShape::Variants {
                tag: tag.bits,
                payload_offset: *payload_offset,
                payloads: (payloads.iter())
                    .map(|payload| payload.map(&mut nested).transpose())
                    .collect::<Result<_, _>>()?,
            }
        }
        ty if ty.borrows() == Some(true) => {
            return Err(
                "a constant cannot hold a mutable reference, as all its uses would share one value",
            );
        }
        _ => return Err(interpreter::ADDRESS_NOT_KNOWN),
    })
}
