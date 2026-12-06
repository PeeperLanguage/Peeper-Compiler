//! Interface conformance: whether a type has every function an interface
//! asks for, with the signature it asks for, its receiver the type's own.

use std::fmt::Write;

use model::ConstArguments;
use model::DeclarationCopy;
use model::DefId;
use model::entries;
use model::semantic_types;
use model::thir;
use source::Span;

use crate::Checker;
use crate::base::scope;

/// A cached conformance either proves the signatures match or also supplies
/// the method table used by lowering. Only the latter has checked `where`.
#[derive(Clone, Copy)]
pub(crate) enum Conformance {
    SignatureOnly,
    Implemented(semantic_types::ImplementationId),
}

impl Checker<'_, '_> {
    /// The functions of the type `ty` that are the methods of the interface
    /// `interface`, for a value of `ty` used as one of the interface at
    /// `span`: for each method, `ty`'s function of its name and type, `self`
    /// being `ty`. A runtime use in a generic body's own check can reuse
    /// conformance without making method copies. Other uses need a method
    /// table. `None` after reporting a failed check.
    pub(crate) fn interface_conformance(
        &mut self,
        ty: semantic_types::TypeId,
        interface: semantic_types::TypeId,
        span: Span,
        defer_copies: bool,
    ) -> Option<Conformance> {
        let pair = (ty, interface);
        if let Some(&found) = self.tables.work[self.tables.checking.index()]
            .interface_conformance
            .get(&pair)
            && (defer_copies || matches!(found, Conformance::Implemented(_)))
        {
            return Some(found);
        }
        let modules = self.modules;
        let Some(owner) = self.functions_of(ty) else {
            unreachable!(
                "only a reference to a type with members converts to an interface reference"
            )
        };
        let (semantic_types::Type::Named { definition, .. }
        | semantic_types::Type::Interface { definition, .. }) = self.tables.types[interface]
        else {
            unreachable!("an interface reference refers to an interface")
        };
        if self.declared_type(definition, span) == semantic_types::TypeId::INVALID {
            return None;
        }
        let semantic_types::Type::Interface { methods, .. } = &self.tables.types[interface] else {
            unreachable!("a checked interface is `Type::Interface`")
        };
        let signatures = methods.clone();
        let declared = model::program::method_names(modules, definition)
            .expect("an interface declaration has methods");
        let mut found = Some(Vec::with_capacity(signatures.len()));
        for (name, &signature) in declared.zip(&signatures) {
            let function = match self.name_in(owner.module, scope::Owner::Type(owner), name) {
                Some(thir::Symbol::Function(function)) => Some(function),
                _ => None,
            };
            let expected = self.method_type(signature, ty);
            // A copy is made for its own type and `const` parameters, so it
            // is not one function; its owner's (`fn Box<T>::name`) are given
            // `ty`'s arguments.
            let own_copies = |function: DefId| {
                let entry = model::program::entry(modules, function);
                entry.copy_parameters.len() > entry.function().owner_parameters
            };
            let message = match function {
                Some(function) if own_copies(function) => {
                    format!(
                        "its `{name}` takes a type or `const` parameter, so it is not one function an interface reference can call"
                    )
                }
                Some(function) => {
                    let (copy, actual) = self.function_copy(function, ty, span, defer_copies)?;
                    if actual == expected {
                        if matches!(
                            model::program::entry(modules, function).function().runs,
                            entries::Runs::C { .. }
                        ) {
                            self.not_supported(span, "C functions as interface methods");
                            return None;
                        }
                        if defer_copies && copy.arguments != ConstArguments::NONE {
                            found = None;
                        } else if let Some(found) = &mut found {
                            found.push(copy);
                        }
                        continue;
                    }
                    self.method_mismatch(name, interface, actual, expected)
                }
                None => format!("it has no method `{name}`"),
            };
            let (ty, interface) = self.type_texts(ty, interface);
            let message = format!("`{ty}` does not implement `{interface}`: {message}");
            self.error(diagnostics::TYPE_MISMATCH, message, span);
            return None;
        }
        let Some(methods) = found else {
            return Some(
                *self.tables.work[self.tables.checking.index()]
                    .interface_conformance
                    .entry(pair)
                    .or_insert(Conformance::SignatureOnly),
            );
        };
        let implementation =
            Conformance::Implemented(self.tables.types.add_implementation(methods.into()));
        self.tables.work[self.tables.checking.index()]
            .interface_conformance
            .insert(pair, implementation);
        Some(implementation)
    }

    /// Explain mismatches using the signatures themselves, not their text.
    fn method_mismatch(
        &self,
        name: &str,
        interface: semantic_types::TypeId,
        actual: semantic_types::TypeId,
        expected: semantic_types::TypeId,
    ) -> String {
        let same_shape = matches!(
            (&self.tables.types[actual], &self.tables.types[expected]),
            (
                semantic_types::Type::Function { parameters, result, variadic, .. },
                semantic_types::Type::Function {
                    parameters: required_parameters,
                    result: required_result,
                    variadic: required_variadic,
                    ..
                },
            ) if (parameters, result, variadic) == (required_parameters, required_result, required_variadic)
        );
        let interface_text = self.type_text(interface);
        let mut message = String::new();
        if !same_shape {
            let (actual_text, expected_text) = self.type_texts(actual, expected);
            _ = write!(
                message,
                "its `{name}` is `{actual_text}`, but `{interface_text}` needs `{expected_text}`"
            );
        }
        let actual_origins = self.tables.types.origins(actual);
        let expected_origins = self.tables.types.origins(expected);
        if actual_origins != expected_origins {
            if !message.is_empty() {
                message.push_str("; ");
            }
            let numbered =
                |origins: &[u32]| origins.iter().map(|index| index + 1).collect::<Vec<_>>();
            _ = write!(
                message,
                "its `{name}` can return a reference from parameters {:?}, but `{interface_text}` requires {:?} (counting from 1)",
                numbered(actual_origins),
                numbered(expected_origins)
            );
        }
        message
    }

    /// The function `function` of the type `ty` as it is for `ty`, with its
    /// type: the copy whose owner's parameters (`fn Box<T>::name`) are given
    /// `ty`'s arguments. `None` when its type has an error, which was
    /// reported.
    fn function_copy(
        &mut self,
        function: DefId,
        ty: semantic_types::TypeId,
        span: Span,
        defer_copies: bool,
    ) -> Option<(DeclarationCopy, semantic_types::TypeId)> {
        let owner_parameters = model::program::entry(self.modules, function)
            .function()
            .owner_parameters;
        // One whose parameter count was wrong was reported, and takes none.
        let arguments = if owner_parameters == 0 {
            ConstArguments::NONE
        } else {
            self.tables.types[ty].arguments()
        };
        let copy = DeclarationCopy {
            definition: function,
            arguments,
        };
        let ty = self.function_type_given(copy, span, defer_copies);
        (ty != semantic_types::TypeId::INVALID).then_some((copy, ty))
    }

    /// The type a function of the type `ty` has when it is the interface
    /// method of the type `signature`: the same, with `self` being `ty`.
    fn method_type(
        &mut self,
        signature: semantic_types::TypeId,
        ty: semantic_types::TypeId,
    ) -> semantic_types::TypeId {
        let semantic_types::Type::Function {
            mut parameters,
            result,
            origins,
            variadic,
        } = self.tables.types[signature].clone()
        else {
            unreachable!("a method's type is a function type")
        };
        parameters[0] = match self.tables.types[parameters[0]] {
            semantic_types::Type::InterfaceReference { mutable, .. } => {
                self.tables.types.intern(semantic_types::Type::Reference {
                    mutable,
                    target: ty,
                })
            }
            _ => ty, // `self` taken whole
        };
        self.tables.types.intern(semantic_types::Type::Function {
            parameters,
            result,
            origins,
            variadic,
        })
    }
}

#[cfg(test)]
mod tests {
    use model::ConstArguments;
    use model::DeclarationCopy;
    use model::thir::Body;
    use model::thir::ExprKind;

    use super::Conformance;
    use crate::testing::with_functions;

    #[test]
    fn signature_only_conformance_does_not_supply_a_method_table() {
        let ((), reported) = with_functions(
            "struct Box<T> { value: T }
             struct Plain { value: i32 }
             iface Shown { fn show(&self) -> i32, }
             fn Box<T>::show(&self) -> i32 { return 1; }
             fn Plain::show(&self) -> i32 { return self.value; }
             fn generic<T>(box: &Box<i32>, plain: &Plain) {
                 let a: &Shown = box; let b: &Shown = box;
                 let c: &Shown = plain; let d: &Shown = plain;
             }
             fn concrete(box: &Box<i32>) { let shown: &Shown = box; }",
            |checker, functions| {
                let [method, _, generic, concrete] = functions else {
                    panic!("expected the two methods and two conversion functions");
                };
                for (&(definition, span), materialized) in [(generic, false), (concrete, true)] {
                    let copy = DeclarationCopy {
                        definition,
                        arguments: ConstArguments::NONE,
                    };
                    let mut body = Body::default();
                    let signature = checker.function_type(definition, span);
                    assert!(checker.check_body(copy, signature, span, &mut body, false));
                    assert!(!body.has_errors);
                    let cache =
                        &checker.tables.work[checker.tables.checking.index()].interface_conformance;
                    assert_eq!(cache.len(), 2);
                    let ready = cache
                        .values()
                        .filter(|entry| matches!(entry, Conformance::Implemented(_)))
                        .count();
                    assert_eq!(ready, if materialized { 2 } else { 1 });
                    let tables: Vec<_> = body
                        .exprs
                        .ids()
                        .filter_map(|id| match body.exprs[id].kind {
                            ExprKind::ToInterface { implementation, .. } => Some(implementation),
                            _ => None,
                        })
                        .collect();
                    if materialized {
                        assert_eq!(tables.len(), 1);
                    } else {
                        let [first, second] = tables.as_slice() else {
                            panic!("only the two ordinary conversions supply tables");
                        };
                        assert_eq!(first, second);
                    }
                    assert_eq!(
                        checker.tables.next_copy().map(|copy| copy.definition),
                        materialized.then_some(method.0)
                    );
                }
            },
        );
        assert!(reported.is_empty(), "{reported:?}");
    }
}
