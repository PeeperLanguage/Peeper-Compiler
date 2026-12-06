//! Generic call queries used by editor completion.

use model::DefId;
use model::semantic_types;
use source::Span;

use super::inference_inputs;
use crate::Checker;

impl Checker<'_, '_> {
    /// Whether the owner and callable each need an explicit list, assuming
    /// the argument slots are filled with matching values.
    pub fn needs_type_arguments(
        &mut self,
        definition: DefId,
        owner_type: Option<semantic_types::TypeId>,
        first: usize,
        span: Span,
    ) -> Option<[bool; 2]> {
        let function = model::program::entry(self.modules, definition).function();
        let owner_count = function.owner_parameters;
        let mut found = vec![None; owner_count + function.type_parameters];
        self.find_owner_arguments(owner_type, &mut found[..owner_count]);
        let owner_supplied = found[..owner_count].iter().all(Option::is_some);
        if owner_supplied && function.type_parameters == 0 {
            return Some([false, false]);
        }
        let parameters = &function.parameters[first..];
        if !parameters.is_empty() {
            let signature = self.function_type(definition, span);
            if signature == semantic_types::TypeId::INVALID {
                return None;
            }
            let types = self.call_parameter_types(definition, signature, first, span);
            for (_, _, pattern) in inference_inputs(parameters, &types) {
                self.tables
                    .types
                    .find_parameters(pattern, pattern, definition, &mut found);
                if found.iter().all(Option::is_some) {
                    return Some([false, false]);
                }
            }
        }
        let (owner, callable) = found.split_at(owner_count);
        let callable = callable.iter().any(Option::is_none);
        // Writing the callable's list disables inference for the owner too.
        Some([
            !owner_supplied && (callable || owner.iter().any(Option::is_none)),
            callable,
        ])
    }
}
