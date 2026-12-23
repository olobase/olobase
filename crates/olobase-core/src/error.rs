//! Core error types.

use thiserror::Error;

/// Error returned when parsing an identifier or a language tag fails.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ParseError {
    #[error(
        "invalid item id `{0}`: expected `E` followed by a positive number without leading zeros"
    )]
    ItemId(String),
    #[error(
        "invalid property id `{0}`: expected `P` followed by a positive number without leading zeros"
    )]
    PropertyId(String),
    #[error(
        "invalid schema id `{0}`: expected `S` followed by a positive number without leading zeros"
    )]
    SchemaId(String),
    #[error(
        "invalid entity id `{0}`: expected an item id (`E42`), a property id (`P1`) or a schema id (`S1`)"
    )]
    EntityId(String),
    #[error("invalid language tag `{0}`")]
    LangTag(String),
}
