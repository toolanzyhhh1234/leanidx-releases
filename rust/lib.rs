//! CPU retrieval over format-2 source snapshots. The engine builds without Python.
#![forbid(unsafe_code)]

pub mod catalog;
pub mod incremental;
pub mod indexing;
mod names;
pub mod source;
pub mod sparse;
#[cfg(feature = "native")]
pub mod symbolic;

/// Borrow unescaped JSON strings from the input while decoding a shard.
/// Escaped values need an owned buffer, including quoted Lean identifiers.
#[derive(serde::Deserialize, Eq, PartialEq, Ord, PartialOrd)]
struct Text<'a>(#[serde(borrow)] std::borrow::Cow<'a, str>);
