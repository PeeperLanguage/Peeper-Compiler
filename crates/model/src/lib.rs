//! The program's data after parsing: the loaded program, THIR and the type
//! model. The syntax tree is the `tree` crate's, the MIR the `mir` crate's,
//! and the ids every phase shares the `ids` crate's. Each phase keeps its own
//! node types (`thir`, `mir`); the crates that build them hold only logic.
//! See docs/ir-design.md.

pub mod arithmetic;
pub mod editor_facts;
pub mod entries;
pub mod layout;
pub mod program;
pub mod semantic_types;
pub mod thir;

use ids::DeclarationCopy;

/// What a call runs: a declared function, or the method at this position
/// in the table of the interface reference that is the call's first
/// argument, which the call gives as its `self` (THIR's `Call`; MIR has its
/// own `Callee`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Callee {
    Function(DeclarationCopy),
    Method(u32),
}
