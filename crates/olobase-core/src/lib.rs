//! Olobase core: data model, validation and RDF generation.
//!
//! This crate is pure and synchronous: no I/O, no web, database, HTTP client
//! or async runtime dependencies. Everything validation needs from outside is
//! handed in by the server ("collect, fetch, validate").

pub mod diff;
pub mod error;
pub mod lang;
pub mod merge;
pub mod model;
pub mod rdf;
pub mod schema;
pub mod search;
pub mod validate;

pub use diff::{Change, Op, diff};
pub use error::ParseError;
pub use lang::LangTag;
pub use merge::{Conflict, Conflicts, merge};
pub use model::*;
pub use search::{SearchDoc, SearchTerm, SearchValue, search_doc, search_values};
pub use validate::{
    RefSet, Resolved, ValidationConfig, ValidationError, check_references, check_structure,
    referenced_ids, validate,
};
