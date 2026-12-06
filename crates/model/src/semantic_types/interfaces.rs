//! Interfaces: the type an interface declaration makes, and the
//! implementations of it that interface references carry.

use crate::DeclarationCopy;

use super::ImplementationId;
use super::Type;
use super::TypeId;
use super::Types;
use crate::layout;

impl ImplementationId {
    /// Its place in `Types`'s list, which an interface reference's second
    /// word holds.
    pub fn index(self) -> usize {
        self.0 as usize
    }

    /// The one at place `index`, read back from an interface reference.
    pub fn from_index(index: usize) -> ImplementationId {
        ImplementationId(
            u32::try_from(index).expect("a program has fewer than 2^32 implementations"),
        )
    }
}

impl Types {
    /// Makes the declared name `named` the interface whose methods have the
    /// function types `methods`, under its id, so an `&Shape` written before
    /// the interface was checked, as its own methods' `&self` is, is the
    /// `&Shape` of after.
    pub fn define_interface(&mut self, named: TypeId, methods: Box<[TypeId]>) {
        let Type::Named { definition, .. } = self.types[named.0 as usize].ty else {
            unreachable!("only a declared name becomes an interface");
        };
        let interface = Type::Interface {
            definition,
            methods,
        };
        let representation = layout::represent(self, &interface);
        let entry = &mut self.types[named.0 as usize];
        entry.ty = interface;
        entry.representation = representation;
    }

    /// The implementation whose functions are `methods`, in its interface's
    /// order, added the first time: a generic type's copy's are copies too
    /// (`fn Box<T>::name`). One kept from compile to compile is not added
    /// again.
    pub fn add_implementation(&mut self, methods: Box<[DeclarationCopy]>) -> ImplementationId {
        if let Some(&id) = self.implementation_ids.get(&methods) {
            return id;
        }
        let id = ImplementationId::from_index(self.implementations.len());
        self.implementations.push(methods.clone());
        self.implementation_ids.insert(methods, id);
        id
    }

    /// The functions of the implementation `id`, in its interface's order.
    pub fn implementation(&self, id: ImplementationId) -> &[DeclarationCopy] {
        &self.implementations[id.index()]
    }
}
