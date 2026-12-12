//! Interned types: equal types have equal ids, so comparing types is comparing
//! two numbers.

use std::fmt;
use std::fmt::Display;
use std::fmt::Write as _;
use std::hash::Hash;
use std::mem;
use std::ops::Index;

use rustc_hash::FxHashMap;

use crate::layout;
use ids::ConstArguments;
use ids::DeclarationCopy;
use ids::DefId;
use machine::Machine;
use mir::constant;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TypeId(u32);

impl TypeId {
    /// Whether no value has this type: `void`, what a function without a
    /// result gives, or `never`, what a `return` gives.
    pub fn gives_no_value(self) -> bool {
        matches!(self, TypeId::VOID | TypeId::NEVER)
    }
}

/// What one `const` parameter is given: a type for `const T: type`, else a
/// value known when compiling, or in a generic declaration's own check one
/// each copy gives.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ConstArgument {
    Type(TypeId),
    Value(CheckedConstant),
}

/// A type's functions that are an interface's methods, by its place in
/// `Types`'s list of them: the table of an interface reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImplementationId(u32);

/// An integer type: `i5` is signed with 5 bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Integer {
    pub signed: bool,
    pub bits: u32,
}

/// A float type: IEEE 754 single or double precision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Float {
    F32,
    F64,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Type {
    /// The type of something whose error was already reported; uses of it
    /// report nothing more.
    Invalid,
    /// The `place`-th parameter a copy of the declaration `definition` is
    /// made for that stands for a type, `<T>` or `const T: type`
    /// (`entries::Entry::copy_parameters`), in the declaration's own
    /// check, where no copy has given it one. A type that holds it is open
    /// (`Types::is_open`).
    Parameter {
        definition: DefId,
        place: u32,
    },
    /// The type of a result that depends on a type parameter in a way the
    /// declaration's own check cannot tell, as `t[0]` of a `t: T`: each
    /// copy decides it. Open, and, unlike `Invalid`, no error was reported.
    Undecided,
    /// What a function without a result gives.
    Void,
    /// What `return`, `break`, `continue` and `panic` give, and a block
    /// every way through which leaves: no value ever arrives, so it
    /// converts to any type (`Conversion::FromNever`). No program writes it.
    Never,
    Bool,
    Integer(Integer),
    Float(Float),
    /// `&cstr`, a reference to C text: the address of bytes that end in a
    /// zero byte, as C functions take it. C text alone has no fixed size, so
    /// no value of it exists and this type stands for the reference.
    CString,
    /// `&str`, a reference to text held elsewhere (a literal's in the
    /// program's data): its bytes' address and count, laid out as a `&[]u8`
    /// slice. Text alone has no fixed size, so no value of it exists and
    /// this type stands for the reference.
    Str,
    /// `origins`: the positions of the parameters a returned reference may
    /// point into, in order; empty when the result holds no reference.
    /// `variadic`: the last parameter, a slice, takes all the arguments past
    /// the others.
    Function {
        parameters: Box<[TypeId]>,
        result: TypeId,
        origins: Box<[u32]>,
        variadic: bool,
    },
    /// A type alias: the declaration that names it, and the type it names,
    /// never another alias (an alias of an alias names that alias's type).
    /// Indexing `Types` looks through it to the type itself (`Types::real`);
    /// only a message names the alias.
    Alias {
        definition: DefId,
        real: TypeId,
    },
    /// The name of a type declaration, such as a struct, before what it
    /// declares is checked: naming a type checks nothing. No value has it: a
    /// value's type is the declaration's own (`Type::Struct`), which takes
    /// over this id (`define_struct`); only a raw pointer's target can stay
    /// this, when its declaration has an error. `arguments`: the types a
    /// generic struct is given, `Box<i32>`, which make its own copy;
    /// `ConstArguments::NONE` for any other.
    Named {
        definition: DefId,
        arguments: ConstArguments,
    },
    /// The type a struct declaration makes, or a copy of a generic one for
    /// its `arguments` (`Type::Named`). Its fields' types, in order, are its
    /// record's (`Types::members`). The declaration and the arguments are its
    /// identity, so two structs with the same fields differ; the field names
    /// stay in the declaration. A field held by value has its own struct's
    /// type, so the type is complete. A raw pointer in a field can reach the
    /// struct again, so a walk over types stops at pointers or remembers the
    /// structs it met.
    Struct {
        definition: DefId,
        arguments: ConstArguments,
    },
    /// The type an enum declaration makes, or a copy of a generic one for
    /// its `arguments` (`Type::Named`): a value is one of its cases, with
    /// that case's payload, if it has one. The payloads' types are its
    /// representation's (`Types::payloads`); the case names stay in the
    /// declaration. Its identity is a struct's.
    Enum {
        definition: DefId,
        arguments: ConstArguments,
    },
    /// `?value`: `none`, or a `value`. Laid out as an enum of two cases,
    /// `none` without a payload and then one whose payload is the `value`
    /// (`Types::payloads`), so it is tested, read and moved as one.
    Optional {
        value: TypeId,
    },
    /// `[length]element`: `length` values of the `element` type, one after
    /// another.
    Array {
        element: TypeId,
        /// A `usize` constant.
        length: CheckedConstant,
    },
    /// `(A, B, ...)` or `(A,)`: one or more values of the `parts` types, in
    /// order, laid out as a struct's fields are. Its parts are its identity.
    Tuple {
        parts: Box<[TypeId]>,
    },
    /// `range[element]`: the integers from a start toward an end, a step
    /// apart, up or down; its fields are `Types::range_fields`, its step's
    /// type `Types::range_step`.
    Range {
        element: TypeId,
    },
    /// `&T`, or `&mut T` when `mutable`: a view of a `target` value held
    /// elsewhere, never itself a reference.
    Reference {
        mutable: bool,
        target: TypeId,
    },
    /// `&[]T`, or `&mut []T` when `mutable`: a view of some `element`
    /// values held elsewhere, one after another, with how many there are
    /// known only when the program runs. The loan rules hold for it as for
    /// a reference (`Type::borrows`).
    Slice {
        mutable: bool,
        element: TypeId,
    },
    /// The type an interface declaration makes: the function type of each of
    /// its methods, in declaration order, whose first parameter is `self` as
    /// an `InterfaceReference` to this type, or this type for a `self` taken
    /// whole. The declaration is its identity; the method names stay in it.
    /// A value of it, an owned interface, is laid out as an
    /// `InterfaceReference`: the address of the value it took and that
    /// value's table. The value is moved into a hidden variable of the
    /// block, which the interface holds a `&mut` loan on, so it lives as long
    /// as that value.
    Interface {
        definition: DefId,
        methods: Box<[TypeId]>,
    },
    /// `&Shape`, or `&mut Shape` when `mutable`: a view of a value of any
    /// type with the methods of the `interface`: its address and the
    /// table of those methods, in the interface's order. The loan rules hold
    /// for it as for a reference (`Type::borrows`).
    InterfaceReference {
        mutable: bool,
        interface: TypeId,
    },
    /// `*T`, or `rawptr` without a `target`: an address that nothing
    /// checks, `none` when null; what it points to can always be written.
    RawPointer {
        target: Option<TypeId>,
    },
}

impl Type {
    /// The type a `.*` of this type reads: a reference's target, an
    /// interface reference's interface, or a typed raw pointer's target.
    pub fn pointee(&self) -> Option<TypeId> {
        match *self {
            Type::Reference { target, .. }
            | Type::InterfaceReference {
                interface: target, ..
            } => Some(target),
            Type::RawPointer { target } => target,
            _ => None,
        }
    }

    /// Whether a value of this type is laid out as a slice, an address then
    /// a length: a slice, or a `&str`, which views bytes.
    pub fn is_slice_shaped(&self) -> bool {
        matches!(self, Type::Slice { .. } | Type::Str)
    }

    /// Whether each copy decides what this type is: a type parameter in its
    /// own check, or a type that depends on one. An open type that only
    /// holds one, such as `[2]T` or `Box<T>`, is still an array or a struct.
    pub fn is_decided_per_copy(&self) -> bool {
        matches!(self, Type::Parameter { .. } | Type::Undecided)
    }

    /// `Some(mutable)` for a type whose values borrow what they view, a
    /// reference, a slice or an interface reference: the loan rules hold for
    /// each.
    #[deny(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants
    )]
    pub fn borrows(&self) -> Option<bool> {
        // shortcut: `&str` and `&cstr` hold no loan, as each is a literal's
        // (which borrows nothing) or C's (which Peeper cannot see); make them
        // loan holders when one can view memory that ends, with a way for a
        // literal's to be returned with no parameter, which a loan holder's
        // cannot be today.
        match *self {
            Type::Reference { mutable, .. }
            | Type::Slice { mutable, .. }
            | Type::InterfaceReference { mutable, .. } => Some(mutable),
            // A struct, an array, a tuple or an owned interface may hold loans without
            // being one (`Types::holds_loans`). An open type's copies decide.
            Type::Invalid
            | Type::Parameter { .. }
            | Type::Undecided
            | Type::Void
            | Type::Never
            | Type::Bool
            | Type::Integer(_)
            | Type::Float(_)
            | Type::CString
            | Type::Str
            | Type::Function { .. }
            | Type::Alias { .. }
            | Type::Named { .. }
            | Type::Struct { .. }
            | Type::Enum { .. }
            | Type::Optional { .. }
            | Type::Array { .. }
            | Type::Tuple { .. }
            | Type::Range { .. }
            | Type::Interface { .. }
            | Type::RawPointer { .. } => None,
        }
    }

    /// The element type of an array or a slice, with its length when known
    /// now: a slice's is known only when the program runs, and an array's
    /// may be each copy's.
    pub fn elements(&self) -> Option<(TypeId, Option<u64>)> {
        match self {
            Type::Array {
                element, length, ..
            } => Some((*element, length.known_length())),
            Type::Slice { element, .. } => Some((*element, None)),
            _ => None,
        }
    }

    /// Whether the type is a number: an integer or a float.
    pub fn is_number(&self) -> bool {
        matches!(self, Type::Integer(_) | Type::Float(_))
    }

    /// Whether `==` compares a value of the type as it is held: a number,
    /// a `bool`, or a raw pointer, by its address. Any other type `==`
    /// takes is compared by what it holds or points to.
    pub fn compares_held(&self) -> bool {
        self.is_number() || matches!(self, Type::Bool | Type::RawPointer { .. })
    }

    /// The declaration that names the type, for a type with one: a struct,
    /// an enum, an interface, or a declared name not checked yet.
    pub fn definition(&self) -> Option<DefId> {
        match *self {
            Type::Named { definition, .. }
            | Type::Struct { definition, .. }
            | Type::Enum { definition, .. }
            | Type::Interface { definition, .. } => Some(definition),
            _ => None,
        }
    }

    /// What a copy of a declared type is given, `i32` in `Box<i32>`, which
    /// its functions' copies are given for its parameters (`fn Box<T>::name`);
    /// `ConstArguments::NONE` for any other type.
    pub fn arguments(&self) -> ConstArguments {
        match *self {
            Type::Named { arguments, .. }
            | Type::Struct { arguments, .. }
            | Type::Enum { arguments, .. } => arguments,
            _ => ConstArguments::NONE,
        }
    }
}

/// A type's fields (`Type::members`): the declaration that names them, and
/// each field's type and offset from the value's start, in field order.
#[derive(Clone, Copy, Debug)]
pub struct Members<'t> {
    pub definition: DefId,
    pub fields: &'t [TypeId],
    pub offsets: &'t [u64],
}

/// How a value of one type becomes a value of another (`Types::conversion`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conversion {
    /// Nothing to do: one type, perhaps under an alias, or a `*T` used
    /// as a `rawptr`, the same address.
    Same,
    /// Every value of the one type is a value of the other, so it converts
    /// without `as`, by the cast: to a wider integer of the same signedness,
    /// from unsigned to a wider signed integer, and from `f32` to `f64`.
    Implicit(mir::Cast),
    /// A `&mut T` used as a `&T`, a reference to an array used as a slice
    /// of it, a `&mut []T` used as a `&[]T`, or a `&mut Shape` used as a
    /// `&Shape`: lent again, so the reference or slice itself is not moved.
    Reborrow,
    /// A `&T` or `&mut T` of a struct `T` used as an interface reference,
    /// `&Shape` (`&mut Shape` from a `&mut T` only): its address with the
    /// table of `T`'s methods, when `T` has every method of the interface,
    /// which the checker finds; or a struct moved into an owned interface,
    /// `Shape`, which views it the same way.
    ToInterface,
    /// Converts only when written with `as`, by the cast: between integers
    /// that lose values, between floats and integers, from `f64` to `f32`,
    /// from `bool` to an integer, and between raw pointers of other types
    /// (the same address).
    NeedsCast(mir::Cast),
    /// A value used as a `?T` of its type, or of a type it converts to
    /// without `as`: converted so, then held.
    ToOptional,
    /// One type is open (`Types::is_open`): whether and how it converts,
    /// each copy decides.
    Undecided,
    /// From `never` (`Type::Never`): no value arrives, so it fits any type.
    FromNever,
    /// No conversion.
    Refused,
}

/// What `Types::text` asks its `name_of` for: the name of a declaration,
/// or of the `place`-th type parameter of one (`Type::Parameter`).
#[derive(Clone, Copy, Debug)]
pub enum Naming {
    Declaration(DefId),
    Parameter { definition: DefId, place: u32 },
}

/// A type in the `Types` table, with whether it is open: it holds a
/// `Type::Parameter` or `Type::Undecided`, so what depends on that, as its
/// size or whether an operator applies to it, each copy decides; and how a
/// value of it is laid out (`layout::represent`). Both are found from its
/// parts when it is added, or when a declared type is defined.
#[derive(Clone)]
struct Entry {
    ty: Type,
    open: bool,
    representation: Option<layout::Representation>,
}

/// The types of a compile, for its target: one table, which a compile of
/// the same target keeps while it reuses results made with it.
#[derive(Clone)]
pub struct Types {
    pub target: &'static Machine,
    pub usize: TypeId, // as wide as a pointer of the target
    types: Vec<Entry>,
    ids: FxHashMap<Type, TypeId>,
    /// Each implementation's functions, in its interface's order, by
    /// `ImplementationId`; the checker adds one at the first conversion of
    /// a reference to its struct to a reference to its interface.
    implementations: Vec<Box<[DeclarationCopy]>>,
    implementation_ids: FxHashMap<Box<[DeclarationCopy]>, ImplementationId>,
    /// Each list of `const` arguments, by `ConstArguments`, the empty one
    /// first.
    argument_lists: Vec<Box<[ConstArgument]>>,
    argument_ids: FxHashMap<Box<[ConstArgument]>, ConstArguments>,
}

impl Types {
    /// The fixed types alone, each at its `TypeId` constant, and `usize`,
    /// for `target`.
    pub fn new(target: &'static Machine) -> Types {
        let mut types = Types {
            target,
            usize: TypeId::INVALID,
            types: Vec::new(),
            ids: FxHashMap::default(),
            implementations: Vec::new(),
            implementation_ids: FxHashMap::default(),
            argument_lists: Vec::new(),
            argument_ids: FxHashMap::default(),
        };
        types.const_arguments(&[]);
        for ty in builtin::FIXED {
            types.intern(ty.clone());
        }
        types.usize = types.intern(Type::Integer(Integer {
            signed: false,
            bits: target.pointer_bits,
        }));
        types
    }

    /// The id of the list of `const` arguments `list`, made the first time
    /// it is seen.
    pub fn const_arguments(&mut self, list: &[ConstArgument]) -> ConstArguments {
        if let Some(&id) = self.argument_ids.get(list) {
            return id;
        }
        let id = ConstArguments::from_index(self.argument_lists.len());
        self.argument_lists.push(list.into());
        self.argument_ids.insert(list.into(), id);
        id
    }

    /// What the list `arguments` holds.
    pub fn arguments(&self, arguments: ConstArguments) -> &[ConstArgument] {
        &self.argument_lists[arguments.index()]
    }

    /// `name<T, 3>`: the function `name` of the copy made for `arguments`,
    /// each type as `name_of` names its declaration or type parameter
    /// (`Naming`), each value as Peeper
    /// text; `name` alone without `const` arguments.
    pub fn copy_text<N: fmt::Display>(
        &self,
        name: String,
        arguments: ConstArguments,
        name_of: impl Fn(Naming) -> N + Copy,
    ) -> String {
        let given = self.arguments(arguments);
        if given.is_empty() {
            return name;
        }
        let texts: Vec<String> = (given.iter())
            .map(|argument| self.argument_text(argument, name_of))
            .collect();
        format!("{name}<{}>", texts.join(", "))
    }

    /// `argument` as `copy_text` writes it: a type as `name_of` names its
    /// declaration, a value as Peeper text.
    pub fn argument_text<N: fmt::Display>(
        &self,
        argument: &ConstArgument,
        name_of: impl Fn(Naming) -> N + Copy,
    ) -> String {
        match argument {
            ConstArgument::Type(ty) => self.text(*ty, name_of),
            ConstArgument::Value(value) => self.value_text(value).to_string(),
        }
    }

    /// `value` as Peeper text: `_` when each copy gives it, as `[_]` is
    /// written.
    fn value_text<'v>(&'v self, value: &'v CheckedConstant) -> impl Display + 'v {
        fmt::from_fn(move |out| match value {
            CheckedConstant::Known(Constant { ty, value }) => {
                write!(out, "{}", value_text(value, &self[*ty]))
            }
            CheckedConstant::PerCopy(_) => out.write_str("_"),
        })
    }

    /// The parameters a reference returned by a function of type `signature`
    /// may point into.
    pub fn origins(&self, signature: TypeId) -> &[u32] {
        match &self[signature] {
            Type::Function { origins, .. } => origins,
            // No origins would let a returned reference dangle unseen.
            _ => unreachable!("a call to a function with a signature error is not lowered"),
        }
    }

    /// The id of `ty`, made the first time `ty` is seen. An alias of an alias
    /// is kept as an alias of that alias's type, so `real` takes one step.
    pub fn intern(&mut self, mut ty: Type) -> TypeId {
        if let Type::Alias { real, .. } = &mut ty {
            *real = self.real(*real);
        }
        if let Some(&id) = self.ids.get(&ty) {
            return id;
        }
        let id = TypeId(u32::try_from(self.types.len()).expect("fewer than 2^32 types"));
        // A type parameter or undecided, or a part or value of it is open.
        let open = matches!(ty, Type::Parameter { .. } | Type::Undecided)
            || self.parts(&ty).any(|part| self.is_open(part))
            || self.values(&ty).any(|value| self.value_open(value));
        let representation = layout::represent(self, &ty);
        self.types.push(Entry {
            ty: ty.clone(),
            open,
            representation,
        });
        self.ids.insert(ty, id);
        id
    }

    /// Makes the declared struct, enum or interface `named`, defined by an
    /// earlier compile whose table this one keeps, a declared name again, so
    /// its check defines it afresh (`define_struct`, `define_enum` and
    /// `define_interface` take a declared name), and one that fails leaves
    /// nothing of before.
    pub fn undefine(&mut self, named: TypeId) {
        let entry = &mut self.types[named.0 as usize];
        entry.representation = None;
        let slot = &mut entry.ty;
        match *slot {
            Type::Struct {
                definition,
                arguments,
            }
            | Type::Enum {
                definition,
                arguments,
            } => {
                *slot = Type::Named {
                    definition,
                    arguments,
                }
            }
            Type::Interface { definition, .. } => {
                *slot = Type::Named {
                    definition,
                    arguments: ConstArguments::NONE,
                }
            }
            _ => {}
        }
    }

    /// The types a value of `id` holds or names, one level down: its parts,
    /// an alias's type among them, a struct's fields and an enum's payloads.
    /// A walk over them that remembers what it met meets each type it can
    /// reach once.
    pub fn reached(&self, id: TypeId) -> impl Iterator<Item = TypeId> + '_ {
        let fields = self.members(id).map_or(&[][..], |members| members.fields);
        let payloads = self.payloads(id).unwrap_or_default();
        (self.parts(self.written(id)))
            .chain(fields.iter().copied())
            .chain(payloads.iter().flatten().copied())
    }

    /// How a value of the type `id` is laid out (`layout::represent`),
    /// aliases looked through.
    pub fn representation(&self, id: TypeId) -> Option<&layout::Representation> {
        self.types[self.real(id).0 as usize].representation.as_ref()
    }

    /// Whether `a` and `b` are one type, aliases looked through.
    pub fn same(&self, a: TypeId, b: TypeId) -> bool {
        self.real(a) == self.real(b)
    }

    /// `Some(whether one is mutable)` for a type whose values hold loans: a
    /// reference, a slice, an owned interface (on the value it took), or a
    /// struct, array or enum with one in a field, element or payload,
    /// however deep.
    pub fn holds_loans(&self, id: TypeId) -> Option<bool> {
        match self.representation(id) {
            Some(&layout::Representation::Record {
                holders,
                mutable_holder,
                ..
            }) => (holders > 0).then_some(mutable_holder),
            Some(&layout::Representation::Repeat { base, .. }) => self.holds_loans(base),
            Some(layout::Representation::Variants { payloads, .. }) => (payloads.iter())
                .flatten()
                .filter_map(|&payload| self.holds_loans(payload))
                .reduce(|a, b| a || b),
            Some(
                layout::Representation::Register(_)
                | layout::Representation::TwoWords { .. }
                | layout::Representation::Nothing,
            )
            | None => self.own_loan(id),
        }
    }

    /// How many references, slices, interface references and owned
    /// interfaces a value of the type `id` is: one for each, its fields' for
    /// a struct, its elements' for an array, each case's payload's for an
    /// enum, as no other type holds one. Not past `usize`.
    pub fn holders_in(&self, id: TypeId) -> usize {
        match self.representation(id) {
            Some(&layout::Representation::Record { holders, .. }) => holders,
            Some(&layout::Representation::Repeat { base, count }) => {
                let count = count.expect("only a type whose lengths are all known is laid out");
                usize::try_from(count)
                    .unwrap_or(usize::MAX)
                    .saturating_mul(self.holders_in(base))
            }
            Some(layout::Representation::Variants { payloads, .. }) => (payloads.iter())
                .flatten()
                .map(|&payload| self.holders_in(payload))
                .fold(0, usize::saturating_add),
            Some(
                layout::Representation::Register(_)
                | layout::Representation::TwoWords { .. }
                | layout::Representation::Nothing,
            )
            | None => usize::from(self.own_loan(id).is_some()),
        }
    }

    /// The loan a value of the type `id` holds itself, not in a field or an
    /// element, and whether it is mutable: a reference's, a slice's or an
    /// interface reference's (`Type::borrows`), or an owned interface's, a
    /// `&mut` on the value it took.
    fn own_loan(&self, id: TypeId) -> Option<bool> {
        match &self[id] {
            Type::Interface { .. } => Some(true),
            other => other.borrows(),
        }
    }

    /// Whether borrowing a place of type `place` as `borrow` lends again the
    /// elements of the slice there: a slice borrowed as a slice, not as
    /// `&[]T`, which lends the slice itself.
    pub fn lends_slice_elements(&self, place: TypeId, borrow: TypeId) -> bool {
        matches!(
            (&self[place], &self[borrow]),
            (Type::Slice { .. }, Type::Slice { .. })
        )
    }

    /// The cases of the built-in type `id`, in case order, as a pattern
    /// writes each; `None` for a type without cases of its own (a declared
    /// type's cases are named in its declaration).
    pub fn builtin_cases(&self, id: TypeId) -> Option<&'static [&'static str]> {
        match self[id] {
            // At `layout::OPTIONAL_NONE`, then `layout::OPTIONAL_HOLDS`.
            Type::Optional { .. } => Some(&["none", "?_"]),
            _ => None,
        }
    }

    /// How many values a value of the type `id` can be, when they can be
    /// listed one by one: `bool`'s two, an integer's every bit pattern.
    /// `None` for any other type, whose values only `_` or a name covers.
    pub fn value_count(&self, id: TypeId) -> Option<u128> {
        match self[id] {
            Type::Bool => Some(2),
            Type::Integer(integer) if integer.bits < 128 => Some(1 << integer.bits),
            _ => None,
        }
    }

    /// Whether a value of the type `id` copies when used by value: numbers,
    /// `bool`, `&cstr`, shared references and slices, raw pointers, ranges, and arrays and tuples
    /// of values that copy. Any other value moves, and the variable it moved from is
    /// unusable until set again.
    #[deny(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants
    )]
    pub fn is_copy(&self, id: TypeId) -> bool {
        match self[id] {
            Type::Bool
            | Type::Integer(_)
            | Type::Float(_)
            | Type::CString
            | Type::Str
            | Type::RawPointer { .. }
            | Type::Range { .. } => true,
            Type::Reference { mutable, .. }
            | Type::Slice { mutable, .. }
            | Type::InterfaceReference { mutable, .. } => !mutable,
            Type::Array { .. } => {
                let Some(&layout::Representation::Repeat { base, .. }) = self.representation(id)
                else {
                    unreachable!("an array is a repeat")
                };
                self.is_copy(base)
            }
            Type::Optional { value } => self.is_copy(value),
            Type::Tuple { .. } => self.parts(&self[id]).all(|part| self.is_copy(part)),
            Type::Struct { .. } | Type::Enum { .. } | Type::Interface { .. } => false,
            // No value of these is moved: an error, nothing, not yet a value,
            // or one each copy decides for.
            Type::Invalid
            | Type::Parameter { .. }
            | Type::Undecided
            | Type::Void
            | Type::Never
            | Type::Function { .. } => true,
            Type::Alias { .. } | Type::Named { .. } => {
                unreachable!("indexing `Types` looks through aliases; no value is named")
            }
        }
    }

    /// Whether the type `id` is open (`Entry`): what depends on its type
    /// parameters, each copy decides.
    pub fn is_open(&self, id: TypeId) -> bool {
        self.types[id.0 as usize].open
    }

    /// Whether one of `arguments` is an open type (`is_open`).
    pub fn arguments_open(&self, arguments: ConstArguments) -> bool {
        (self.arguments(arguments).iter()).any(|argument| match argument {
            ConstArgument::Type(part) => self.is_open(*part),
            ConstArgument::Value(value) => self.value_open(value),
        })
    }

    /// Whether `value` is open: each copy gives it, as no copy holds a
    /// value it does not know, or its type is open.
    fn value_open(&self, value: &CheckedConstant) -> bool {
        match value {
            CheckedConstant::Known(constant) => self.is_open(constant.ty),
            CheckedConstant::PerCopy(_) => true,
        }
    }

    /// `ty` with each type parameter of `definition` (`Type::Parameter`)
    /// replaced by the type `arguments` give in its place: the type of the
    /// declaration's copy for open `arguments`, which no copy is made for.
    /// A part the copy would reject, as a range of `bool`, is undecided:
    /// the copy, once one is made, reports it.
    #[deny(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants
    )]
    pub fn substitute(
        &mut self,
        ty: TypeId,
        definition: DefId,
        arguments: ConstArguments,
    ) -> TypeId {
        if !self.is_open(ty) {
            return ty;
        }
        let shape = self[ty].clone();
        let mut parts: Vec<TypeId> = self.parts(&shape).collect();
        for part in &mut parts {
            *part = self.substitute(*part, definition, arguments);
        }
        let mut parts = parts.into_iter();
        let mut next = || {
            parts
                .next()
                .expect("a part for each of the shape's (`parts`)")
        };
        match shape {
            Type::Parameter {
                definition: of,
                place,
            } if of == definition => match self.arguments(arguments)[place as usize] {
                ConstArgument::Type(given) => given,
                ConstArgument::Value(_) => unreachable!("a type parameter is given a type"),
            },
            Type::Parameter { .. } | Type::Undecided => ty,
            Type::Function {
                parameters,
                origins,
                variadic,
                ..
            } => {
                let result = next();
                let parameters = parameters.iter().map(|_| next()).collect();
                self.intern(Type::Function {
                    parameters,
                    result,
                    origins,
                    variadic,
                })
            }
            Type::Named {
                definition: named,
                arguments: given,
            } => {
                let given: Vec<ConstArgument> = (self.arguments(given).iter())
                    .map(|argument| match argument {
                        ConstArgument::Type(_) => ConstArgument::Type(next()),
                        value @ ConstArgument::Value(_) => value.clone(),
                    })
                    .collect();
                let arguments = self.const_arguments(&given);
                self.intern(Type::Named {
                    definition: named,
                    arguments,
                })
            }
            Type::Array { length, .. } => {
                let element = next();
                self.intern(Type::Array { element, length })
            }
            Type::Range { .. } => {
                let element = next();
                self.range(element).unwrap_or(TypeId::UNDECIDED)
            }
            Type::Reference { mutable, .. } => {
                let target = next();
                self.intern(Type::Reference { mutable, target })
            }
            Type::Slice { mutable, .. } => {
                let element = next();
                self.intern(Type::Slice { mutable, element })
            }
            Type::RawPointer { target: Some(_) } => {
                let target = Some(next());
                self.intern(Type::RawPointer { target })
            }
            Type::Optional { .. } => {
                let value = next();
                self.intern(Type::Optional { value })
            }
            Type::Tuple { parts } => {
                let parts = parts.iter().map(|_| next()).collect();
                self.intern(Type::Tuple { parts })
            }
            Type::Invalid
            | Type::Void
            | Type::Never
            | Type::Bool
            | Type::Integer(_)
            | Type::Float(_)
            | Type::CString
            | Type::Str
            | Type::Alias { .. }
            | Type::Struct { .. }
            | Type::Enum { .. }
            | Type::Interface { .. }
            | Type::InterfaceReference { .. }
            | Type::RawPointer { target: None } => {
                unreachable!("an open type holds a type parameter: these do not, or are copies")
            }
        }
    }

    /// Puts in `found`, at each place, the type `actual` gives for the type
    /// parameter of `definition` there (`Type::Parameter`) where `pattern`,
    /// the type of a parameter of `definition`'s own check, names it: the
    /// part of `actual` in its place. A place already found keeps its type;
    /// a part of another kind finds nothing, and the call reports the
    /// mismatch; one only of another mutability or length still finds it,
    /// so the call reports what is wrong with the type it found. A
    /// reference to an array, `&[3]i32`, given for a slice, `&[]T`, gives
    /// its element. An undecided part (`Type::Undecided`), as `t[0]` of a
    /// `t: T` in a generic body, leaves each parameter its pattern names
    /// undecided: each copy finds it.
    pub fn find_parameters(
        &self,
        pattern: TypeId,
        actual: TypeId,
        definition: DefId,
        found: &mut [Option<TypeId>],
    ) {
        if !self.is_open(pattern) {
            return;
        }
        let actual = self.real(actual);
        let mut part = |pattern: TypeId, actual: TypeId| {
            source::grow_stack(|| self.find_parameters(pattern, actual, definition, found));
        };
        match (&self[pattern], &self[actual]) {
            (
                &Type::Parameter {
                    definition: of,
                    place,
                },
                _,
            ) => {
                if of == definition
                    && let Some(slot) = found.get_mut(place as usize)
                {
                    slot.get_or_insert(actual);
                }
            }
            (Type::Undecided, _) => {}
            (_, Type::Undecided) => {
                let named = self.parameters_named(pattern, definition, found.len());
                for (slot, named) in found.iter_mut().zip(named) {
                    if named {
                        slot.get_or_insert(TypeId::UNDECIDED);
                    }
                }
            }
            (&Type::Slice { element, .. }, &Type::Reference { target, .. }) => {
                if let Type::Array { element: given, .. } = self[target] {
                    part(element, given);
                }
            }
            (pattern, actual) if Self::same_kind(pattern, actual) => {
                // A function's result comes first: parameters of another
                // count still pair it with the result.
                for (pattern, actual) in self.parts(pattern).zip(self.parts(actual)) {
                    part(pattern, actual);
                }
            }
            _ => {}
        }
    }

    /// Which of the first `count` type parameters of `definition`, by place,
    /// the type `ty` names: what it finds matched against itself.
    pub fn parameters_named(&self, ty: TypeId, definition: DefId, count: usize) -> Vec<bool> {
        let mut named = vec![None; count];
        self.find_parameters(ty, ty, definition, &mut named);
        named.iter().map(Option::is_some).collect()
    }

    /// Whether some copy could make the types `a` and `b` the same: they
    /// are, or they differ only where one has a type each copy decides
    /// (`is_decided_per_copy`). Each such part is matched alone, so `T`
    /// against `i32` in one place and `bool` in another still could.
    pub fn could_be_same(&self, a: TypeId, b: TypeId) -> bool {
        let (a, b) = (self.real(a), self.real(b));
        if a == b || self[a].is_decided_per_copy() || self[b].is_decided_per_copy() {
            return true;
        }
        if !self.is_open(a) && !self.is_open(b) {
            return false;
        }
        let (a, b) = (&self[a], &self[b]);
        // All but the parts and values, and their count, must be the same; a
        // kind left out here is compared by its parts and values alone, which
        // can only miss an error a copy then reports, never make one up.
        let same_rest = Self::same_kind(a, b)
            && match (a, b) {
                (
                    Type::Function { variadic, .. },
                    Type::Function {
                        variadic: given, ..
                    },
                ) => variadic == given,
                (
                    Type::Reference { mutable, .. }
                    | Type::Slice { mutable, .. }
                    | Type::InterfaceReference { mutable, .. },
                    Type::Reference { mutable: given, .. }
                    | Type::Slice { mutable: given, .. }
                    | Type::InterfaceReference { mutable: given, .. },
                ) => mutable == given,
                _ => true,
            };
        // A value each copy gives is of one type, so some copy gives the other.
        let values_could_be_same = (self.values(a).zip(self.values(b))).all(|pair| match pair {
            (CheckedConstant::PerCopy(_), _) | (_, CheckedConstant::PerCopy(_)) => true,
            (a, b) => a == b,
        });
        same_rest
            && values_could_be_same
            && self.parts(a).count() == self.parts(b).count()
            && (self.parts(a).zip(self.parts(b)))
                .all(|(a, b)| source::grow_stack(|| self.could_be_same(a, b)))
    }

    /// Whether `a` and `b` are of one kind, so their parts (`parts`) pair up
    /// in order: a struct and its name are one kind when of one declaration.
    fn same_kind(a: &Type, b: &Type) -> bool {
        match (a, b) {
            (
                Type::Named { definition, .. }
                | Type::Struct { definition, .. }
                | Type::Enum { definition, .. },
                Type::Named {
                    definition: given, ..
                }
                | Type::Struct {
                    definition: given, ..
                }
                | Type::Enum {
                    definition: given, ..
                },
            ) => definition == given,
            _ => mem::discriminant(a) == mem::discriminant(b),
        }
    }

    /// The types the type `ty` is made of, in order, a function's result
    /// first: where a type parameter in it can stand. A struct's fields are
    /// not among them: its type arguments decide them.
    #[deny(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants
    )]
    fn parts<'a>(&'a self, ty: &'a Type) -> impl Iterator<Item = TypeId> + 'a {
        let (first, rest, arguments): (Option<TypeId>, &[TypeId], &[ConstArgument]) = match ty {
            Type::Invalid
            | Type::Parameter { .. }
            | Type::Undecided
            | Type::Void
            | Type::Never
            | Type::Bool
            | Type::Integer(_)
            | Type::Float(_)
            | Type::CString
            | Type::Str
            | Type::RawPointer { target: None } => (None, &[], &[]),
            Type::Function {
                parameters, result, ..
            } => (Some(*result), parameters, &[]),
            Type::Named { arguments, .. }
            | Type::Struct { arguments, .. }
            | Type::Enum { arguments, .. } => (None, &[], self.arguments(*arguments)),
            Type::Interface { methods, .. } => (None, methods, &[]),
            Type::Tuple { parts } => (None, parts, &[]),
            Type::Alias { real: part, .. }
            | Type::Array { element: part, .. }
            | Type::Range { element: part }
            | Type::Reference { target: part, .. }
            | Type::Slice { element: part, .. }
            | Type::InterfaceReference {
                interface: part, ..
            }
            | Type::RawPointer { target: Some(part) }
            | Type::Optional { value: part } => (Some(*part), &[], &[]),
        };
        let types = arguments.iter().filter_map(|argument| match argument {
            ConstArgument::Type(part) => Some(*part),
            ConstArgument::Value(_) => None,
        });
        first.into_iter().chain(rest.iter().copied()).chain(types)
    }

    /// The values the type `ty` is made of, in order: an array's length, a
    /// struct's `const` arguments. Each is the same kind of hole wherever it
    /// stands (`CheckedConstant::PerCopy`), so what is open and what could
    /// be the same reads them alike for every kind.
    fn values<'a>(&'a self, ty: &'a Type) -> impl Iterator<Item = &'a CheckedConstant> + 'a {
        let (length, arguments): (Option<&CheckedConstant>, &[ConstArgument]) = match ty {
            Type::Array { length, .. } => (Some(length), &[]),
            Type::Named { arguments, .. }
            | Type::Struct { arguments, .. }
            | Type::Enum { arguments, .. } => (None, self.arguments(*arguments)),
            _ => (None, &[]),
        };
        let values = arguments.iter().filter_map(|argument| match argument {
            ConstArgument::Type(_) => None,
            ConstArgument::Value(value) => Some(value),
        });
        length.into_iter().chain(values)
    }

    /// The type `id` as kept: an alias is not looked through, as indexing
    /// looks through it.
    pub fn written(&self, id: TypeId) -> &Type {
        &self.types[id.0 as usize].ty
    }

    /// Whether `id` means the same in every table made for the same target
    /// (`new`): a fixed type, or `usize`.
    pub fn is_fixed(&self, id: TypeId) -> bool {
        (id.0 as usize) < builtin::FIXED.len() || id == self.usize
    }

    /// The type `id` stands for: itself, or the type an alias names.
    pub fn real(&self, id: TypeId) -> TypeId {
        match self.types[id.0 as usize].ty {
            Type::Alias { real, .. } => real,
            _ => id,
        }
    }

    /// The type `id` as a program writes it, a declared type or an alias by its name,
    /// which `name_of` gives for its declaration or type parameter
    /// (`Naming`): an alias is followed by the
    /// type itself (`Meters (aka i64)`).
    pub fn text<N: fmt::Display>(
        &self,
        id: TypeId,
        name_of: impl Fn(Naming) -> N + Copy,
    ) -> String {
        let mut text = String::new();
        if let Type::Alias { definition, real } = self.types[id.0 as usize].ty {
            _ = write!(text, "{} (aka ", name_of(Naming::Declaration(definition)));
            self.write_real_text(&mut text, real, name_of);
            text.push(')');
        } else {
            self.write_real_text(&mut text, id, name_of);
        }
        text
    }

    /// Writes the type `id` itself to `out`, aliases looked through: `u8`,
    /// `fn(i32) -> bool`, a named type by its name. Into one text, so a type
    /// nested as deep as the source does costs its length, not its square.
    #[deny(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants
    )]
    // TODO: simplify later
    fn write_real_text<N: fmt::Display>(
        &self,
        out: &mut String,
        id: TypeId,
        name_of: impl Fn(Naming) -> N + Copy,
    ) {
        let id = self.real(id);
        match &self[id] {
            Type::Invalid => out.push_str("{invalid}"),
            Type::Void => out.push_str("void"),
            Type::Never => out.push_str("never"),
            Type::Bool | Type::Float(_) | Type::CString | Type::Str => {
                let (text, _) = builtin::NAMED
                    .iter()
                    .find(|&&(_, named)| named == id)
                    .expect("in `NAMED`");
                // A text type is the view, written behind `&`.
                if let Type::CString | Type::Str = self[id] {
                    out.push('&');
                }
                out.push_str(text);
            }
            Type::Integer(integer) => _ = write!(out, "{integer}"),
            Type::Function {
                parameters,
                result,
                variadic,
                ..
            } => {
                out.push_str("fn(");
                for (index, &parameter) in parameters.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    let parameter = if *variadic
                        && index + 1 == parameters.len()
                        && let Type::Slice { mutable, element } = self[parameter]
                    {
                        out.push_str(if mutable { "...mut " } else { "..." });
                        element
                    } else {
                        parameter
                    };
                    self.write_real_text(out, parameter, name_of);
                }
                out.push(')');
                if *result != TypeId::VOID {
                    out.push_str(" -> ");
                    self.write_real_text(out, *result, name_of);
                }
            }
            // A generic struct's copy as written: `Box<i32>`.
            Type::Named {
                definition,
                arguments,
            }
            | Type::Struct {
                definition,
                arguments,
            }
            | Type::Enum {
                definition,
                arguments,
            } => {
                let name = name_of(Naming::Declaration(*definition)).to_string();
                out.push_str(&self.copy_text(name, *arguments, name_of));
            }
            Type::Interface { definition, .. } => {
                _ = write!(out, "{}", name_of(Naming::Declaration(*definition)));
            }
            Type::Parameter { definition, place } => {
                let parameter = Naming::Parameter {
                    definition: *definition,
                    place: *place,
                };
                _ = write!(out, "{}", name_of(parameter));
            }
            Type::Undecided => out.push_str("{undecided}"),
            Type::Array { .. } => {
                let mut base = id;
                while let Type::Array { element, length } = &self[base] {
                    _ = write!(out, "[{}]", self.value_text(length));
                    base = *element;
                }
                self.write_real_text(out, base, name_of);
            }
            Type::Tuple { parts } => {
                out.push('(');
                for (index, &part) in parts.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    source::grow_stack(|| self.write_real_text(out, part, name_of));
                }
                // `(A)` would read as `A` grouped.
                if parts.len() == 1 {
                    out.push(',');
                }
                out.push(')');
            }
            Type::Range { element, .. } => {
                _ = write!(out, "{}[", builtin::RANGE);
                self.write_real_text(out, *element, name_of);
                out.push(']');
            }
            // References, slices and pointers nest as deep as the source does.
            Type::Optional { value } => {
                out.push('?');
                self.write_real_text(out, *value, name_of);
            }
            Type::Reference { mutable, target }
            | Type::InterfaceReference {
                mutable,
                interface: target,
            } => {
                out.push_str(if *mutable { "&mut " } else { "&" });
                source::grow_stack(|| self.write_real_text(out, *target, name_of));
            }
            Type::Slice { mutable, element } => {
                out.push_str(if *mutable { "&mut []" } else { "&[]" });
                source::grow_stack(|| self.write_real_text(out, *element, name_of));
            }
            Type::RawPointer { target: None } => out.push_str("rawptr"),
            Type::RawPointer {
                target: Some(target),
            } => {
                out.push('*');
                source::grow_stack(|| self.write_real_text(out, *target, name_of));
            }
            Type::Alias { .. } => unreachable!("`real` looks through aliases"),
        }
    }
}

impl Index<TypeId> for Types {
    type Output = Type;

    /// The type itself, aliases looked through (`Types::real`).
    fn index(&self, id: TypeId) -> &Type {
        &self.types[self.real(id).0 as usize].ty
    }
}

mod arrays;
pub mod builtin;
mod conversions;
mod enums;
mod integers;
mod interfaces;
mod primitive;
pub mod ranges;
mod structs;
#[cfg(test)]
mod tests;

/// A constant's type and value.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Constant {
    pub ty: TypeId,
    pub value: constant::Value,
}

/// A constant as a check knows it: a `const` of a body, a `const`
/// parameter, or the value a `const` argument is given. Two `PerCopy` of
/// one type are equal: no copy is made from one (`Types::arguments_open`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CheckedConstant {
    /// Its type and value.
    Known(Constant),
    /// Only its type, in a generic declaration's own check: each copy gives
    /// the value, as it does a `const N: usize` parameter's, or `N * 2`.
    /// Read, it is `ExprKind::Undecided` of that type.
    PerCopy(TypeId),
}

/// `value`, of the type `ty`, as Peeper text: an integer in decimal, read
/// through its type's sign, when 128 bits hold it, else every limb in hex
/// (`integer_text`); a float as the shortest text that reads back as it, in
/// its own precision when it holds an `f32` exactly (a value that does not
/// shows in full); a `&str` as a `"..."` literal, a `&cstr` as `c"..."`; `none` for the null
/// address.
pub fn value_text<'v>(value: &'v constant::Value, ty: &'v Type) -> impl Display + 'v {
    fmt::from_fn(move |out| match (value, ty) {
        (constant::Value::Bool(value), _) => write!(out, "{value}"),
        (constant::Value::Null, _) => out.write_str("none"),
        (constant::Value::Aggregate(parts), _) => write!(out, "<{} values>", parts.len()),
        (constant::Value::Bytes(bytes), Type::Str) => write!(out, "\"{}\"", bytes.escape_ascii()),
        (constant::Value::Bytes(bytes), _) => write!(out, "c\"{}\"", bytes.escape_ascii()),
        (constant::Value::Float(bits), Type::Float(Float::F32))
            if f64::from(f64::from_bits(*bits) as f32) == f64::from_bits(*bits) =>
        {
            write!(out, "{}", f64::from_bits(*bits) as f32)
        }
        (constant::Value::Float(bits), _) => write!(out, "{}", f64::from_bits(*bits)),
        (constant::Value::Integer(limbs), Type::Integer(integer)) => {
            let value = match integer.bits {
                ..=128 => bigint::extend(integer.bits, integer.signed, limbs, 128),
                _ => limbs.clone(),
            };
            let [low, high, rest @ ..] = value.as_slice() else {
                unreachable!("an integer constant has at least two limbs")
            };
            let low = *low as u128 | (*high as u128) << 64;
            if !rest.iter().all(|&limb| limb == 0) {
                write!(out, "{}", constant::integer_text(&value))
            } else if integer.signed && integer.bits <= 128 {
                write!(out, "{}", low as i128)
            } else {
                write!(out, "{low}")
            }
        }
        (constant::Value::Integer(_), _) => unreachable!("an integer constant has an integer type"),
    })
}
