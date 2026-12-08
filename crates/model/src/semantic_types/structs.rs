//! Structs: the type a struct declaration makes, and its fields.

use super::Members;
use super::Type;
use super::TypeId;
use super::Types;
use crate::layout;

impl Types {
    /// Makes the declared name `named` the struct laid out as `record`
    /// (`layout::record` of its fields), under its id, so a `*T` written
    /// before `T` was complete is the `*T` of after.
    pub fn define_struct(&mut self, named: TypeId, record: layout::Representation) {
        let entry = &mut self.types[named.0 as usize];
        let Type::Named {
            definition,
            arguments,
        } = entry.ty
        else {
            unreachable!("only a declared name becomes a struct");
        };
        entry.ty = Type::Struct {
            definition,
            arguments,
        };
        entry.representation = Some(record);
    }

    /// What a name after `.` can mean on the type `id`: its fields, for a
    /// struct. A type with members can also have functions with it as owner.
    pub fn members(&self, id: TypeId) -> Option<Members<'_>> {
        let Type::Struct { definition, .. } = self[id] else {
            return None;
        };
        let Some(layout::Representation::Record {
            fields, offsets, ..
        }) = self.representation(id)
        else {
            unreachable!("a struct is a record")
        };
        Some(Members {
            definition,
            fields,
            offsets,
        })
    }
}

impl Type {
    /// Whether a value of the type has fields: a struct, a copy or one given
    /// an open type, whose fields are read with what it is given.
    pub fn has_fields(&self) -> bool {
        matches!(self, Type::Struct { .. } | Type::Named { .. })
    }
}
