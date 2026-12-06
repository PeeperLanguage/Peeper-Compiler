//! The ids every phase shares: a module, a declaration, and a copy of a
//! declaration made for what its `const` parameters are given.

/// A module of the program, by its place in the program's order. Tables of
/// per-module results are vectors indexed by it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ModuleId(u32);

impl ModuleId {
    /// The module's place in the program's order.
    pub fn index(self) -> usize {
        self.0 as usize
    }

    /// The module at place `index` in the program's order.
    pub fn from_index(index: usize) -> ModuleId {
        ModuleId(u32::try_from(index).expect("a program has fewer than 2^32 modules"))
    }
}

/// A declaration the whole program can name: its module and its place among
/// that module's top-level declarations (`Tree::declaration`). Tables of
/// per-declaration results are vectors indexed by it. A body edit leaves it
/// as it was. A name declared inside a body is not one: it is a `Local`, an
/// `Id` into that body's own arena.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DefId {
    pub module: ModuleId,
    pub index: u32,
}

/// What a function's `const` parameters are given, in order, by their place
/// in `Types`'s list of them (`Types::const_arguments`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ConstArguments(u32);

impl ConstArguments {
    /// None: the arguments of a function without `const` parameters.
    pub const NONE: ConstArguments = ConstArguments(0);

    /// The list's place in `Types`'s list of them.
    pub fn index(self) -> usize {
        self.0 as usize
    }

    /// The list at place `index` in `Types`'s list of them.
    pub fn from_index(index: usize) -> ConstArguments {
        ConstArguments(u32::try_from(index).expect("fewer than 2^32 lists"))
    }
}

/// A declaration as it is named: a function at a call, or a type, with
/// what its type and `const` parameters are given, which makes this copy
/// of it (`ConstArguments::NONE` for one without them).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DeclarationCopy {
    pub definition: DefId,
    pub arguments: ConstArguments,
}
