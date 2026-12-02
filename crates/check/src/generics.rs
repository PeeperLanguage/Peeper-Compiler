//! Type and `const` parameters: finding the types a copy is made for, from
//! what is written or from a call's arguments; the copies themselves
//! (`copies`) and the constraints after `where` (`constraints`).

mod constraints;
pub(crate) mod copies;

use arena::Id;
use arena::List;
use model::Callee;
use model::ConstArguments;
use model::DeclarationCopy;
use model::DefId;
use model::constant;
use model::entries;
use model::semantic_types;
use model::thir;
use source::Span;
use tree::ast;

use crate::Checker;
use crate::base::builder;

impl Checker<'_> {
    /// The value type the argument `argument` is read as where a parameter
    /// takes a type: a type the parser read (`ast::Expr::Type`), or a value
    /// spelled like a type, a name, a path, `&x`, `&mut x` or `range[x]`.
    /// Anything else is reported as not a type.
    pub(crate) fn resolve_type_argument(
        &mut self,
        argument: Id<ast::Expr>,
    ) -> semantic_types::TypeId {
        let resolved = self.expression_type(argument);
        let span = self.module().ast.exprs.span(argument);
        let resolved = self.type_argument(resolved, span);
        self.value_type_at(resolved, span)
    }

    /// `ty`, a type argument written or found at `span`, when a copy can be
    /// made for it; an owned interface is reported.
    pub(crate) fn type_argument(
        &mut self,
        ty: semantic_types::TypeId,
        span: Span,
    ) -> semantic_types::TypeId {
        if self.is_interface(ty) {
            return self.not_supported(span, "owned interfaces as type arguments");
        }
        ty
    }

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
                self.types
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

    /// The types of the written parameters in the function's own check,
    /// including `const` values. A `const T: type` takes a type, not a value.
    fn call_parameter_types(
        &mut self,
        definition: DefId,
        signature: semantic_types::TypeId,
        first: usize,
        span: Span,
    ) -> Vec<Option<semantic_types::TypeId>> {
        let semantic_types::Type::Function { parameters, .. } = &self.types[signature] else {
            unreachable!("a function's type is a function type")
        };
        let mut patterns = parameters.clone().into_iter().skip(first);
        let function = model::program::entry(self.modules, definition).function();
        function.parameters[first..]
            .iter()
            .enumerate()
            .map(|(place, kind)| match kind {
                entries::ParameterKind::Value | entries::ParameterKind::Variadic => patterns.next(),
                entries::ParameterKind::Type => None,
                entries::ParameterKind::Constant => {
                    Some(self.const_value_type(definition, first + place, span))
                }
            })
            .collect()
    }

    /// The receiver or written owner supplies its own already-bound types.
    fn find_owner_arguments(
        &self,
        owner_type: Option<semantic_types::TypeId>,
        found: &mut [Option<semantic_types::TypeId>],
    ) {
        if let Some(owner_type) = owner_type
            && !found.is_empty()
        {
            let arguments = self.types[self.types.real(owner_type)].arguments();
            for (found, given) in found.iter_mut().zip(self.types.arguments(arguments)) {
                if let semantic_types::ConstArgument::Type(ty) = *given {
                    *found = Some(ty);
                }
            }
        }
    }
}

/// Written value arguments a call can use for inference. Variadic arguments
/// are checked separately and don't participate.
fn inference_inputs<'a>(
    parameters: &'a [entries::ParameterKind],
    types: &'a [Option<semantic_types::TypeId>],
) -> impl Iterator<Item = (usize, entries::ParameterKind, semantic_types::TypeId)> + 'a {
    parameters
        .iter()
        .copied()
        .zip(types.iter().copied())
        .enumerate()
        .filter_map(|(place, (kind, ty))| {
            let ty = ty?;
            (kind != entries::ParameterKind::Variadic).then_some((place, kind, ty))
        })
}

impl builder::ThirBuilder<'_, '_> {
    /// A generic body checked on its own is never lowered. Only uses
    /// evaluated at compile time need a function copy during that check.
    pub(crate) fn defers_function_copies(&self) -> bool {
        !self.in_constant && self.checker.in_own_check()
    }

    /// The type `argument`, written in the body for a type (a `const T:
    /// type` argument, a constraint's subject), names. A local of its name
    /// is a value, reported; a type of its name elsewhere is still the type.
    pub(crate) fn written_type_argument(
        &mut self,
        argument: Id<ast::Expr>,
    ) -> semantic_types::TypeId {
        let tree = &self.checker.module().ast;
        let written = tree.exprs.span(argument);
        if let ast::Expr::Name = tree.exprs[argument]
            && let name = tree.file.slice(written)
            && let Some(&position) = self.innermost.get(name)
            && self.checker.resolve_global(name).is_none()
        {
            let local = thir::Symbol::Local(self.names[position].local);
            return self.checker.type_named_by(local, written);
        }
        self.checker.resolve_type_argument(argument)
    }

    /// The copy of the function `definition` that its call at `span` with
    /// the written `arguments`, after `first` of the receiver, asks for,
    /// and its type. `owner_type`, the receiver's or the type written before
    /// the function (`Box::<i32>::name`), gives the owner's parameters. The argument in the place of each `const` parameter,
    /// put in `const_places`, is what the copy is made for: a type for
    /// `const T: type` (`resolve_type_argument`), else a value of the
    /// parameter's type known when compiling. A type parameter, `<T>`,
    /// takes no argument: its type is written at the call, in
    /// `type_arguments`, or found from the arguments of the parameters
    /// whose types name it, each matched against its parameter's type in the
    /// function's own type (`Types::find_parameters`), checked here, once,
    /// until every type parameter is found, and left in `checked_early` at
    /// its place for `check_call` to take. When a `const` one is missing, the
    /// function itself and its own type, for `check_call` to report the
    /// count. `None` when one has an error, or the function's signature
    /// has one, reported.
    #[expect(clippy::too_many_arguments, reason = "each is one fact of the call")]
    pub(crate) fn copy_called(
        &mut self,
        definition: DefId,
        type_arguments: List<ast::Type>,
        arguments: &[Id<ast::Expr>],
        first: usize,
        owner_type: Option<semantic_types::TypeId>,
        const_places: &mut Vec<usize>,
        checked_early: &mut Vec<Option<thir::Expr>>,
        span: Span,
    ) -> Option<(Callee, semantic_types::TypeId)> {
        let modules = self.checker.modules;
        let entry = model::program::entry(modules, definition);
        let function_entry = entry.function();
        let written_parameters = &function_entry.parameters[first..];
        let const_parameters = (written_parameters.iter().copied().enumerate())
            .filter(|(_, kind)| {
                matches!(
                    kind,
                    entries::ParameterKind::Type | entries::ParameterKind::Constant
                )
            })
            .collect::<Vec<_>>();
        const_places.extend(const_parameters.iter().map(|&(place, _)| place));
        let pattern = self.checker.function_type(definition, span);
        if pattern == semantic_types::TypeId::INVALID {
            return None; // reported
        }
        // Too few arguments: `check_call` reports it, by the function's own type.
        let required = (written_parameters.iter())
            .filter(|&&kind| kind != entries::ParameterKind::Variadic)
            .count();
        if arguments.len() < required {
            let function = DeclarationCopy {
                definition,
                arguments: ConstArguments::NONE,
            };
            return Some((Callee::Function(function), pattern));
        }
        let parameter_types = self
            .checker
            .call_parameter_types(definition, pattern, first, span);
        // Its type parameters, its owner's (`fn Box<T>::name`) then its own (`<T>`),
        // which take no argument of their own. The receiver gives its
        // type's; the types written at the call, or else those found from
        // the arguments, give the rest.
        let file = &modules[definition.module.index()].ast.file;
        let owner_count = function_entry.owner_parameters;
        let type_parameters = owner_count + function_entry.type_parameters;
        let names: Vec<&str> = (entry.copy_parameters[..type_parameters].iter())
            .map(|parameter| file.slice(parameter.expect("a type parameter is named")))
            .collect();
        let calling = &self.checker.module().ast;
        let written_types: Vec<Id<ast::Type>> =
            calling.children.lists.items(type_arguments).collect();
        let function = model::program::declared_path(modules, definition);
        let mut failed = false;
        let mut types_found = vec![None; names.len()];
        self.checker
            .find_owner_arguments(owner_type, &mut types_found[..owner_count]);
        if !written_types.is_empty() {
            let own = &mut types_found[owner_count..];
            if written_types.len() == own.len() {
                for (found, &written) in own.iter_mut().zip(&written_types) {
                    *found = Some(self.checker.resolve_value_type(written));
                }
            } else {
                let (count, given) = (own.len(), written_types.len());
                let message = crate::base::reporting::argument_count_message(
                    &function,
                    "type argument",
                    count,
                    false,
                    given,
                );
                self.checker
                    .error(diagnostics::WRONG_ARGUMENT_COUNT, message, span);
                failed = true;
            }
        } else if !names.is_empty() {
            failed |= self.infer_type_arguments(
                definition,
                arguments,
                inference_inputs(written_parameters, &parameter_types),
                &mut types_found,
                checked_early,
            );
        }
        // A type parameter no parameter's type names, only the call can give.
        let mut named = vec![false; names.len()];
        for &ty in parameter_types.iter().flatten() {
            let found = (self.checker.types).parameters_named(ty, definition, names.len());
            for (named, found) in named.iter_mut().zip(found) {
                *named |= found;
            }
        }
        // What the call gives each parameter, in its place; where it gives
        // nothing, after an error, the parameter itself (`own_arguments`),
        // so a `const` value's type below still reads each place it names.
        let own = self.checker.own_arguments(definition);
        let own = self.checker.types.arguments(own).to_vec();
        let mut given = Vec::with_capacity(own.len());
        for ((name, found), named) in names.iter().zip(types_found).zip(named) {
            if let Some(ty) = found {
                let ty = self.checker.type_argument(ty, span);
                failed |= ty == semantic_types::TypeId::INVALID;
                given.push(semantic_types::ConstArgument::Type(ty));
            } else {
                if !failed {
                    // The owner's parameters are written after its name.
                    let hint = match function.rsplit_once("::") {
                        _ if named => String::new(),
                        Some((owner, name)) if given.len() < owner_count => {
                            format!(": write it at the call, `{owner}::<...>::{name}(...)`")
                        }
                        _ => format!(": write it at the call, `{function}::<...>(...)`"),
                    };
                    let message = format!(
                        "the arguments of `{function}` do not say what its `{name}` is{hint}"
                    );
                    self.checker
                        .error(diagnostics::INVALID_OPERATION, message, span);
                    failed = true;
                }
                given.push(own[given.len()].clone());
            }
        }
        for (place, kind) in const_parameters {
            let argument = arguments[place];
            if kind == entries::ParameterKind::Type {
                let ty = self.written_type_argument(argument);
                failed |= ty == semantic_types::TypeId::INVALID;
                given.push(semantic_types::ConstArgument::Type(
                    self.checker.types.real(ty),
                ));
                continue;
            }
            let value = self.const_call_argument(
                definition,
                argument,
                parameter_types[place].expect("a `const` value has a type"),
                &given,
                &own,
                checked_early.get_mut(place).and_then(Option::take),
            );
            // One each copy gives makes the arguments open: no copy is made.
            if let Some(constant) = value {
                given.push(semantic_types::ConstArgument::Value(constant));
            } else {
                failed = true; // reported
                given.push(own[given.len()].clone());
            }
        }
        if failed {
            return None;
        }
        let copy = DeclarationCopy {
            definition,
            arguments: self.checker.types.const_arguments(&given),
        };
        let ty = self
            .checker
            .function_type_given(copy, span, self.defers_function_copies());
        Some((Callee::Function(copy), ty))
    }

    /// Infer missing type arguments by checking only the written arguments
    /// that can give them. Retain those expressions for the rest of the call.
    fn infer_type_arguments(
        &mut self,
        definition: DefId,
        arguments: &[Id<ast::Expr>],
        parameters: impl Iterator<Item = (usize, entries::ParameterKind, semantic_types::TypeId)>,
        types_found: &mut [Option<semantic_types::TypeId>],
        checked_early: &mut Vec<Option<thir::Expr>>,
    ) -> bool {
        checked_early.resize(arguments.len(), None);
        let mut failed = false;
        for (place, kind, parameter_type) in parameters {
            // The rest are checked as the copy's parameters, so a
            // literal takes the found type: `Max(small, 1)`.
            if types_found.iter().all(Option::is_some) {
                break;
            }
            if place >= arguments.len()
                || !(self.checker.types)
                    .parameters_named(parameter_type, definition, types_found.len())
                    .contains(&true)
            {
                continue;
            }
            let checked = if kind == entries::ParameterKind::Constant {
                self.check_in_constant(|builder| builder.check_expr(arguments[place], None))
            } else {
                self.check_expr(arguments[place], None)
            };
            if checked.ty == semantic_types::TypeId::VOID {
                let written = self.checker.module().ast.exprs.span(arguments[place]);
                let message = "this expression has no value to pass";
                self.checker
                    .error(diagnostics::INVALID_OPERATION, message, written);
                failed = true;
            }
            failed |= checked.ty == semantic_types::TypeId::INVALID; // reported
            (self.checker.types).find_parameters(
                parameter_type,
                checked.ty,
                definition,
                types_found,
            );
            checked_early[place] = Some(checked);
        }
        failed
    }

    /// Check and evaluate a value argument needed while compiling. The
    /// parameter's type can name only arguments already found.
    fn const_call_argument(
        &mut self,
        definition: DefId,
        argument: Id<ast::Expr>,
        value_type: semantic_types::TypeId,
        given: &[semantic_types::ConstArgument],
        own: &[semantic_types::ConstArgument],
        checked_early: Option<thir::Expr>,
    ) -> Option<semantic_types::CheckedConstant> {
        // Its type for this call: what the call gives the parameters
        // before it, each one it may name (`signature_type`).
        let mut before = given.to_vec();
        before.extend_from_slice(&own[given.len()..]);
        let before = self.checker.types.const_arguments(&before);
        let ty = self
            .checker
            .types
            .substitute(value_type, definition, before);
        let checked = self.check_in_constant(|builder| match checked_early {
            Some(checked) => builder.require(checked, argument, ty),
            None => builder.check_required(argument, ty),
        });
        let written = self.checker.module().ast.exprs.span(argument);
        match self.known_constant(checked, written) {
            Some(semantic_types::CheckedConstant::Known(semantic_types::Constant {
                value: constant::Value::Aggregate(_),
                ..
            })) => {
                self.checker
                    .not_supported(written, "aggregate values as `const` arguments");
                None
            }
            value => value,
        }
    }
}

/// Where the first parameter of `signature`, in `tree`, that a copy is
/// made for is written, if it has one: a type parameter, its owner's
/// (`fn Box<T>::name`) or its own (`<T>`), or a `const` parameter.
pub fn first_copy_parameter(tree: &ast::Tree, signature: ast::Signature) -> Option<Span> {
    let lists = &tree.children.lists;
    let mut type_parameters =
        (lists.items(signature.owner_parameters)).chain(lists.items(signature.type_parameters));
    if let Some(parameter) = type_parameters.next() {
        return Some(tree.children.names.span(parameter));
    }
    let mut parameters = tree.children.lists.items(signature.parameters);
    let parameter = parameters.find(|&parameter| tree.children.params[parameter].constant)?;
    Some(tree.children.params.span(parameter))
}
