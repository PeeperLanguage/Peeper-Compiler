//! A module's scope: the names its imports and top-level declarations bring
//! in, the functions of its types (`fn Point::name`) among them. The
//! declarations' names are the module's own table, made when it is loaded
//! (`project`'s `module_names`), so a body can use a name declared below it
//! or in another module. Its imports come first. Names of the prelude
//! (`core:global`) are not copied in; a lookup that misses goes on to the
//! prelude's exported names.

use diagnostics::suggest::nearest_name;
use model::DefId;
use model::ModuleId;
use model::entries;
use model::program::ImportKind;
use model::thir::Symbol;

use crate::Checker;

/// Whose name a scope entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Owner {
    /// The module's own: a top-level declaration or an import.
    Module,
    /// A function of the type that declaration declares (`fn Point::name`).
    Type(DefId),
}

impl Owner {
    /// What messages call the place its names are in.
    pub(crate) fn noun(self) -> &'static str {
        match self {
            Owner::Module => "module",
            Owner::Type(_) => "type",
        }
    }
}

impl<'p> Checker<'p> {
    /// What `name` of `owner` stands for in `module` alone: an import, then
    /// a declaration, of the module's own names; a function of a type.
    pub(crate) fn name_in(&self, module: ModuleId, owner: Owner, name: &str) -> Option<Symbol> {
        let names = &self.modules[module.index()].names;
        match owner {
            Owner::Module => (self.imports_of(module))
                .find(|&(imported, _)| imported == name)
                .map(|(_, symbol)| symbol)
                .or_else(|| {
                    let &index = names.declarations.get(name)?;
                    Some(self.declared_symbol(module, index))
                }),
            Owner::Type(owner) => {
                let &index = names.functions.get(&owner.index)?.get(name)?;
                Some(Symbol::Function(DefId { module, index }))
            }
        }
    }

    /// Every name of `owner` in `module` with what it stands for, in no
    /// order.
    pub(crate) fn names_in(
        &self,
        module: ModuleId,
        owner: Owner,
    ) -> Box<dyn Iterator<Item = (&'p str, Symbol)> + '_> {
        let names = &self.modules[module.index()].names;
        match owner {
            Owner::Module => {
                let declared = (names.declarations.iter())
                    .map(move |(name, &index)| (&**name, self.declared_symbol(module, index)));
                Box::new(self.imports_of(module).chain(declared))
            }
            Owner::Type(owner) => {
                let functions = names.functions.get(&owner.index).into_iter().flatten();
                Box::new(functions.map(move |(name, &index)| {
                    (&**name, Symbol::Function(DefId { module, index }))
                }))
            }
        }
    }

    /// The type the module being checked declares as `name`, which can have
    /// functions (`fn Point::name`, `Entry::is_type`); `None` for any other
    /// name. A type here is always this module's: imports bring in modules,
    /// and the prelude is not copied in.
    pub(crate) fn owner_named(&self, name: &str) -> Option<DefId> {
        match self.name_in(self.current_module(), Owner::Module, name) {
            Some(Symbol::Type(definition))
                if model::program::entry(self.modules, definition).is_type() =>
            {
                Some(definition)
            }
            _ => None,
        }
    }

    /// The prelude (`core:global`) of the module being checked; `None` while
    /// checking the prelude itself.
    pub(crate) fn prelude(&self) -> Option<ModuleId> {
        let imports = &self.module().imports;
        let prelude = imports
            .iter()
            .find(|import| import.kind == ImportKind::Prelude);
        prelude.map(|import| import.module)
    }

    /// The names `module`'s written imports bring in, with the modules.
    fn imports_of(&self, module: ModuleId) -> impl Iterator<Item = (&'p str, Symbol)> + use<'p> {
        let modules = self.modules;
        let importer = &modules[module.index()];
        (importer.imports.iter())
            .filter_map(|import| Some((import.name()?, Symbol::Module(import.module))))
    }

    /// What the declaration at `index` of `module` stands for by its name.
    fn declared_symbol(&self, module: ModuleId, index: u32) -> Symbol {
        let definition = DefId { module, index };
        match model::program::entry(self.modules, definition).kind {
            entries::EntryKind::Function(_) => Symbol::Function(definition),
            entries::EntryKind::Constant => Symbol::Constant(definition),
            entries::EntryKind::Struct { .. }
            | entries::EntryKind::Interface { .. }
            | entries::EntryKind::Enum
            | entries::EntryKind::Alias => Symbol::Type(definition),
        }
    }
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
    use model::DefId;
    use model::ModuleId;
    use model::machine::Machine;
    use model::program::Import;
    use model::program::ImportKind;
    use model::thir::Symbol;

    use super::Owner;
    use crate::Checker;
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
        let checker = Checker::new(&modules, Machine::named("x86_64-linux").unwrap(), false);
        let name = |name| checker.name_in(main, Owner::Module, name);
        assert_eq!(name("utils"), Some(Symbol::Module(utils)));
        let later = DefId {
            module: main,
            index: 1,
        };
        assert_eq!(name("later"), Some(Symbol::Function(later)));
        assert_eq!(name("global"), None, "the prelude is not copied in");
        let mut names: Vec<&str> = (checker.names_in(main, Owner::Module))
            .map(|(name, _)| name)
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["later", "utils", "utils"]);
    }
}
