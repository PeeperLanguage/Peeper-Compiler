//! What an editor is told about the text: each name's meaning and each
//! expression's type (`thir::Fact`), recorded while checking when the
//! compile asks for them.

use model::ConstArguments;
use model::DeclarationCopy;
use model::DefId;
use model::ModuleId;
use model::thir::Fact;
use model::thir::FactKind;
use model::thir::Symbol;
use source::Span;

use crate::Checker;

impl Checker<'_> {
    /// Records the fact `kind` about the text at `span` in the module being
    /// checked, when facts are recorded (`new`), unless its declaration's
    /// are not (`Checking::records_facts`) or it is a copy (`in_copy`),
    /// whose facts are of what it is given only.
    pub(crate) fn record(&mut self, span: Span, kind: FactKind) {
        let Some(checking) = self
            .declarations_being_checked
            .last()
            .filter(|_| self.records_editor_facts)
        else {
            return;
        };
        if checking.records_facts && !self.in_copy() {
            let definition = checking.definition;
            let facts = &mut self.module_checks[definition.module.index()].facts;
            facts
                .entry(definition)
                .or_default()
                .push(Fact { span, kind });
        }
    }

    /// The facts found in the text of `function`, its signature's and its
    /// body's, which declares each local they name, as its `where` does
    /// (`constraints_hold`); none for a copy, which records none and whose
    /// body is not the one they name.
    pub fn function_facts(&mut self, function: DeclarationCopy) -> Vec<Fact> {
        let definition = function.definition;
        let facts = &mut self.module_checks[definition.module.index()].facts;
        (function.arguments == ConstArguments::NONE)
            .then(|| facts.remove(&definition))
            .flatten()
            .unwrap_or_default()
    }

    /// The facts of `module` no function took (`function_facts`), by
    /// declaration: of its types and constants, and of functions with no
    /// body or an error in their signature, whose locals no body declares,
    /// so no name among them stands for a local; then each import's alias,
    /// naming the module the loader found for it.
    pub fn other_facts(&mut self, module: ModuleId) -> Vec<Fact> {
        let mut rest: Vec<(DefId, Vec<Fact>)> =
            std::mem::take(&mut self.module_checks[module.index()].facts)
                .into_iter()
                .collect();
        rest.sort_unstable_by_key(|(definition, _)| definition.index);
        let checked = &self.modules[module.index()];
        let aliases = (checked.imports.iter())
            .filter(|_| self.records_editor_facts)
            .filter_map(|import| {
                let alias = import.kind.declaration(&checked.ast)?.alias?;
                let kind = FactKind::Name(Symbol::Module(import.module));
                Some(Fact {
                    span: alias.span,
                    kind,
                })
            });
        (rest.into_iter())
            .flat_map(|(_, facts)| facts)
            .filter(|fact| !matches!(fact.kind, FactKind::Name(Symbol::Local(_))))
            .chain(aliases)
            .collect()
    }
}
