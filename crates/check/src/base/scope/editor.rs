//! Names at an editor cursor, using the same scope rules as checking.

use std::borrow::Cow;

use ids::DefId;
use ids::ModuleId;
use model::editor_facts;
use model::entries;
use model::semantic_types;
use model::semantic_types::TypeId;
use model::thir::Symbol;

use super::Owner;
use crate::Checker;

impl<'p> Checker<'_, 'p> {
    /// The names `resolve_global` finds in `definition`, with what each
    /// stands for, nearest first: its type
    /// parameters, of no type in its own check, then the built-in types,
    /// then what its module sees (`visible_symbols`).
    pub fn global_names(&mut self, definition: DefId) -> Vec<(&'p str, Symbol)> {
        let modules = self.modules;
        let file = &modules[definition.module.index()].ast.file;
        let entry = model::program::entry(modules, definition);
        let parameters = (entry.copy_parameters.iter().flatten()).map(|&declared| {
            let ty = TypeId::INVALID;
            (file.slice(declared), Symbol::TypeArgument { ty, declared })
        });
        let mut names: Vec<(&'p str, Symbol)> = parameters.collect();
        for name in model::semantic_types::builtin::builtin_names() {
            let ty = self
                .tables
                .types
                .builtin(name)
                .expect("a built-in name names a type");
            names.push((name, Symbol::Builtin(ty)));
        }
        names.extend(self.visible_symbols(definition.module));
        names
    }

    /// The names that may follow a path head, and its resolved owner type,
    /// as `resolve_path` finds them. Only exported names cross modules.
    pub fn path_names(
        &mut self,
        head: editor_facts::Fact,
        module: ModuleId,
    ) -> (Vec<(&'p str, Symbol)>, Option<TypeId>) {
        let (symbol, given) = match head.kind {
            editor_facts::FactKind::Name(symbol) => (Some(symbol), None),
            editor_facts::FactKind::PathType(ty) => (None, Some(ty)),
            _ => return (Vec::new(), None),
        };
        let Some((holder, owner, ty)) = self.names_after(symbol, given, head.span) else {
            return (Vec::new(), None);
        };
        let names = self
            .names_in(holder, owner)
            .filter(|&(name, _)| holder == module || model::program::is_exported(name))
            .collect();
        (names, ty)
    }

    /// The names that may follow `.` on a value of the type `ty`, of the
    /// table in use, written in `module`, with what each stands for: what
    /// `check_field` reads, `len` of an array, a slice or `&str`, which no
    /// declaration declares, a tuple's parts `0`, `1`, ..., which no source
    /// text holds, a struct's fields; then what a call with a dot
    /// finds (`method`), the functions taking `self` of the type the value
    /// is or points to, another module's only when exported, and an
    /// interface's methods. None for any other type, an open one included.
    pub fn member_names(
        &mut self,
        ty: TypeId,
        module: ModuleId,
    ) -> Vec<(Cow<'p, str>, Option<editor_facts::FactKind>)> {
        let viewed = self.tables.types[ty].pointee().unwrap_or(ty);
        if self.tables.types[viewed].elements().is_some()
            || self.tables.types[viewed].is_slice_shaped()
        {
            return vec![(Cow::Borrowed("len"), None)];
        }
        if let semantic_types::Type::Tuple { parts } = &self.tables.types[viewed] {
            let part = |(place, &part): (usize, _)| {
                let name = Cow::Owned(place.to_string());
                (name, Some(editor_facts::FactKind::Part(part)))
            };
            return parts.iter().enumerate().map(part).collect();
        }
        let Some(owner) = self.tables.types[viewed].definition() else {
            return Vec::new();
        };
        let modules = self.modules;
        // Its members, in order.
        let members: Vec<&'p str> = match model::program::entry(modules, owner).kind {
            entries::EntryKind::Struct { .. } => {
                model::program::field_names(modules, owner).collect()
            }
            entries::EntryKind::Interface { .. } => (model::program::method_names(modules, owner)
                .into_iter()
                .flatten())
            .collect(),
            _ => Vec::new(),
        };
        let member = |(place, name)| {
            let fact = editor_facts::FactKind::Member { owner, place };
            (Cow::Borrowed(name), Some(fact))
        };
        let mut names: Vec<_> = (0..).zip(members).map(member).collect();
        if let Some(declared_in) = self.functions_of(viewed) {
            let elsewhere = declared_in.module != module;
            let functions = self.names_in(declared_in.module, Owner::Type(declared_in));
            names.extend(
                functions
                    .filter(|&(name, symbol)| {
                        let Symbol::Function(function) = symbol else {
                            return false;
                        };
                        let takes_self = model::program::entry(modules, function)
                            .function()
                            .takes_self;
                        takes_self && (!elsewhere || model::program::is_exported(name))
                    })
                    .map(|(name, symbol)| {
                        (
                            Cow::Borrowed(name),
                            Some(editor_facts::FactKind::Name(symbol)),
                        )
                    }),
            );
        }
        names
    }
}
