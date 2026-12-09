//! Enums: the type an enum declaration makes, and its cases' payloads.

use super::Type;
use super::TypeId;
use super::Types;
use crate::layout;

impl Types {
    /// Makes the declared name `named` the enum laid out as `variants`
    /// (`layout::variants` of its payloads), under its id, as
    /// `define_struct` does for a struct.
    pub fn define_enum(&mut self, named: TypeId, variants: layout::Representation) {
        let entry = &mut self.types[named.0 as usize];
        let Type::Named {
            definition,
            arguments,
        } = entry.ty
        else {
            unreachable!("only a declared name becomes an enum");
        };
        entry.ty = Type::Enum {
            definition,
            arguments,
        };
        entry.representation = Some(variants);
    }

    /// The payload type of each case of the enum `id`, in case order, `None`
    /// for a case without one; `None` for any other type.
    pub fn payloads(&self, id: TypeId) -> Option<&[Option<TypeId>]> {
        match self.representation(id) {
            Some(layout::Representation::Variants { payloads, .. }) => Some(payloads),
            _ => None,
        }
    }
}
