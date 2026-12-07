//! A loaded program: its modules, each a parsed file with its resolved
//! imports, and what every phase asks of its declarations. `project` loads
//! one; nothing here reads a disk.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use diagnostics::Diagnostic;
use source::SourceFile;
use source::SourceMap;
use source::Span;

use crate::entries::Declarations;
use crate::entries::Entry;
use crate::entries::Names;
use crate::entries::Runs;
use crate::semantic_types::CheckedConstant;
use crate::semantic_types::ConstArgument;
use crate::semantic_types::Constant;
use crate::semantic_types::Naming;
use crate::semantic_types::TypeId;
use crate::semantic_types::Types;
use ids::DeclarationCopy;
use ids::DefId;
use ids::ModuleId;
use mir::constant;
use tree::ast;
use tree::ast::Ident;
use tree::ast::Tree;

/// One source file, read and parsed. Its source file is `ast.file`. What
/// `load` read never changes; what a compile finds, its scope included, is
/// kept by the compile (`check::Tables`).
#[derive(Clone)]
pub struct Module {
    pub path: String,         // import path, such as "myapp:utils/file" or "core:global"
    pub ast: Arc<Tree>,       // shared with the next load while its text stays the same
    pub imports: Vec<Import>, // in source order; the implicit prelude import last, in every module but the prelude
    /// What other modules and later phases read of each top-level
    /// declaration, by its slot (`entry`): `entries::module_entries` of
    /// `ast`, shared with the next load with it.
    pub declarations: Arc<Declarations>,
    /// Its declarations by name: `project`'s `module_names` of `ast`,
    /// shared with the next load with it.
    pub names: Arc<Names>,
    /// Its file on disk as it was before it was read, while the next load
    /// can tell a later write apart; `None` for an editor's text.
    pub stamp: Option<FileStamp>,
}

/// A file on disk, as the next load sees it unchanged without reading it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    pub modified: SystemTime,
    pub size: u64,
}

/// What other modules and later phases read of the declaration
/// `definition` of `modules`: its entry.
pub fn entry(modules: &[Module], definition: DefId) -> &Entry {
    modules[definition.module.index()]
        .declarations
        .entry(definition.index)
}

/// The declaration `definition` of `modules` names.
pub fn declaration(modules: &[Module], definition: DefId) -> &ast::Decl {
    let tree = &modules[definition.module.index()].ast;
    &tree.decls[entry(modules, definition).declaration]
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
    let file = &modules[definition.module.index()].ast.file;
    entry(modules, definition).declared_path(file)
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
            value: constant::Value::Float(bits),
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

/// The written import that brought a name into scope, by its importer
/// and its place among that module's resolved imports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImportId {
    pub importer: ModuleId,
    pub index: u32,
}

impl ImportId {
    pub fn resolve(self, modules: &[Module]) -> &Import {
        &modules[self.importer.index()].imports[self.index as usize]
    }
}

/// One resolved import of a module.
#[derive(Clone)]
pub struct Import {
    pub kind: ImportKind,
    pub module: ModuleId, // the imported module
}

/// Where an import comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportKind {
    /// The importer's `ast.imports[index]`, written in its file, which
    /// brings in `name`: its alias, else the last segment of the imported
    /// module's path. Kept here so another module's names are found
    /// without its tree.
    Declared { index: u32, name: Box<str> },
    /// The implicit import of `core:global`.
    Prelude,
}

impl ImportKind {
    /// The import as written in `importer`; `None` for the prelude's.
    pub fn declaration<'a>(&self, importer: &'a Tree) -> Option<&'a ast::Import> {
        match *self {
            ImportKind::Declared { index, .. } => Some(&importer.imports[index as usize]),
            ImportKind::Prelude => None,
        }
    }
}

impl Import {
    /// The name the import brings in; `None` for the prelude, whose names
    /// are looked up, not brought in.
    pub fn name(&self) -> Option<&str> {
        match &self.kind {
            ImportKind::Declared { name, .. } => Some(name),
            ImportKind::Prelude => None,
        }
    }
}

/// Every module reachable from an entry file.
pub struct Program {
    /// Each module by its id, which a load that follows another keeps for
    /// its path. A module the load before had and this one did not reach
    /// keeps its id and that load's module, so its path keeps the id, but it
    /// is not in `order`: walk `order`, never this list.
    pub modules: Vec<Module>,
    /// Each module of this load after the modules it imports; outside
    /// cycles, the same order every run. A program loaded afresh gives its
    /// modules the ids of this order.
    pub order: Vec<ModuleId>,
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
    /// Its files by module id, which find the file of a diagnostic's place.
    pub fn source_map(&self) -> SourceMap {
        SourceMap::new(
            (self.modules.iter())
                .map(|module| module.ast.file.clone())
                .collect(),
        )
    }

    /// The module read from `file`.
    pub fn module_of(&self, file: &Path) -> Option<&Module> {
        (self.order.iter())
            .map(|id| &self.modules[id.index()])
            .find(|module| Path::new(&module.ast.file.path) == file)
    }
}
