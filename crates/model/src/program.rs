//! A loaded program: its modules, each a parsed file with its resolved
//! imports, and what every phase asks of its declarations. `project` loads
//! one; nothing here reads a disk.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use diagnostics::Diagnostic;
use source::SourceFile;
use source::Span;

use crate::DeclarationCopy;
use crate::DefId;
use crate::ModuleId;
use crate::constant::Value;
use crate::entries::Entry;
use crate::entries::EntryKind;
use crate::entries::FunctionEntry;
use crate::entries::Runs;
use crate::semantic_types::CheckedConstant;
use crate::semantic_types::ConstArgument;
use crate::semantic_types::Constant;
use crate::semantic_types::Naming;
use crate::semantic_types::TypeId;
use crate::semantic_types::Types;
use tree::ast;
use tree::ast::Ident;
use tree::ast::Tree;

/// One source file, read and parsed. Its source file is `ast.file`. What
/// `load` read never changes; what a compile finds, its scope included, is
/// kept by the compile (`check::Checker`).
pub struct Module {
    pub path: String,         // import path, such as "myapp:utils/file" or "core:global"
    pub ast: Arc<Tree>,       // shared with the next load while its text stays the same
    pub imports: Vec<Import>, // in source order; the implicit prelude import last, in every module but the prelude
    /// What other modules and later phases read of each top-level
    /// declaration, by its place (`entry`): `entries::module_entries` of
    /// `ast`, shared with the next load with it.
    pub entries: Arc<[Entry]>,
}

/// What other modules and later phases read of the declaration
/// `definition` of `modules`: its entry.
pub fn entry(modules: &[Module], definition: DefId) -> &Entry {
    &modules[definition.module.index()].entries[definition.index as usize]
}

/// The declaration `definition` of `modules` names.
pub fn declaration(modules: &[Module], definition: DefId) -> &ast::Decl {
    let tree = &modules[definition.module.index()].ast;
    &tree.decls[tree.declaration(definition.index)]
}

/// The function `definition`, as written.
pub fn function_declaration(modules: &[Module], definition: DefId) -> &ast::Function {
    match declaration(modules, definition) {
        ast::Decl::Function(function) => function,
        _ => unreachable!("`{definition:?}` is a function"),
    }
}

/// The text of the name the declaration `definition` of `modules` declares.
pub fn declared_text(modules: &[Module], definition: DefId) -> &str {
    let (name, file) = declared_name(modules, definition);
    name.text(file)
}

/// The name `naming` asks for in `modules`: a declaration's
/// (`declared_text`), or one of its type parameters' as written.
pub fn named_text(modules: &[Module], naming: Naming) -> &str {
    match naming {
        Naming::Declaration(definition) => declared_text(modules, definition),
        Naming::Parameter { definition, place } => {
            let span = entry(modules, definition).copy_parameters[place as usize]
                .expect("a type parameter's place");
            modules[definition.module.index()].ast.file.slice(span)
        }
    }
}

/// Whether other modules can use `name`: it starts with an upper case letter.
pub fn is_exported(name: &str) -> bool {
    name.starts_with(char::is_uppercase)
}

/// The name of the declaration `definition` of `modules` as a program calls
/// it: its own name, or `Owner::name` for a function of the type `Owner`.
pub fn declared_path(modules: &[Module], definition: DefId) -> String {
    let (name, file) = declared_name(modules, definition);
    let name = name.text(file);
    match &entry(modules, definition).kind {
        EntryKind::Function(FunctionEntry {
            owner: Some(owner), ..
        }) => format!("{}::{name}", owner.text(file)),
        _ => name.to_string(),
    }
}

/// The type `ty` of `types` as a message names it, each declared type by the
/// name its declaration in `modules` gives it (`Types::text`).
pub fn type_text(modules: &[Module], types: &Types, ty: TypeId) -> String {
    types.text(ty, |naming| named_text(modules, naming))
}

/// The name the declaration `definition` of `modules` declares, and the file
/// it is in.
pub fn declared_name(modules: &[Module], definition: DefId) -> (Ident, &Arc<SourceFile>) {
    (
        entry(modules, definition).name,
        &modules[definition.module.index()].ast.file,
    )
}

/// What a copy of the function with `signature`, in `tree`, is made for, in
/// the order its `ConstArguments` hold them: each type parameter of its
/// owner (`fn Box<T>::name`), each of its own, `<T>`, then each `const`
/// parameter. `Some` is where one that stands for a type
/// is named, `<T>` or `const T: type`; `None` is a `const` value.
pub fn copy_parameters(
    tree: &ast::Tree,
    signature: ast::Signature,
) -> impl Iterator<Item = Option<Span>> {
    let type_parameters = (tree.children.lists.items(signature.owner_parameters))
        .chain(tree.children.lists.items(signature.type_parameters))
        .map(|parameter| Some(tree.children.names.span(parameter)));
    let const_parameters = (tree.children.lists.items(signature.parameters))
        .map(|parameter| tree.children.params[parameter])
        .filter(|parameter| parameter.constant)
        .map(|parameter| {
            let is_type = matches!(tree.types[parameter.ty], ast::Type::Type);
            is_type.then_some(parameter.name.unwrap_or_default().span)
        });
    type_parameters.chain(const_parameters)
}

/// The C name of the function `definition` of a program the checker
/// accepted, if it is a C function (`Runs::C`).
pub fn c_symbol(modules: &[Module], definition: DefId) -> Option<String> {
    match &entry(modules, definition).function().runs {
        Runs::C { symbol } => {
            let symbol = symbol
                .as_deref()
                .expect("the checker reported a malformed `extern`");
            Some(symbol.to_string())
        }
        _ => None,
    }
}

/// The name the linker knows the function `definition` by: its `#[extern]`
/// name, else its module's path and its name (`myapp:util.Parse`).
pub fn symbol(modules: &[Module], definition: DefId) -> String {
    c_symbol(modules, definition).unwrap_or_else(|| {
        let path = &modules[definition.module.index()].path;
        let name = declared_path(modules, definition);
        format!("{path}.{name}")
    })
}

/// The name the linker knows the copy `copy` by: its function's `symbol`,
/// with its `const` arguments, each type by its module's path and name
/// (`myapp:main.New<myapp:main.Node>`), so two modules' types of one name
/// make two names, and each float value by its bits, as two NaNs print
/// alike.
pub fn copy_symbol(modules: &[Module], types: &Types, copy: DeclarationCopy) -> String {
    let qualified = |naming: Naming| {
        let Naming::Declaration(definition) = naming else {
            unreachable!("a copy is made for known types")
        };
        let path = &modules[definition.module.index()].path;
        format!("{path}.{}", declared_text(modules, definition))
    };
    let name = symbol(modules, copy.definition);
    let given = types.arguments(copy.arguments);
    if given.is_empty() {
        return name;
    }
    let text = |argument: &ConstArgument| match argument {
        ConstArgument::Value(CheckedConstant::Known(Constant {
            value: Value::Float(bits),
            ..
        })) => format!("{bits:#x}"),
        _ => types.argument_text(argument, qualified),
    };
    let texts: Vec<String> = given.iter().map(text).collect();
    format!("{name}<{}>", texts.join(", "))
}

/// The copy `copy` as a program names it: its declared path, with its
/// `const` arguments as Peeper text (`Stack.New<Node>`); what messages,
/// dumps and a debugger show.
pub fn copy_name(modules: &[Module], types: &Types, copy: DeclarationCopy) -> String {
    let declared = declared_path(modules, copy.definition);
    types.copy_text(declared, copy.arguments, |naming| {
        named_text(modules, naming)
    })
}

/// The names of the fields of the struct declaration `definition` of
/// `modules`, in order.
pub fn field_names(modules: &[Module], definition: DefId) -> impl Iterator<Item = &str> {
    let file = &modules[definition.module.index()].ast.file;
    (entry(modules, definition).fields().iter()).map(|field| field.text(file))
}

/// The names of the methods of the interface `definition` of `modules`, in
/// order; `None` when it declares something else.
pub fn method_names(modules: &[Module], definition: DefId) -> Option<impl Iterator<Item = &str>> {
    let file = &modules[definition.module.index()].ast.file;
    let methods = entry(modules, definition).methods()?;
    Some(methods.iter().map(|method| method.text(file)))
}

/// The method declarations of the interface `definition`, in order; `None`
/// when it declares something else. The parser puts only functions in one.
pub fn interface_methods(
    modules: &[Module],
    definition: DefId,
) -> Option<impl ExactSizeIterator<Item = &ast::Function>> {
    let tree = &modules[definition.module.index()].ast;
    let &ast::Decl::Type(written) = declaration(modules, definition) else {
        return None;
    };
    let ast::Type::Interface { methods } = tree.types[written.ty] else {
        return None;
    };
    Some(
        tree.children
            .lists
            .items(methods)
            .map(|method| match &tree.decls[method] {
                ast::Decl::Function(function) => function,
                _ => unreachable!("an interface holds functions"),
            }),
    )
}

/// One resolved import of a module.
pub struct Import {
    pub kind: ImportKind,
    pub module: ModuleId, // the imported module
}

/// Where an import comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportKind {
    /// The importer's `ast.imports[i]`, written in its file.
    Declared(u32),
    /// The implicit import of `core:global`.
    Prelude,
}

impl ImportKind {
    /// The import as written in `importer`; `None` for the prelude's.
    pub fn declaration(self, importer: &Tree) -> Option<&ast::Import> {
        match self {
            ImportKind::Declared(index) => Some(&importer.imports[index as usize]),
            ImportKind::Prelude => None,
        }
    }
}

impl Import {
    /// The name the import brings into `importer`, and where it is written:
    /// its alias, else the last segment of the imported module's path (in
    /// `modules`), at the import. `None` for the prelude, whose names are
    /// looked up, not brought in.
    pub fn name<'a>(&self, importer: &'a Module, modules: &'a [Module]) -> Option<(&'a str, Span)> {
        let declaration = self.kind.declaration(&importer.ast)?;
        let name = match declaration.alias {
            Some(alias) => alias.text(&importer.ast.file),
            None => default_alias(&modules[self.module.index()].path),
        };
        Some((name, declaration.span))
    }
}

/// The name an import without `as` gets: the last segment of the imported
/// module's path, such as "file" for "myapp:utils/file".
pub fn default_alias(path: &str) -> &str {
    &path[path.rfind(['/', ':']).map_or(0, |i| i + 1)..]
}

/// Every module reachable from an entry file.
pub struct Program {
    /// Each module after the modules it imports; outside cycles, the same
    /// order every run.
    pub modules: Vec<Module>,
    /// What loading found: import cycles first, then each module's errors,
    /// in the program's order. One list for the whole program, because every
    /// load reads every module again; what a compile finds is kept per
    /// module instead (`compile::Results`), so an unchanged module can reuse it.
    pub diagnostics: Vec<Diagnostic>,
    /// Whether the program can be checked: every import brings in its
    /// module, and no import cycle was found; a missing module would only
    /// add reports of it. A tree with a hole (`ast::Tree::complete`) is
    /// checked, so an editor has its facts while a line is half typed, but
    /// what the check reports waits until the hole is gone
    /// (`compile::reported`).
    pub checkable: bool,
    /// The project folder the program was loaded from (`Project::root`),
    /// which panic messages name its files from, so a program is the same
    /// wherever its project is.
    pub root: PathBuf,
    /// The module of the project's entry file, which must declare `main`;
    /// `None` for a library.
    pub entry: Option<ModuleId>,
}

impl Program {
    /// The module read from `file`.
    pub fn module_of(&self, file: &Path) -> Option<&Module> {
        self.modules
            .iter()
            .find(|module| Path::new(&module.ast.file.path) == file)
    }
}
