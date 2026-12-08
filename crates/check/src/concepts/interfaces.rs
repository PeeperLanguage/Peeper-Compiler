//! Interfaces: checking `iface { fn name(&self) -> Result, ... }`
//! declarations. The checker gives a `Type::Interface`, so the phases after
//! it know nothing of this file. Interface references, owned interfaces and
//! the conversion of a struct to an interface read that checked type
//! wherever they are checked.

use crate::functions;
use diagnostics::Diagnostic;
use ids::DefId;
use model::editor_facts;
use model::semantic_types;
use source::Span;
use tree::ast;

use crate::Checker;

/// The type an interface type written at `span` names: none yet, as only a
/// declared interface is checked.
pub(crate) fn resolve_interface_type(
    checker: &mut Checker<'_, '_>,
    span: Span,
) -> semantic_types::TypeId {
    checker.not_supported(span, "interface types")
}

/// The type the module's interface declaration `definition` declares:
/// each method's function type, whose `self` is a reference to the
/// interface (`Type::InterfaceReference`), or the interface taken whole.
/// Invalid when a method has an error or is declared twice, as a struct
/// is when a field has an error.
pub(crate) fn declare_interface_type(
    checker: &mut Checker<'_, '_>,
    definition: DefId,
) -> semantic_types::TypeId {
    // A table kept from an earlier compile holds it defined (`undefine`).
    let named = checker.declared_name(definition);
    checker.tables.types.undefine(named);
    let tree = &checker.module().ast;
    let &ast::Decl::Type(written) = checker.declaration(definition) else {
        unreachable!("an interface is a type declaration")
    };
    let ast::Type::Interface { methods } = tree.types[written.ty] else {
        unreachable!("`{definition:?}` declares an interface")
    };
    // The parser puts only functions in one.
    let declared: Vec<&ast::Function> = (tree.children.lists.items(methods))
        .map(|method| match &tree.decls[method] {
            ast::Decl::Function(function) => function,
            _ => unreachable!("an interface holds functions"),
        })
        .collect();
    let mut methods = Vec::with_capacity(declared.len());
    for (index, method) in declared.iter().enumerate() {
        let member = editor_facts::FactKind::Member {
            owner: definition,
            place: index as u32,
        };
        checker.record(method.name.span, member);
        let text = method.name.text(&tree.file);
        // An interface has few methods, so the ones before are searched.
        if let Some(first) = declared[..index]
            .iter()
            .find(|first| first.name.text(&tree.file) == text)
        {
            let diagnostic = Diagnostic::redeclared(
                checker.current_declaration(),
                text,
                "interface",
                method.name.span,
                first.name.span,
            );
            checker.report(diagnostic);
            methods.push(semantic_types::TypeId::INVALID);
            continue;
        }
        let kind = &functions::FunctionKind::INTERFACE_METHOD;
        methods.push(checker.signature_type(method.name, method.signature, true, kind, true));
    }
    let invalid = |ty: semantic_types::TypeId| match &checker.tables.types[ty] {
        semantic_types::Type::Function {
            parameters, result, ..
        } => {
            parameters.contains(&semantic_types::TypeId::INVALID)
                || *result == semantic_types::TypeId::INVALID
        }
        _ => true,
    };
    if methods.iter().any(|&method| invalid(method)) {
        return semantic_types::TypeId::INVALID;
    }
    checker.tables.types.define_interface(named, methods.into());
    named
}
