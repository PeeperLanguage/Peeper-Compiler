//! How values are laid out in memory for the target: the shape each type's
//! values take (`Representation`), kept beside the type in `Types`, and
//! from it each type's size and alignment and where its fields go. The
//! checker rejects a type too big for the target with it; the backend
//! places and copies values with it, and LLVM sees only the bytes.

use crate::semantic_types::Type;
use crate::semantic_types::TypeId;
use crate::semantic_types::Types;
use mir::Class;

/// How a value of a type is laid out: the few shapes every kind of value
/// takes, worked out once, when the type is made (`represent`). The walks
/// over values read this, not the kind, so a kind laid out as one of these
/// needs nothing more.
#[derive(Clone, Debug)]
pub enum Representation {
    /// One number of this class: `bool`, an integer, a float, `&cstr`, a
    /// reference or a raw pointer.
    Register(Class),
    /// An address, then a second word: a slice, `&str`, an interface
    /// reference or an owned interface.
    TwoWords { second: SecondWord },
    /// Fields in order, in memory, at `offsets` (`record`): a struct, whose
    /// fields' types these are, and a range. `holders` is what
    /// `Types::holders_in` gives for it, and `mutable_holder` whether one of
    /// them is mutable. All of it is worked out once, as fields nest as deep
    /// as declarations do and can repeat.
    Record {
        fields: Box<[TypeId]>,
        offsets: Box<[u64]>,
        size: u64,
        align: u64,
        holders: usize,
        mutable_holder: bool,
    },
    /// `count` values of `base` one after another, in memory: an array. A
    /// repeat of repeats is one repeat, so `base` is never one and nothing
    /// walks the levels of arrays in arrays, which nest as deep as the source
    /// does. `count` is `None` while a length is each copy's.
    Repeat { base: TypeId, count: Option<u64> },
    /// A tag of the class `tag` at the start, the place of the value's case
    /// among its enum's, then one slot at `payload_offset` that every case's
    /// payload shares, `None` for a case without one (`variants`): an enum.
    Variants {
        tag: Class,
        payloads: Box<[Option<TypeId>]>,
        payload_offset: u64,
        size: u64,
        align: u64,
    },
    /// No value: an error's type, `void`, or a function's.
    Nothing,
}

/// What the second of two words holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecondWord {
    /// How many values the address points to: a slice's and `&str`'s.
    Length,
    /// The table of the methods of the value at the address: an interface
    /// reference's and an owned interface's.
    Table,
}

/// The place of an optional's case `none`, which holds nothing.
pub const OPTIONAL_NONE: u32 = 0;

/// The place of an optional's case that holds a value.
pub const OPTIONAL_HOLDS: u32 = 1;

/// The representation of a value of `ty`, made from its parts' when it is
/// added (`Types::intern`); `None` for a type no value has until a copy or a
/// check decides it: a declared name not defined yet, a type parameter, an
/// undecided type, or a range of a type that is no integer, a copy's error.
#[deny(
    clippy::wildcard_enum_match_arm,
    clippy::match_wildcard_for_single_variants
)]
pub(crate) fn represent(types: &Types, ty: &Type) -> Option<Representation> {
    Some(match ty {
        Type::Bool => Representation::Register(Class::I8),
        Type::Integer(integer) => Representation::Register(Class::integer(integer.bits)),
        Type::Float(float) => Representation::Register(float.class()),
        Type::CString | Type::Reference { .. } | Type::RawPointer { .. } => {
            Representation::Register(Class::Pointer)
        }
        Type::Slice { .. } | Type::Str => Representation::TwoWords {
            second: SecondWord::Length,
        },
        Type::InterfaceReference { .. } | Type::Interface { .. } => Representation::TwoWords {
            second: SecondWord::Table,
        },
        Type::Range { element } if matches!(types[*element], Type::Integer(_)) => {
            record(types, types.range_fields(*element).map(|(_, ty)| ty).into())
        }
        Type::Array { element, length } => {
            let (base, inner) = match types.representation(*element) {
                Some(&Representation::Repeat { base, count }) => (base, count),
                // A declared name never becomes a repeat.
                _ => (types.real(*element), Some(1)),
            };
            let count = inner.zip(length.known_length());
            Representation::Repeat {
                base,
                count: count.map(|(inner, length)| inner.saturating_mul(length)),
            }
        }
        // An open one is laid out in each copy, where its parts are known.
        Type::Tuple { parts } => {
            if (parts.iter())
                .any(|&part| types.is_open(part) || types.representation(part).is_none())
            {
                return None;
            }
            record(types, parts.clone())
        }
        // Cases at `OPTIONAL_NONE`, then `OPTIONAL_HOLDS`.
        Type::Optional { value } => {
            types.representation(*value)?;
            variants(types, [None, Some(types.real(*value))].into())
        }
        Type::Invalid | Type::Void | Type::Never | Type::Function { .. } => Representation::Nothing,
        // An alias is read through to its type (`Types::representation`).
        Type::Range { .. }
        | Type::Named { .. }
        | Type::Parameter { .. }
        | Type::Undecided
        | Type::Alias { .. } => return None,
        Type::Struct { .. } | Type::Enum { .. } => {
            unreachable!("a declared type's is given when it is defined (`define_struct`)")
        }
    })
}

/// The record of `fields`, complete types in order: each field at the next
/// multiple of its alignment, the size rounded up to the largest.
pub fn record(types: &Types, fields: Box<[TypeId]>) -> Representation {
    let (mut offsets, mut end, mut align) = (Vec::with_capacity(fields.len()), 0u64, 1);
    for &field in &fields {
        let (size, field_align) = layout(types, field);
        let offset = end
            .checked_next_multiple_of(field_align)
            .unwrap_or(u64::MAX);
        offsets.push(offset);
        end = offset.saturating_add(size);
        align = align.max(field_align);
    }
    Representation::Record {
        offsets: offsets.into(),
        size: end.checked_next_multiple_of(align).unwrap_or(u64::MAX),
        align,
        holders: (fields.iter())
            .map(|&field| types.holders_in(field))
            .fold(0, usize::saturating_add),
        mutable_holder: (fields.iter()).any(|&field| types.holds_loans(field) == Some(true)),
        fields,
    }
}

/// The variants of an enum whose cases have `payloads`, complete types in
/// case order: a tag in the narrowest of `u8`, `u16` and `u32` that numbers
/// every case, then the payload slot, as big as the biggest payload and
/// aligned as the most aligned one; the size rounded up to the alignment.
pub fn variants(types: &Types, payloads: Box<[Option<TypeId>]>) -> Representation {
    let tag = match payloads.len() {
        0..=256 => Class::I8,
        257..=65_536 => Class::I16,
        _ => Class::I32,
    };
    let tag_bytes = tag.bytes(types.target.pointer_bytes());
    let (mut slot_size, mut align) = (0u64, tag_bytes);
    for &payload in payloads.iter().flatten() {
        let (size, payload_align) = layout(types, payload);
        slot_size = slot_size.max(size);
        align = align.max(payload_align);
    }
    let payload_offset = tag_bytes.next_multiple_of(align);
    let end = payload_offset.saturating_add(slot_size);
    Representation::Variants {
        tag,
        payloads,
        payload_offset,
        size: end.checked_next_multiple_of(align).unwrap_or(u64::MAX),
        align,
    }
}

/// The tag of a value of the enum type `ty`, as the unsigned integer type
/// of its class, at the value's start; and where its payload slot starts.
pub fn enum_placed(types: &Types, ty: TypeId) -> (TypeId, u64) {
    let Some(&Representation::Variants {
        tag,
        payload_offset,
        ..
    }) = types.representation(ty)
    else {
        unreachable!("only an enum has a tag")
    };
    let tag = match tag {
        Class::I8 => TypeId::U8,
        Class::I16 => TypeId::U16,
        _ => TypeId::U32,
    };
    (tag, payload_offset)
}

/// The size and alignment in bytes of a value of type `ty` in memory for
/// the target of `types`: an integer is aligned as the next of 8, 16, 32, 64
/// and 128 bits that holds it, a 64-bit one as the target says, and wider
/// ones as 128; its size is rounded up to that. LLVM loads and stores a
/// scalar itself, so a scalar's must match LLVM's; a value kept in memory is
/// bytes to LLVM, so this alone says where its parts are. A size past `u64`
/// is `u64::MAX`, more than any machine's `largest_object`: the checker
/// rejects such a type, so no later phase lays it out.
pub fn layout(types: &Types, ty: TypeId) -> (u64, u64) {
    let pointer_bytes = types.target.pointer_bytes();
    match types.representation(ty) {
        Some(&Representation::Register(class)) => {
            let align = match class {
                Class::I8 => 1,
                Class::I16 => 2,
                Class::I32 | Class::F32 => 4,
                Class::I64 | Class::F64 => types.target.i64_align,
                Class::I128 | Class::Wide(_) => 16,
                Class::Pointer => pointer_bytes,
            };
            (class.bytes(pointer_bytes), align)
        }
        Some(Representation::TwoWords { .. }) => (2 * pointer_bytes, pointer_bytes),
        Some(
            &Representation::Record { size, align, .. }
            | &Representation::Variants { size, align, .. },
        ) => (size, align),
        Some(&Representation::Repeat { base, count }) => {
            let (size, align) = layout(types, base);
            // An open type is never laid out: no copy is made from it.
            let count = count.expect("only a type whose lengths are all known is laid out");
            (size.saturating_mul(count), align)
        }
        Some(Representation::Nothing) | None => {
            unreachable!("no value is laid out with this type: a copy's types are known")
        }
    }
}

/// Part `index` of a value of the type `ty`: a record's field, an array's
/// element, one of two words, or the payload of an enum's case `index`;
/// where it is from the value's start, in bytes, and its type. The second of
/// two words is a `usize` length or a table's address.
pub fn part_placed(types: &Types, ty: TypeId, index: u64) -> (u64, TypeId) {
    match types.representation(ty) {
        Some(Representation::Record {
            fields, offsets, ..
        }) => (offsets[index as usize], fields[index as usize]),
        Some(Representation::Variants {
            payloads,
            payload_offset,
            ..
        }) => (
            *payload_offset,
            payloads[index as usize].expect("a case read for its payload has one"),
        ),
        Some(&Representation::TwoWords { second }) => {
            let second = match second {
                SecondWord::Length => types.usize,
                SecondWord::Table => TypeId::RAWPTR,
            };
            let pointer_bytes = types.target.pointer_bytes();
            [(0, TypeId::RAWPTR), (pointer_bytes, second)][index as usize]
        }
        // Its base is the innermost element; a part is one level down.
        Some(Representation::Repeat { .. }) => {
            let (element, _) = types[ty].elements().expect("a repeat is an array");
            let (stride, _) = layout(types, element);
            (stride * index, element)
        }
        Some(Representation::Register(_) | Representation::Nothing) | None => {
            unreachable!("only a record, an array, two words and an enum have parts")
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::semantic_types::TypeId;
    use crate::semantic_types::Types;
    use machine::Machine;

    use super::Representation;
    use super::record;

    /// Each struct's field offsets and size match what LLVM gives on x86-64
    /// and AArch64, and with 32-bit pointers on i686 (measured with
    /// `getelementptr` folded by clang `-O1`, `-m32` for i686).
    #[test]
    fn records_match_llvm() {
        let mut x86_64_types = Types::new(Machine::named("x86_64-linux").unwrap());
        let mut i686_types = Types::new(Machine::named("i686-linux").unwrap());
        let [i8, i24, i40, i128, i200] = ["i8", "i24", "i40", "i128", "i200"].map(|name| {
            let id = x86_64_types.builtin(name).unwrap();
            // Added in the same order, a type has one id in both tables.
            assert_eq!(i686_types.builtin(name).unwrap(), id);
            id
        });
        let laid_out = |types: &Types, fields: &[TypeId]| match record(types, fields.into()) {
            Representation::Record { offsets, size, .. } => (offsets.into_vec(), size),
            _ => unreachable!("`record` makes a record"),
        };
        let layout = |fields: &[TypeId]| laid_out(&x86_64_types, fields);
        assert_eq!(layout(&[TypeId::I32, TypeId::I64]), (vec![0, 8], 16));
        assert_eq!(
            layout(&[TypeId::BOOL, i128, TypeId::I32]),
            (vec![0, 16, 32], 48)
        );
        assert_eq!(layout(&[i8, i24, i8]), (vec![0, 4, 8], 12));
        assert_eq!(layout(&[i8, i200, i8]), (vec![0, 16, 48], 64));
        assert_eq!(layout(&[i8, i40]), (vec![0, 8], 16));
        assert_eq!(
            layout(&[i8, TypeId::F64, TypeId::CSTR]),
            (vec![0, 8, 16], 24)
        );
        assert_eq!(layout(&[]), (vec![], 0));
        let i686 = |fields: &[TypeId]| laid_out(&i686_types, fields);
        assert_eq!(i686(&[TypeId::I32, TypeId::I64]), (vec![0, 4], 12));
        assert_eq!(
            i686(&[TypeId::BOOL, i128, TypeId::I32]),
            (vec![0, 16, 32], 48)
        );
        assert_eq!(i686(&[i8, i24, i8]), (vec![0, 4, 8], 12));
        assert_eq!(i686(&[i8, i200, i8]), (vec![0, 16, 48], 64));
        assert_eq!(i686(&[i8, i40]), (vec![0, 4], 12));
        assert_eq!(i686(&[i8, TypeId::F64, TypeId::CSTR]), (vec![0, 4, 12], 16));
    }
}
