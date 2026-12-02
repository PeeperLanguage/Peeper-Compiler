//! Semantic facts recorded for hover, definition and completion.

use crate::DeclarationCopy;
use crate::DefId;
use crate::semantic_types::TypeId;
use crate::thir::Symbol;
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
    /// A name, where it is declared or used: what it stands for.
    Name(Symbol),
    /// A number or string literal: the type it got.
    Literal(TypeId),
    /// A qualified path's explicit owner, including its type arguments.
    PathType(TypeId),
    /// The name of a function with type or `const` parameters, where it is
    /// called: the copy the call made, and that copy's function type.
    Copy {
        function: DeclarationCopy,
        ty: TypeId,
    },
    /// A field of a struct or a method of an interface, where it is
    /// declared or used: the type declaration `owner`, and its place among
    /// the fields or methods.
    Member { owner: DefId, place: u32 },
    /// A parameter that is not `const`, where it is declared, with or
    /// without a body: its type in the function's signature, invalid after
    /// an error, and whether it is written `mut`. A body's uses of it name
    /// the variable the body makes for it (`Symbol::Local`).
    Parameter { ty: TypeId, mutable: bool },
}
