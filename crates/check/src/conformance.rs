//! Interface conformance: whether a type has every function an interface
//! asks for, with the signature it asks for, its receiver the type's own;
//! each answer is kept as an `ImplementationId`.

use model::ConstArguments;
use model::DeclarationCopy;
use model::DefId;
use model::entries::Runs;
use model::semantic_types;
use model::thir;
use source::Span;

use crate::Checker;
use crate::scope::Owner;

impl Checker<'_> {
    /// The functions of the type `ty` that are the methods of the interface
    /// `interface`, for a value of `ty` used as one of the interface at
    /// `span`: for each method, `ty`'s function of its name and type, `self`
    /// being `ty`; looked up once for the pair. `None` after reporting the
    /// first method `ty` lacks or has with another type, or when the
    /// interface's error was reported; such a pair is reported at each
    /// conversion.
    pub(crate) fn implementation(
        &mut self,
        ty: semantic_types::TypeId,
        interface: semantic_types::TypeId,
        span: Span,
    ) -> Option<semantic_types::ImplementationId> {
        if let Some(&found) = self.internals.known_implementations.get(&(ty, interface)) {
            return Some(found);
        }
        let modules = self.modules;
        let Some(owner) = self.functions_of(ty) else {
            unreachable!(
                "only a reference to a type with members converts to an interface reference"
            )
        };
        let (semantic_types::Type::Named { definition, .. }
        | semantic_types::Type::Interface { definition, .. }) = self.types[interface]
        else {
            unreachable!("an interface reference refers to an interface")
        };
        if self.declared_type(definition, span) == semantic_types::TypeId::INVALID {
            return None;
        }
        let semantic_types::Type::Interface { methods, .. } = &self.types[interface] else {
            unreachable!("a checked interface is `Type::Interface`")
        };
        let signatures = methods.clone();
        let declared = model::program::method_names(modules, definition)
            .expect("an interface declaration has methods");
        let mut found = Vec::with_capacity(signatures.len());
        for (name, &signature) in declared.zip(&signatures) {
            let function = match self.module_checks[owner.module.index()]
                .scope
                .get(Owner::Type(owner), name)
            {
                Some(thir::Symbol::Function(function)) => Some(function),
                _ => None,
            };
            let expected = self.method_type(signature, ty);
            // A copy is made for its own type and `const` parameters, so it
            // is not one function; its owner's (`fn Box<T>::name`) are given
            // `ty`'s arguments.
            let own_copies = |function: DefId| {
                let tree = &modules[function.module.index()].ast;
                let signature = model::program::function_declaration(modules, function).signature;
                let mut parameters = tree.children.lists.items(signature.parameters);
                !signature.type_parameters.is_empty()
                    || parameters.any(|parameter| tree.children.params[parameter].constant)
            };
            let message = match function {
                Some(function) if own_copies(function) => {
                    format!(
                        "its `{name}` takes a type or `const` parameter, so it is not one function an interface reference can call"
                    )
                }
                Some(function) => {
                    let copy = self.function_copy(function, ty, span);
                    match copy {
                        None => return None, // reported
                        Some((copy, ty)) if ty == expected => {
                            if matches!(
                                model::program::entry(modules, function).function().runs,
                                Runs::C { .. }
                            ) {
                                self.not_supported(span, "C functions as interface methods");
                                return None;
                            }
                            found.push(copy);
                            continue;
                        }
                        Some((_, ty)) => format!(
                            "its `{name}` is `{}`, but `{}` needs `{}`",
                            self.type_text(ty),
                            self.type_text(interface),
                            self.type_text(expected)
                        ),
                    }
                }
                None => format!("it has no method `{name}`"),
            };
            let (ty, interface) = self.type_texts(ty, interface);
            let message = format!("`{ty}` does not implement `{interface}`: {message}");
            self.error(diagnostics::TYPE_MISMATCH, message, span);
            return None;
        }
        let id = self.types.add_implementation(found.into());
        self.internals
            .known_implementations
            .insert((ty, interface), id);
        Some(id)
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
    ) -> Option<(DeclarationCopy, semantic_types::TypeId)> {
        let owner_parameters = (model::program::function_declaration(self.modules, function))
            .signature
            .owner_parameters;
        // One whose parameter count was wrong was reported, and takes none.
        let arguments = if owner_parameters.is_empty() {
            ConstArguments::NONE
        } else {
            self.types[ty].arguments()
        };
        let copy = DeclarationCopy {
            definition: function,
            arguments,
        };
        let ty = if arguments == ConstArguments::NONE {
            self.function_type(function, span)
        } else if self.types.arguments_open(arguments) {
            // A generic body's own check: no copy is made for open types.
            let pattern = self.function_type(function, span);
            self.types.substitute(pattern, function, arguments)
        } else {
            self.copy_type(copy, span)
        };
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
        } = self.types[signature].clone()
        else {
            unreachable!("a method's type is a function type")
        };
        parameters[0] = match self.types[parameters[0]] {
            semantic_types::Type::InterfaceReference { mutable, .. } => {
                self.types.intern(semantic_types::Type::Reference {
                    mutable,
                    target: ty,
                })
            }
            _ => ty, // `self` taken whole
        };
        self.types.intern(semantic_types::Type::Function {
            parameters,
            result,
            origins,
            variadic,
        })
    }
}
