//! A module's scope: the names its imports and top-level declarations bring
//! in, the functions of its types (`fn Point::name`) among them. The
//! declarations' names are the module's own table, made when it is loaded
//! (`project`'s `module_names`), so a body can use a name declared below it
//! or in another module. Its imports come first. Names of the prelude
//! (`core:global`) are not copied in; a lookup that misses goes on to the
//! prelude's exported names.

mod editor;

use arena::Id;
use arena::List;
use diagnostics::Diagnostic;
use diagnostics::suggest::nearest_name;
use ids::ConstArguments;
use ids::DefId;
use ids::ModuleId;
use model::editor_facts;
use model::program::ImportId;
use model::program::ImportKind;
use model::semantic_types;
use model::thir::Symbol;
use rustc_hash::FxHashMap;
use source::Span;
use tree::ast;

use crate::Checker;

/// Whose name a scope entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Owner {
    /// The module's own: a top-level declaration or an import.
    Module,
    /// A function of the type that declaration declares (`fn Point::name`).
    Type(DefId),
}

impl<'p> Checker<'_, 'p> {
    /// What `name` of `owner` stands for in `module` alone (`name_of`),
    /// read for the module being checked (`read_name`).
    pub(crate) fn name_in(&mut self, module: ModuleId, owner: Owner, name: &str) -> Option<Symbol> {
        let found = name_of(self.modules, module, owner, name);
        match found {
            Some(
                Symbol::Function(definition)
                | Symbol::Type(definition)
                | Symbol::Constant(definition),
            ) => {
                self.read_found(module, owner, definition);
            }
            _ => self.read_name(module, owner, name),
        }
        found
    }

    /// Every name of `owner` in `module` with what it stands for (`names_of`),
    /// read for the module being checked (`read_names`).
    pub(crate) fn names_in(
        &mut self,
        module: ModuleId,
        owner: Owner,
    ) -> impl Iterator<Item = (&'p str, Symbol)> + use<'p> {
        self.read_names(module, owner);
        names_of(self.modules, module, owner)
    }

    /// The type the module being checked declares as `name`, which can have
    /// functions (`fn Point::name`, `Entry::is_type`); `None` for any other
    /// name. A type here is always this module's: imports bring in modules,
    /// and the prelude is not copied in.
    pub(crate) fn owner_named(&mut self, name: &str) -> Option<DefId> {
        match self.name_in(self.current_module(), Owner::Module, name) {
            Some(Symbol::Type(definition))
                if model::program::entry(self.modules, definition).is_type() =>
            {
                Some(definition)
            }
            _ => None,
        }
    }

    /// The prelude (`core:global`) of `module`; `None` for the prelude
    /// itself.
    pub(crate) fn prelude(&self, module: ModuleId) -> Option<ModuleId> {
        let imports = &self.modules[module.index()].imports;
        let prelude = imports
            .iter()
            .find(|import| import.kind == ImportKind::Prelude);
        prelude.map(|import| import.module)
    }

    /// What `name` stands for at the top level: a type parameter of the
    /// function or struct being checked, `<T>` or `const T: type`, the type
    /// it is given (`Frame::arguments`; a `const` value is a local of the
    /// body); else what it stands for around the declaration
    /// (`resolve_around`).
    pub(crate) fn resolve_global(&mut self, name: &str) -> Option<Symbol> {
        let frame = self
            .tables
            .stack
            .last()
            .expect("a declaration is being checked");
        if frame.arguments != ConstArguments::NONE {
            let file = &self.module().ast.file;
            let found = (model::program::entry(self.modules, frame.definition)
                .copy_parameters
                .iter())
            .copied()
            .enumerate()
            .find(|(_, parameter)| parameter.is_some_and(|written| file.slice(written) == name));
            if let Some((place, Some(declared))) = found
                && let semantic_types::ConstArgument::Type(ty) =
                    self.tables.types.arguments(frame.arguments)[place]
            {
                return Some(Symbol::TypeArgument { ty, declared });
            }
        }
        self.resolve_around(name)
    }

    /// What `name` stands for around the declaration being checked: a
    /// built-in type, which no declaration takes the name of; else a name in
    /// the module's scope; else an exported name of the prelude.
    fn resolve_around(&mut self, name: &str) -> Option<Symbol> {
        if let Some(builtin) = self.tables.types.builtin(name) {
            return Some(Symbol::Builtin(builtin));
        }
        if let Some(symbol) = self.name_in(self.current_module(), Owner::Module, name) {
            return Some(symbol);
        }
        let prelude = self.prelude(self.current_module())?;
        (self.name_in(prelude, Owner::Module, name))
            .filter(|&symbol| prelude_shares(self.modules, name, symbol))
    }

    /// Reports the name written at `span`, given to `what` ("a value"), when
    /// it stands for `symbol`, a type, which it would hide; gives whether it
    /// did.
    pub(crate) fn report_type_name_taken(
        &mut self,
        span: Span,
        symbol: Option<Symbol>,
        what: &str,
    ) -> bool {
        let declared = match symbol {
            Some(Symbol::Builtin(_) | Symbol::TypeArgument { .. }) => None,
            Some(Symbol::Type(definition)) => Some(definition),
            _ => return false,
        };
        let text = self.module().ast.file.slice(span);
        let mut diagnostic =
            Diagnostic::type_name_taken(self.current_declaration(), text, what, span);
        if let Some(definition) = declared {
            let (declared, _) = model::program::declared_name(self.modules, definition);
            diagnostic = diagnostic.label(definition, declared.span, "the type is declared here");
        }
        self.report(diagnostic);
        true
    }

    /// Reports each of `parameters`, where a declaration names its type
    /// parameters, that stands for a type around it (`resolve_around`),
    /// which it would hide inside; gives whether one did.
    pub(crate) fn report_type_named_parameters(&mut self, parameters: &[Span]) -> bool {
        let mut reported = false;
        for &parameter in parameters {
            let name = self.module().ast.file.slice(parameter);
            let symbol = self.resolve_around(name);
            reported |= self.report_type_name_taken(parameter, symbol, "a type parameter");
        }
        reported
    }

    /// What the path written as the type expression `path` stands for:
    /// `module::name`, `Type::name` for a function of `Type`, or
    /// `module::Type::name`; with the type before a type's function given
    /// type arguments, `Box::<i32>::name` or `module::Box::<i32>::name`, or
    /// an alias such as `IntBox`, whose arguments give the owner's
    /// parameters first (`copy_called`). The type arguments written after
    /// the last name come back with it: a type's (`resolve_type`). A path
    /// that names nothing or is not supported is reported. Another module's
    /// name is reachable only if it starts with an upper case letter.
    pub(crate) fn resolve_path(
        &mut self,
        path: Id<ast::Type>,
    ) -> Option<(Symbol, Option<semantic_types::TypeId>, List<ast::Type>)> {
        let tree = &self.module().ast;
        let span = tree.types.span(path);
        // A `Type::Generic` alone, as `Box<T>`, is one segment.
        let segments: Vec<Id<ast::Type>> = match tree.types[path] {
            ast::Type::Path(segments) => tree.children.lists.items(segments).collect(),
            _ => vec![path],
        };
        // Each segment is a name, given type arguments or not: its name, its
        // arguments, and where it is written.
        let mut named = Vec::with_capacity(segments.len());
        for segment in segments {
            let written = tree.types.span(segment);
            match tree.types[segment] {
                ast::Type::Name => named.push((written, List::EMPTY, written)),
                ast::Type::Generic { name, arguments } => {
                    named.push((name.span, arguments, written));
                }
                _ => {
                    self.not_supported(span, "paths with type arguments");
                    return None;
                }
            }
        }
        let (&(mut head_span, mut arguments, mut written), rest) =
            named.split_first().expect("a path has a name");
        let mut head = tree.file.slice(head_span);
        let Some(mut symbol) = self.resolve_global(head) else {
            self.report_unknown_name(head, head_span, std::iter::empty());
            return None;
        };
        self.record(head_span, editor_facts::FactKind::Name(symbol));
        // Each name after the first is looked up in what the one before it
        // names: a module's own names, or a type's functions, which the
        // module that declares the type holds under the type's id.
        let mut owner_type = None;
        for &(member_span, member_arguments, member_written) in rest {
            // A type given arguments before its function: its copy's.
            let given_type = if arguments.is_empty() {
                None
            } else {
                let named = self.type_named_by(symbol, head_span, arguments, written);
                let ty = self.value_type_at(named, written);
                if ty == semantic_types::TypeId::INVALID {
                    return None; // reported
                }
                self.record(written, editor_facts::FactKind::PathType(ty));
                Some(ty)
            };
            let Some((module, owner, head_type)) =
                self.names_after(Some(symbol), given_type, head_span)
            else {
                let message = match symbol {
                    Symbol::Type(_) | Symbol::Builtin(_) | Symbol::TypeArgument { .. } => {
                        format!("`{head}` has no functions")
                    }
                    _ => format!("`{head}` is not a module or a type"),
                };
                self.error(diagnostics::INVALID_OPERATION, message, head_span);
                return None;
            };
            symbol = self.member(module, owner, head, member_span)?;
            (head, head_span) = (tree.file.slice(member_span), member_span);
            (arguments, written) = (member_arguments, member_written);
            owner_type = head_type;
        }
        Some((symbol, owner_type, arguments))
    }

    /// What the path `path`, written as a value, stands for
    /// (`resolve_path`): a value is given no type arguments after its name.
    pub(crate) fn resolve_value_path(
        &mut self,
        path: Id<ast::Type>,
    ) -> Option<(Symbol, Option<semantic_types::TypeId>)> {
        let resolved = self.resolve_path(path)?;
        self.as_value_path(path, resolved)
    }

    /// What `resolve_path` found the path `path` to stand for, written as a
    /// value: one given type arguments after its name is reported.
    pub(crate) fn as_value_path(
        &mut self,
        path: Id<ast::Type>,
        (symbol, owner_type, arguments): (Symbol, Option<semantic_types::TypeId>, List<ast::Type>),
    ) -> Option<(Symbol, Option<semantic_types::TypeId>)> {
        if !arguments.is_empty() {
            let span = self.module().ast.types.span(path);
            self.not_supported(span, "paths with type arguments");
            return None;
        }
        Some((symbol, owner_type))
    }

    /// Where the names written after `symbol::`, named at `head_span`, are:
    /// an imported module's own names, or the functions of the type
    /// `symbol` names, `given` when written with its arguments
    /// (`Box::<i32>::`), which its declaration holds; with that type, which
    /// gives an alias's arguments too (`IntBox::`). `None` for any other
    /// name, or a type without functions.
    fn names_after(
        &mut self,
        symbol: Option<Symbol>,
        given: Option<semantic_types::TypeId>,
        head_span: Span,
    ) -> Option<(ModuleId, Owner, Option<semantic_types::TypeId>)> {
        if let Some(Symbol::Module(import)) = symbol {
            return Some((import.resolve(self.modules).module, Owner::Module, None));
        }
        let ty = match (symbol, given) {
            (_, Some(ty)) => ty,
            (Some(Symbol::Type(definition)), None) => self.named_type(definition, head_span),
            _ => return None,
        };
        let owner = self.functions_of(self.tables.types.real(ty))?;
        Some((owner.module, Owner::Type(owner), Some(ty)))
    }

    /// The declaration whose functions (`fn Point::name`) a value of the type
    /// `ty` has; `None` for a type with none. Calls with a dot, paths and
    /// interfaces all find a type's functions through it.
    pub(crate) fn functions_of(&self, ty: semantic_types::TypeId) -> Option<DefId> {
        (self.tables.types[ty].definition())
            .filter(|&owner| model::program::entry(self.modules, owner).is_type())
    }

    /// What the name written at `span` stands for among the names of `owner`
    /// in `module`: the module's own names, or the functions of a type.
    /// `head` names where, for messages: "module `utils`", "type `Point`".
    /// An unknown name is reported with the nearest one; another module's
    /// name is reachable only if it starts with an upper case letter.
    pub(crate) fn member(
        &mut self,
        module: ModuleId,
        owner: Owner,
        head: &str,
        span: Span,
    ) -> Option<Symbol> {
        let file = &self.module().ast.file;
        let name = file.slice(span);
        let elsewhere = module != self.current_module();
        let Some(found) = self.name_in(module, owner, name) else {
            let declared = self.names_in(module, owner).map(|(declared, _)| declared);
            let meant = nearest(
                name,
                std::iter::empty(),
                declared.filter(|declared| !elsewhere || model::program::is_exported(declared)),
            );
            let kind = match owner {
                Owner::Module => "module",
                Owner::Type(_) => "type",
            };
            let message = format!("unknown name `{name}` in {kind} `{head}`");
            self.report_unknown(diagnostics::UNDEFINED_NAME, span, message, meant);
            return None;
        };
        self.record(span, editor_facts::FactKind::named(found));
        if elsewhere && !model::program::is_exported(name) {
            self.report(
                Diagnostic::new(
                    diagnostics::NOT_EXPORTED,
                    format!("`{name}` is not exported from `{head}`"),
                )
                .label(self.current_declaration(), span, "")
                .note(
                    "names that start with an upper case letter are exported; others are private",
                ),
            );
            return None;
        }
        Some(found)
    }

    /// Reports `name`, written at `span`, which nothing in scope declares,
    /// with the nearest of `locals` and the top-level names.
    pub(crate) fn report_unknown_name<'a>(
        &mut self,
        name: &str,
        span: Span,
        locals: impl Iterator<Item = &'a str>,
    ) {
        let module = self.current_module();
        let globals = self.visible_symbols(module).map(|(declared, _)| declared);
        let meant = nearest(name, locals, globals);
        let message = format!("unknown name `{name}`");
        self.report_unknown(diagnostics::UNDEFINED_NAME, span, message, meant);
    }

    /// The names `module` uses unqualified, with what each stands for: its
    /// scope's, then the prelude's exported ones.
    pub(crate) fn visible_symbols(
        &mut self,
        module: ModuleId,
    ) -> impl Iterator<Item = (&'p str, Symbol)> + 'p {
        let modules = self.modules;
        let prelude = (self.prelude(module)).map(|prelude| self.names_in(prelude, Owner::Module));
        let exported = (prelude.into_iter().flatten())
            .filter(move |&(name, symbol)| prelude_shares(modules, name, symbol));
        (self.names_in(module, Owner::Module)).chain(exported)
    }
}

/// The declarations `owner` holds in `module` of `modules` by name, each by
/// its place: the module's own, or the type's functions.
fn declared_names(
    modules: &[model::program::Module],
    module: ModuleId,
    owner: Owner,
) -> Option<&FxHashMap<Box<str>, u32>> {
    let names = &modules[module.index()].names;
    match owner {
        Owner::Module => Some(&names.declarations),
        Owner::Type(owner) => names.functions.get(&owner.index),
    }
}

/// What `name` of `owner` stands for in `module` of `modules` alone: an
/// import, then a declaration, of the module's own names; a case or a
/// function of a type.
pub(super) fn name_of(
    modules: &[model::program::Module],
    module: ModuleId,
    owner: Owner,
    name: &str,
) -> Option<Symbol> {
    let mut imports = imports_of(modules, module, owner);
    if let Some((_, symbol)) = imports.find(|&(imported, _)| imported == name) {
        return Some(symbol);
    }
    let mut cases = cases_of(modules, owner);
    if let Some((_, symbol)) = cases.find(|&(case, _)| case == name) {
        return Some(symbol);
    }
    let &index = declared_names(modules, module, owner)?.get(name)?;
    Some(Symbol::declared(modules, DefId { module, index }))
}

/// Every name of `owner` in `module` of `modules` with what it stands for,
/// imports first, in no order otherwise; a name declared again, or an
/// import's, comes once for each.
pub(crate) fn names_of(
    modules: &[model::program::Module],
    module: ModuleId,
    owner: Owner,
) -> impl Iterator<Item = (&str, Symbol)> {
    let declared = (declared_names(modules, module, owner).into_iter().flatten())
        .map(move |(name, &index)| (&**name, Symbol::declared(modules, DefId { module, index })));
    (imports_of(modules, module, owner).chain(cases_of(modules, owner))).chain(declared)
}

/// The cases of `owner`, when it is an enum type, with what each stands
/// for; a name never stands for both a case and a function of one type
/// (`module_names`).
fn cases_of(
    modules: &[model::program::Module],
    owner: Owner,
) -> impl Iterator<Item = (&str, Symbol)> {
    let owner = match owner {
        Owner::Type(owner) => Some(owner),
        Owner::Module => None,
    };
    owner.into_iter().flat_map(move |owner| {
        let declared_in = &modules[owner.module.index()];
        // An earlier compile's reads, checked again after an edit, may name
        // a type this load no longer declares.
        let entry = declared_in.declarations.get(owner.index);
        let cases = entry.and_then(|entry| entry.cases()).unwrap_or_default();
        let file = &declared_in.ast.file;
        (cases.iter().enumerate()).map(move |(place, case)| {
            let place = place as u32;
            (case.text(file), Symbol::Case { owner, place })
        })
    })
}

/// The names `module`'s written imports bring in among the names of
/// `owner`, with the modules: none among a type's functions.
fn imports_of(
    modules: &[model::program::Module],
    module: ModuleId,
    owner: Owner,
) -> impl Iterator<Item = (&str, Symbol)> {
    let imports = (owner == Owner::Module).then(|| modules[module.index()].imports.iter());
    (imports.into_iter().flatten().enumerate()).filter_map(move |(index, import)| {
        let resolved = ImportId {
            importer: module,
            index: index as u32,
        };
        Some((import.name()?, Symbol::Module(resolved)))
    })
}

/// Whether every module sees the prelude's `name`, which stands for
/// `symbol`: it is exported, or a `#[builtin]` function, which is part of
/// the language.
fn prelude_shares(modules: &[model::program::Module], name: &str, symbol: Symbol) -> bool {
    let builtin = |definition| model::program::entry(modules, definition).is_builtin();
    model::program::is_exported(name)
        || matches!(symbol, Symbol::Function(definition) if builtin(definition))
}

/// The name nearest to `name` (`nearest_name`): one of `first`, else one of
/// `declared`. A name of `first` wins a tie. Declared names come in hash
/// order, which cannot change the answer: two names that tie suggest nothing.
pub(crate) fn nearest<'d, 'f: 'd>(
    name: &str,
    first: impl Iterator<Item = &'f str>,
    declared: impl Iterator<Item = &'d str>,
) -> Option<String> {
    // `first` may live longer than `declared` (built-in names are
    // `'static`); each is shortened to `declared`'s lifetime so both chain.
    let candidates = first
        .map(|first| -> (&'d str, i32) { (first, 0) })
        .chain(declared.map(|declared| (declared, 1)));
    nearest_name(name, candidates).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use ids::DefId;
    use ids::ModuleId;
    use model::program::Import;
    use model::program::ImportId;
    use model::program::ImportKind;
    use model::thir::Symbol;

    use super::Owner;
    use super::name_of;
    use super::names_of;
    use crate::testing::module;

    #[test]
    fn imports_come_first_and_the_prelude_is_not_copied_in() {
        let utils = ModuleId::from_index(0);
        let global = ModuleId::from_index(1);
        let main = ModuleId::from_index(2);
        let imports = vec![
            Import {
                kind: ImportKind::Declared {
                    index: 0,
                    name: "utils".into(),
                },
                module: utils,
            },
            Import {
                kind: ImportKind::Prelude,
                module: global,
            },
        ];
        let modules = [
            module("app:utils", "", Vec::new()),
            module("core:global", "fn global() {}", Vec::new()),
            // `utils` is declared too, which loading reports: the import
            // keeps the name.
            module(
                "app:main",
                "import \"app:utils\";\nfn utils() {}\nfn later() {}\n",
                imports,
            ),
        ];
        let name = |name| name_of(&modules, main, Owner::Module, name);
        assert_eq!(
            name("utils"),
            Some(Symbol::Module(ImportId {
                importer: main,
                index: 0,
            }))
        );
        let later = DefId {
            module: main,
            index: 1,
        };
        assert_eq!(name("later"), Some(Symbol::Function(later)));
        assert_eq!(name("global"), None, "the prelude is not copied in");
        let mut names: Vec<&str> = (names_of(&modules, main, Owner::Module))
            .map(|(name, _)| name)
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["later", "utils", "utils"]);
    }
}
