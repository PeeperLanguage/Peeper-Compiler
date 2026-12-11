//! Semantic facts recorded for hover, definition and completion.

use crate::semantic_types::TypeId;
use crate::thir::Symbol;
use ids::DeclarationCopy;
use ids::DefId;
use source::Span;

/// What the checker found at a span in a module. Collected only for an
/// editor query.
#[derive(Clone, Copy, Debug)]
pub struct Fact {
    pub span: Span,
    pub kind: FactKind,
}

#[derive(Clone, Copy, Debug)]
pub enum FactKind {
    /// A name, where it is declared or used: what it stands for; never an
    /// enum case, which is a `Member` (`FactKind::named`).
    Name(Symbol),
    /// A number or string literal: the type it got.
    Literal(TypeId),
    /// A qualified path's explicit owner, including its type arguments.
    PathType(TypeId),
    /// A tuple's part where it is read, the `0` of `t.0`: the part's type.
    /// No declaration names it, so it is no name.
    Part(TypeId),
    /// The name of a function with type or `const` parameters, where it is
    /// called: the copy the call made, and that copy's function type.
    Copy {
        function: DeclarationCopy,
        ty: TypeId,
    },
    /// A field of a struct, a method of an interface or a case of an enum,
    /// where it is declared or used: the type declaration `owner`, and its
    /// place among the fields, methods or cases.
    Member { owner: DefId, place: u32 },
    /// A parameter that is not `const`, where it is declared, with or
    /// without a body: its type in the function's signature, invalid after
    /// an error, and whether it is written `mut`. A body's uses of it name
    /// the variable the body makes for it (`Symbol::Local`).
    Parameter { ty: TypeId, mutable: bool },
}

impl FactKind {
    /// The fact of a name that stands for `symbol`: a case is a member of
    /// its enum, as a field is of its struct.
    pub fn named(symbol: Symbol) -> FactKind {
        match symbol {
            Symbol::Case { owner, place } => FactKind::Member { owner, place },
            symbol => FactKind::Name(symbol),
        }
    }
}
