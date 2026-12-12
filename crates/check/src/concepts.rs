//! One file per concept, named as the parser's file that reads it. A
//! concept uses `base` and the phases, never another concept.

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
pub(crate) mod slices;
pub(crate) mod structs;
pub(crate) mod tuples;
