//! What every phase reads of a module's top-level declarations besides
//! their checked results: each one's entry, made from the module's tree
//! when it is loaded (`project`'s `module_entries`). A phase that may be given
//! another module's declaration reads its entry, never that module's tree;
//! only work in that module's context reads it (the checker's
//! `declaration`).
//! Entries hold places in the module's file (`ast.file`) and tree, not text.

use std::hash::Hash;
use std::hash::Hasher;

use arena::Id;
use rustc_hash::FxHashMap;
use source::SourceFile;
use source::Span;
use tree::ast;
use tree::ast::Ident;

/// What other modules and later phases read of one declaration.
pub struct Entry {
    pub name: Ident,
    /// Its node in its module's tree, whose text another module's copy of
    /// it is made from.
    pub declaration: Id<ast::Decl>,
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
    /// An enum, with its cases' names in order.
    Enum {
        cases: Box<[Ident]>,
    },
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
    /// Written `unsafe fn`.
    pub marked_unsafe: bool,
}

impl FunctionEntry {
    /// Whether a call of it is `unsafe` code: it is an `unsafe fn`,
    /// or C runs it.
    pub fn unsafe_to_call(&self) -> bool {
        self.marked_unsafe || matches!(self.runs, Runs::C { .. })
    }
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

/// A module's top-level declarations, each in its slot, its `DefId::index`.
/// A key, a declared path and which of the declarations with that path it
/// is, keeps one slot while loads follow each other, so the same text gives
/// the same slots. A removed declaration leaves its slot empty, keeping its
/// key for one written again; every walk goes in source order (`in_order`),
/// so no one reads an empty slot.
#[derive(Default)]
pub struct Declarations {
    entries: Vec<Option<Entry>>, // by slot
    order: Vec<u32>,             // the slots in source order
    /// The key of each empty slot.
    removed: FxHashMap<(String, u32), u32>,
}

/// The declarations of a module by name, each by its slot: what its
/// top-level names and its types' functions (`fn Point::name`) stand for.
/// A name declared twice keeps its first slot. Its imports are not here:
/// which of them resolve can change while the text does not, and this is
/// kept with the tree. Made by `project`'s `module_names`.
#[derive(Default)]
pub struct Names {
    /// Each top-level name but a type's function.
    pub declarations: FxHashMap<Box<str>, u32>,
    /// Each type's functions, by the type's slot, then their names.
    pub functions: FxHashMap<u32, FxHashMap<Box<str>, u32>>,
}

/// The name of the attribute that makes a function a C function.
pub const EXTERN_ATTRIBUTE: &str = "extern";

/// The name of the attribute on a function the compiler answers itself:
/// it has no body, and a call of it is a constant the checker works out
/// from the type it is given.
pub const BUILTIN_ATTRIBUTE: &str = "builtin";

impl Declarations {
    /// `entries`, a module's in source order, from its file `file`: each in
    /// the slot its key had in `previous`, the module's declarations in the
    /// load before with that load's file, or else in a new slot. Without
    /// `previous`, slots follow the source.
    pub fn new(
        entries: Vec<Entry>,
        file: &SourceFile,
        previous: Option<(&Declarations, &SourceFile)>,
    ) -> Declarations {
        let Some((previous, previous_file)) = previous else {
            let count = u32::try_from(entries.len()).expect("fewer than 2^32 declarations");
            return Declarations {
                entries: entries.into_iter().map(Some).collect(),
                order: (0..count).collect(),
                removed: FxHashMap::default(),
            };
        };
        let kept = keyed(previous.in_order().map(|(_, entry)| entry), previous_file);
        let mut slot_of = previous.removed.clone();
        slot_of.extend(kept.into_iter().zip(previous.order.iter().copied()));
        let mut by_slot: Vec<Option<Entry>> = previous.entries.iter().map(|_| None).collect();
        let mut order = Vec::with_capacity(entries.len());
        for (key, entry) in keyed(entries.iter(), file).into_iter().zip(entries) {
            let slot = slot_of.remove(&key).unwrap_or_else(|| {
                by_slot.push(None);
                u32::try_from(by_slot.len() - 1).expect("fewer than 2^32 declarations")
            });
            by_slot[slot as usize] = Some(entry);
            order.push(slot);
        }
        Declarations {
            entries: by_slot,
            order,
            removed: slot_of, // the keys no declaration took
        }
    }

    /// The declaration in `slot`, which a declaration of this load holds.
    pub fn entry(&self, slot: u32) -> &Entry {
        self.get(slot)
            .expect("a declaration of this load is in its slot")
    }

    /// The declaration in `slot`, if this load holds one there: a slot an
    /// earlier load kept may be empty now.
    pub fn get(&self, slot: u32) -> Option<&Entry> {
        self.entries.get(slot as usize)?.as_ref()
    }

    /// Each declaration with its slot, in source order.
    pub fn in_order(&self) -> impl Iterator<Item = (u32, &Entry)> {
        self.order.iter().map(|&slot| (slot, self.entry(slot)))
    }

    /// How many slots there are, so a list by slot has one for each.
    pub fn slots(&self) -> usize {
        self.entries.len()
    }
}

/// The key of each of `entries`, in order, in `file`: its declared path, and
/// how many before it have that path.
fn keyed<'e>(entries: impl Iterator<Item = &'e Entry>, file: &SourceFile) -> Vec<(String, u32)> {
    let mut before: FxHashMap<String, u32> = FxHashMap::default();
    let keys = entries.map(|entry| {
        let path = entry.declared_path(file);
        let count = before.entry(path.clone()).or_default();
        let nth = *count;
        *count += 1;
        (path, nth)
    });
    keys.collect()
}

impl Entry {
    /// The name a program calls it by, in `file`: its own, or `Owner::name`
    /// for a function of the type `Owner`.
    pub fn declared_path(&self, file: &SourceFile) -> String {
        let name = self.name.text(file);
        match &self.kind {
            EntryKind::Function(FunctionEntry {
                owner: Some(owner), ..
            }) => format!("{}::{name}", owner.text(file)),
            _ => name.to_string(),
        }
    }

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

    /// An enum's cases' names, in order; `None` for any other declaration.
    pub fn cases(&self) -> Option<&[Ident]> {
        match &self.kind {
            EntryKind::Enum { cases } => Some(cases),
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
            EntryKind::Struct { .. } | EntryKind::Interface { .. } | EntryKind::Enum { .. }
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
                marked_unsafe,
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
                marked_unsafe.hash(hasher);
            }
            EntryKind::Struct { fields } => text(fields, hasher),
            EntryKind::Interface { methods } => text(methods, hasher),
            EntryKind::Enum { cases } => text(cases, hasher),
            EntryKind::Alias | EntryKind::Constant => {}
        }
    }
}
