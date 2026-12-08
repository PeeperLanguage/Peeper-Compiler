//! What the checker reports, and the texts of types and counts its messages
//! share.

use std::cell::RefCell;

use diagnostics::Code;
use diagnostics::Diagnostic;
use diagnostics::fix::Fix;
use ids::DefId;
use model::semantic_types::Naming;
use model::semantic_types::TypeId;
use source::Origin;
use source::Owner;
use source::Span;

use crate::Checker;
use crate::Finding;

/// Why a call of `callee` with `given` arguments is wrong, when it takes
/// `fixed` of them, or at least that many when `variadic`.
pub(crate) fn argument_count_message(
    callee: &str,
    what: &str,
    fixed: usize,
    variadic: bool,
    given: usize,
) -> String {
    format!(
        "`{callee}` takes {}{fixed} {what}{}, but {given} {} given",
        if variadic { "at least " } else { "" },
        if fixed == 1 { "" } else { "s" },
        if given == 1 { "was" } else { "were" },
    )
}

impl Checker<'_, '_> {
    /// The type `ty` as a message names it (`Types::text`).
    pub(crate) fn type_text(&self, ty: TypeId) -> String {
        model::program::type_text(self.modules, &self.tables.types, ty)
    }

    /// Both types as a message names them, with each one's module when two
    /// different declarations in them read the same: `a::Point`, `[1]b::Point`.
    pub(crate) fn type_texts(&self, first: TypeId, second: TypeId) -> (String, String) {
        let name = |naming: Naming| model::program::named_text(self.modules, naming);
        // `Types::text` needs a closure it can copy, so this one cannot own the list.
        let written = RefCell::new(Vec::new());
        let plain = |naming: Naming| {
            if let Naming::Declaration(definition) = naming {
                written.borrow_mut().push(definition);
            }
            name(naming)
        };
        let texts = (
            self.tables.types.text(first, plain),
            self.tables.types.text(second, plain),
        );
        let written = written.into_inner();
        let clash = |&one: &DefId| {
            let same_name = |&other: &DefId| {
                one != other && name(Naming::Declaration(one)) == name(Naming::Declaration(other))
            };
            written.iter().any(same_name)
        };
        if !written.iter().any(clash) {
            return texts;
        }
        // A type parameter is the one of the declaration being checked.
        let with_module = |naming: Naming| match naming {
            Naming::Declaration(definition) => {
                let module = &self.modules[definition.module.index()];
                format!("{}::{}", module.path, name(naming))
            }
            Naming::Parameter { .. } => name(naming).to_owned(),
        };
        (
            self.tables.types.text(first, with_module),
            self.tables.types.text(second, with_module),
        )
    }

    /// Adds `diagnostic` to what the module being checked reported.
    pub fn report(&mut self, diagnostic: Diagnostic) {
        let by = (self.tables.building()).expect("a finding belongs to the result being built");
        let module = self.tables.result_module(by).index();
        let finding = Finding { by, diagnostic };
        self.tables.module_checks[module].findings.push(finding);
    }

    /// A mark of what the result being built has found so far.
    pub(crate) fn findings_mark(&self) -> usize {
        let by = (self.tables.building()).expect("a check is in a result");
        self.tables.module_checks[self.tables.result_module(by).index()]
            .findings
            .len()
    }

    /// Reports the error `message` at `span` of the module, and gives the type
    /// of an error already reported, so nothing more is reported about it.
    pub fn error(&mut self, code: Code, message: impl Into<String>, span: Span) -> TypeId {
        let diagnostic = Diagnostic::new(code, message).label(self.current_declaration(), span, "");
        self.report(diagnostic);
        TypeId::INVALID
    }

    /// Reports the error `message` about the name at `span`, which names
    /// nothing, with a guess that it meant `meant`.
    pub(crate) fn report_unknown(
        &mut self,
        code: Code,
        span: Span,
        message: String,
        meant: Option<String>,
    ) {
        let owner = self.current_declaration();
        let mut diagnostic = Diagnostic::new(code, message).label(owner, span, "");
        if let Some(meant) = meant {
            let text = format!("did you mean `{meant}`?");
            let fix = Fix {
                at: Origin {
                    owner: Owner::Declaration(owner),
                    span,
                },
                new_text: meant,
            };
            diagnostic = diagnostic.guess(text, vec![fix]);
        }
        self.report(diagnostic);
    }

    /// Reports syntax the checker does not handle, such as `what` =
    /// "reference types".
    pub(crate) fn not_supported(&mut self, span: Span, what: &str) -> TypeId {
        let message = format!("{what} are not supported");
        self.error(diagnostics::NOT_SUPPORTED, message, span)
    }
}
