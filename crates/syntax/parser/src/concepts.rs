//! One file per concept, each with its parse rows (`rows`); the checker has
//! a file of the same name for each. A concept uses the parser's engine,
//! never another concept.

pub(crate) mod arrays;
pub(crate) mod chars;
pub(crate) mod enums;
pub(crate) mod interfaces;
pub(crate) mod leaving;
pub(crate) mod matching;
pub(crate) mod optionals;
pub(crate) mod pipes;
pub(crate) mod printing;
pub(crate) mod ranges;
pub(crate) mod raw_pointers;
pub(crate) mod structs;
