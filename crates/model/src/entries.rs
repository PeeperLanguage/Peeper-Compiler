//! What every phase reads of a module's top-level declarations besides
//! their checked results: each one's entry, made from the module's tree
//! when it is loaded (`project`'s `module_entries`). A phase that may be given
//! another module's declaration reads its entry, never that module's tree;
//! only work in that module's context reads it (the checker's
//! `declaration`).
//! Entries hold places in the module's file (`ast.file`), not text.

use std::hash::Hash;
use std::hash::Hasher;

use rustc_hash::FxHashMap;
use source::SourceFile;
use source::Span;
use tree::ast::Ident;

/// What other modules and later phases read of one declaration.
pub struct Entry {
    pub name: Ident,
    /// All of its text, which another module's copy of it is made from.
    pub declaration: Span,
    /// What a copy of it is made for, in order (`program::copy_parameters`
    /// for a function, a type's `<T>`): where each that stands for a type
    /// is named, `None` for a `const` value.
    pub copy_parameters: Box<[Option<Span>]>,
    pub kind: EntryKind,
}

/// Which declaration an entry is of, with what others read of that kind.
pub enum EntryKind {
    Function(FunctionEntry),
    /// A struct, with its fields' names in order.
    Struct {
        fields: Box<[Ident]>,
    },
    /// An interface, with its methods' names in order.
    Interface {
        methods: Box<[Ident]>,
    },
    Enum,
    Alias,
    Constant,
}

/// What others read of a function besides its name.
pub struct FunctionEntry {
    /// `Point` in `fn Point::name`.
    pub owner: Option<Ident>,
    pub runs: Runs,
    /// Whether its first parameter is `self`.
    pub takes_self: bool,
    /// What a call gives each of its parameters, in order.
    pub parameters: Box<[ParameterKind]>,
    /// How many of its owner's type parameters it names: the `T` of
    /// `fn Box<T>::name`.
    pub owner_parameters: usize,
    /// How many `<T>` it declares, its owner's not counted.
    pub type_parameters: usize,
}

/// What a call gives one parameter of a function.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum ParameterKind {
    /// A value, of the type the function's own type gives it.
    Value,
    /// `...T`: the rest of the arguments.
    Variadic,
    /// `const T: type`: a type.
    Type,
    /// A `const` value.
    Constant,
}

/// What a call of a function runs. A function written with more than one
/// is the first of them here, as its own check reads it, which reports the
/// rest.
#[derive(PartialEq, Eq)]
pub enum Runs {
    /// A C function (`#[extern("name")]`): the name it is linked by, or
    /// where a malformed `extern` is written, which its check reports. A
    /// malformed one still makes it a C function, so its signature gets
    /// C's rules.
    C {
        symbol: Result<Box<str>, Span>,
    },
    /// The compiler's answer (`#[builtin]`).
    Builtin,
    Body,
    /// Nothing: a function with neither, reported where declared.
    Nothing,
}

/// The declarations of a module by name, each by its place: what its
/// top-level names and its types' functions (`fn Point::name`) stand for.
/// A name declared twice keeps its first place. Its imports are not here:
/// which of them resolve can change while the text does not, and this is
/// kept with the tree. Made by `project`'s `module_names`.
#[derive(Default)]
pub struct Names {
    /// Each top-level name but a type's function.
    pub declarations: FxHashMap<Box<str>, u32>,
    /// Each type's functions, by the type's place, then their names.
    pub functions: FxHashMap<u32, FxHashMap<Box<str>, u32>>,
}

/// The name of the attribute that makes a function a C function.
pub const EXTERN_ATTRIBUTE: &str = "extern";

/// The name of the attribute on a function the compiler answers itself:
/// it has no body, and a call of it is a constant the checker works out
/// from the type it is given.
pub const BUILTIN_ATTRIBUTE: &str = "builtin";

impl Entry {
    /// A struct's fields' names, in order.
    pub fn fields(&self) -> &[Ident] {
        match &self.kind {
            EntryKind::Struct { fields } => fields,
            _ => unreachable!("only a struct has fields"),
        }
    }

    /// An interface's methods' names, in order; `None` for any other
    /// declaration.
    pub fn methods(&self) -> Option<&[Ident]> {
        match &self.kind {
            EntryKind::Interface { methods } => Some(methods),
            _ => None,
        }
    }

    /// What it holds as a function.
    pub fn function(&self) -> &FunctionEntry {
        match &self.kind {
            EntryKind::Function(function) => function,
            _ => unreachable!("only a function is called"),
        }
    }

    /// Whether it declares a type, which can have functions
    /// (`fn Point::name`); an alias names a type declared elsewhere.
    pub fn is_type(&self) -> bool {
        matches!(
            self.kind,
            EntryKind::Struct { .. } | EntryKind::Interface { .. } | EntryKind::Enum
        )
    }

    /// Whether it is a `#[builtin]` function.
    pub fn is_builtin(&self) -> bool {
        matches!(&self.kind, EntryKind::Function(function) if function.runs == Runs::Builtin)
    }

    /// Feeds what it holds to `hasher` by its text in `file`, not by its
    /// places, which an edit before it moves. Every field is named, so a new
    /// one is fed or left out on purpose.
    pub fn hash_text<H: Hasher>(&self, file: &SourceFile, hasher: &mut H) {
        let text = |names: &[Ident], hasher: &mut H| {
            for name in names {
                name.text(file).hash(hasher);
            }
        };
        let Entry {
            name,
            declaration: _, // a place
            copy_parameters,
            kind,
        } = self;
        name.text(file).hash(hasher);
        (copy_parameters.iter())
            .map(|place| place.map(|span| file.slice(span)))
            .for_each(|written| written.hash(hasher));
        std::mem::discriminant(kind).hash(hasher);
        match kind {
            EntryKind::Function(FunctionEntry {
                owner,
                runs,
                takes_self,
                parameters,
                owner_parameters,
                type_parameters,
            }) => {
                owner.map(|ident| ident.text(file)).hash(hasher);
                std::mem::discriminant(runs).hash(hasher);
                match runs {
                    Runs::C { symbol } => symbol.as_ref().ok().hash(hasher),
                    Runs::Builtin | Runs::Body | Runs::Nothing => {}
                }
                takes_self.hash(hasher);
                parameters.hash(hasher);
                owner_parameters.hash(hasher);
                type_parameters.hash(hasher);
            }
            EntryKind::Struct { fields } => text(fields, hasher),
            EntryKind::Interface { methods } => text(methods, hasher),
            EntryKind::Enum | EntryKind::Alias | EntryKind::Constant => {}
        }
    }
}
