//! Constant values, as the MIR and a compile-time run hold them; a
//! constant with its type is `model`'s `semantic_types::Constant`.

use std::sync::Arc;

use bigint::Limbs;

/// Limits for the expanded payload, independent of its layout in memory.
pub const MAX_AGGREGATE_DEPTH: usize = 129;
pub const AGGREGATE_BUDGET: usize = 16 << 20;
pub const AGGREGATE_VALUE_COST: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Value {
    Bool(bool),
    /// Read through the integer's own type: the same bits are 255 as `u8` and
    /// -1 as `i8`.
    Integer(Limbs),
    /// The value's bits as an `f64`; an `f32` value widened, which is exact.
    /// Bits, not an `f64`, so that every value equals itself, NaN included.
    Float(u64),
    /// The bytes of a string, such as a `c"..."` literal's (a `&cstr`), without
    /// the zero byte that ends a C string.
    Bytes(Box<[u8]>),
    /// The null address: `none` as a raw pointer.
    Null,
    /// The array elements or struct/range fields in layout order. Their
    /// types come from the enclosing constant's type, not this payload.
    Aggregate(Arc<[Value]>),
}

/// The bits of an integer in full: decimal when they fit one limb, else hex
/// of every limb, so a dump never narrows a wide value.
pub fn integer_text(limbs: &Limbs) -> String {
    match limbs.as_slice() {
        [low, high @ ..] if high.iter().all(|&limb| limb == 0) => low.to_string(),
        wide => {
            let hex: Vec<String> = wide
                .iter()
                .rev()
                .map(|limb| format!("{limb:016x}"))
                .collect();
            format!("0x{}", hex.concat())
        }
    }
}
