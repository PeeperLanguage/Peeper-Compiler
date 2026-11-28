//! What a check found about the text of each module: each name and what it
//! stands for, a module constant's checked value, and each literal's type,
//! kept by place, so they outlive the compile that found them.

use std::fmt::Write;
use std::path::PathBuf;

use model::DeclarationCopy;
use model::ModuleId;
use model::semantic_types;
use model::thir;
use source::Span;
use tree::ast;

/// The facts one `output` of a compile of `program` gives, with the file
/// whose text they are about: a function's names and literals, a module
/// constant's name with its value, or the rest of a module's.
pub fn output_facts(
    program: &model::program::Program,
    output: compile::Output,
) -> (PathBuf, Vec<CachedFact>) {
    let file = |module: ModuleId| PathBuf::from(&program.modules[module.index()].ast.file.path);
    match output {
        compile::Output::Function(compile::CheckedFunction {
            module,
            thir,
            facts,
            types,
            ..
        }) => {
            let facts = facts
                .iter()
                .map(|fact| CachedFact::new(program, fact, Some(thir), types));
            (file(module), facts.collect())
        }
        compile::Output::Constant {
            definition,
            constant,
            types,
        } => {
            let declared = model::program::declared_name(&program.modules, definition)
                .0
                .span;
            let text = constant.map(|constant| ConstantText::new(program, constant, types));
            let kind = CachedKind::Constant { text };
            let name = CachedFact {
                span: declared,
                kind,
            };
            (file(definition.module), vec![name])
        }
        compile::Output::Facts {
            module,
            facts,
            types,
        } => {
            let facts = facts
                .iter()
                .map(|fact| CachedFact::new(program, fact, None, types));
            (file(module), facts.collect())
        }
    }
}

/// What the check found about the text at `span` of a module: a name and
/// what it stands for, a module constant's name, or a literal's type. Kept as
/// long as its module is reused: by file and place, not by the ids of one
/// compile.
#[derive(Clone)]
pub struct CachedFact {
    pub span: Span,
    pub kind: CachedKind,
}
#[derive(Clone)]
pub enum CachedKind {
    /// A variable of a body, this name being its declaration: whether it is
    /// `mut`, and its type's text; `None` for a type the check did not
    /// find, as after an error.
    Variable { mutable: bool, ty: Option<String> },
    /// A `const` of a body or of the module, this name being its
    /// declaration, with its checked type and value; `None` when it had an
    /// error.
    Constant { text: Option<ConstantText> },
    /// A use of a local declared at `declared`, whose name holds what is
    /// known of it, kept once.
    Local { declared: Span },
    /// The declaration at `position` among the top-level declarations of the
    /// module read from `file`. A module whose facts name it is reused only
    /// while that module keeps its declarations' order (`SummaryKey::Order`),
    /// so the position stays right; an arena index would not, as a body's
    /// `const` shifts it.
    /// `copy`: at a call that made a copy of a function with type or
    /// `const` parameters, that copy's signature (`copy_signature`).
    Declaration {
        file: PathBuf,
        position: u32,
        copy: Option<String>,
    },
    /// A use of a type parameter, `<T>` or `const T: type`, of the function
    /// whose text holds it, declared at `declared`.
    TypeParameter { declared: Span },
    /// The module read from this file.
    Module(PathBuf),
    /// A built-in type, named as written.
    Builtin,
    /// A number or string literal, with its type's text.
    Literal { ty: String },
    /// A field or interface method: the one at `place` of the type
    /// declaration at `position` among those of the module read from
    /// `file`, kept as `Declaration` keeps its position.
    Member {
        file: PathBuf,
        position: u32,
        place: u32,
    },
}
impl CachedFact {
    /// `fact`, about the text of a module of `program`, whose types are of
    /// `types`; a local's name comes with the `body` it belongs to.
    pub fn new(
        program: &model::program::Program,
        fact: &thir::Fact,
        body: Option<&thir::Body>,
        types: &semantic_types::Types,
    ) -> CachedFact {
        let file = |module: ModuleId| PathBuf::from(&program.modules[module.index()].ast.file.path);
        // A variable whose type was reported shows none.
        let variable_kind = |mutable: bool, ty: semantic_types::TypeId| CachedKind::Variable {
            mutable,
            ty: (ty != semantic_types::TypeId::INVALID)
                .then(|| model::program::type_text(&program.modules, types, ty)),
        };
        let kind = match fact.kind {
            thir::FactKind::Literal(ty) => CachedKind::Literal {
                ty: model::program::type_text(&program.modules, types, ty),
            },
            thir::FactKind::Name(thir::Symbol::Local(local)) => {
                let body = body
                    .expect("a local's name comes with its function (`CheckedFunction::facts`)");
                let declared = body.declared_at(local);
                match local {
                    _ if fact.span != declared => CachedKind::Local { declared },
                    thir::Local::Variable(variable) => {
                        let checked = body.variables[variable];
                        variable_kind(checked.mutable, checked.ty)
                    }
                    thir::Local::Constant(constant) => CachedKind::Constant {
                        text: match &body.constants[constant] {
                            Some(semantic_types::CheckedConstant::Known(constant)) => {
                                Some(ConstantText::new(program, constant, types))
                            }
                            // Each copy gives the value.
                            Some(semantic_types::CheckedConstant::PerCopy(_)) | None => None,
                        },
                    },
                }
            }
            thir::FactKind::Name(thir::Symbol::Module(module)) => CachedKind::Module(file(module)),
            thir::FactKind::Name(
                thir::Symbol::Function(definition)
                | thir::Symbol::Constant(definition)
                | thir::Symbol::Type(definition),
            ) => CachedKind::Declaration {
                file: file(definition.module),
                position: definition.index,
                copy: None,
            },
            thir::FactKind::Copy { function, ty } => CachedKind::Declaration {
                file: file(function.definition.module),
                position: function.definition.index,
                copy: Some(copy_signature(program, function, ty, types)),
            },
            thir::FactKind::Name(thir::Symbol::TypeArgument { declared, .. }) => {
                CachedKind::TypeParameter { declared }
            }
            thir::FactKind::Name(thir::Symbol::Builtin(_)) => CachedKind::Builtin,
            thir::FactKind::Member { owner, place } => CachedKind::Member {
                file: file(owner.module),
                position: owner.index,
                place,
            },
            thir::FactKind::Parameter { ty, mutable } => variable_kind(mutable, ty),
        };
        CachedFact {
            span: fact.span,
            kind,
        }
    }
}
/// The signature of `copy`, a function of `program` whose function type is
/// `ty` of `types`, as its declaration writes it, but each parameter with
/// the type the copy takes, a `const` one with what it is given, and no
/// type parameters.
fn copy_signature(
    program: &model::program::Program,
    copy: DeclarationCopy,
    ty: semantic_types::TypeId,
    types: &semantic_types::Types,
) -> String {
    let modules = &program.modules;
    let tree = &modules[copy.definition.module.index()].ast;
    let ast::Decl::Function(function) = model::program::declaration(modules, copy.definition)
    else {
        unreachable!("a copy is of a function")
    };
    let semantic_types::Type::Function {
        parameters, result, ..
    } = &types[ty]
    else {
        unreachable!("a copy has a function type")
    };
    let text = |ty: semantic_types::TypeId| model::program::type_text(modules, types, ty);
    // The types its type parameters, its type's (`fn Box<T>::name`) and
    // its own (`<T>`), are given come first (`copy_parameters`).
    let type_parameters = function.signature.type_parameter_count();
    let mut given = types.arguments(copy.arguments)[type_parameters..].iter();
    let mut taken = parameters.iter();
    let mut signature = String::from("fn ");
    if let Some(owner) = function.owner {
        _ = write!(signature, "{}::", owner.text(&tree.file));
    }
    signature.push_str(function.name.text(&tree.file));
    signature.push('(');
    for (place, parameter) in tree
        .children
        .lists
        .items(function.signature.parameters)
        .enumerate()
    {
        if place > 0 {
            signature.push_str(", ");
        }
        let written = tree.file.slice(tree.children.params.span(parameter));
        let parameter = tree.children.params[parameter];
        let name = parameter.name.map_or("_", |name| name.text(&tree.file));
        if parameter.constant {
            match given
                .next()
                .expect("a copy is given each `const` parameter")
            {
                semantic_types::ConstArgument::Type(ty) => {
                    _ = write!(signature, "const {name}: type = {}", text(*ty));
                }
                // Of the type this copy gives it: `i32`, not the `T` written.
                semantic_types::ConstArgument::Value(semantic_types::CheckedConstant::Known(
                    constant,
                )) => {
                    let value = semantic_types::value_text(&constant.value, &types[constant.ty]);
                    _ = write!(signature, "const {name}: {} = {value}", text(constant.ty));
                }
                // As `Types::argument_text` writes it: each copy gives it.
                semantic_types::ConstArgument::Value(semantic_types::CheckedConstant::PerCopy(
                    ty,
                )) => {
                    _ = write!(signature, "const {name}: {} = _", text(*ty));
                }
            }
            continue;
        }
        let ty = *taken.next().expect("a copy's type has each parameter");
        match (&tree.types[parameter.ty], &types[ty]) {
            _ if tree.is_self(parameter) => signature.push_str(written),
            (ast::Type::Variadic { .. }, semantic_types::Type::Slice { mutable, element }) => {
                let mutable = if *mutable { "mut " } else { "" };
                _ = write!(signature, "{name}: ...{mutable}{}", text(*element));
            }
            _ => {
                let mutable = if parameter.mutable { "mut " } else { "" };
                _ = write!(signature, "{mutable}{name}: {}", text(ty));
            }
        }
    }
    signature.push(')');
    if *result != semantic_types::TypeId::VOID {
        _ = write!(signature, " -> {}", text(*result));
    }
    let mut separator = " in ";
    for origin in tree.children.lists.items(function.signature.origins) {
        signature.push_str(separator);
        signature.push_str(tree.file.slice(tree.children.names.span(origin)));
        separator = ", ";
    }
    signature
}
/// A constant's checked type and value, as text, which outlives the compile
/// that found them.
#[derive(Clone)]
pub struct ConstantText {
    pub ty: String,
    pub value: String,
}
impl ConstantText {
    /// `constant`, of `program`, whose type is in `types`.
    pub fn new(
        program: &model::program::Program,
        constant: &semantic_types::Constant,
        types: &semantic_types::Types,
    ) -> ConstantText {
        ConstantText {
            ty: model::program::type_text(&program.modules, types, constant.ty),
            value: semantic_types::value_text(&constant.value, &types[constant.ty]).to_string(),
        }
    }
}
