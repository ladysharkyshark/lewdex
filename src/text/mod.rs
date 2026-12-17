//! Unicode text handling shared by sorting and search.
//!
//! Everything here wraps ICU4X with compiled data, so every type is free to
//! construct and nothing is hand-rolled:
//!
//! - [`TextFold`] turns text into the form that search compares: full case
//!   folding, canonical decomposition, non-spacing marks dropped.
//! - [`SortKey`] is a collation key for natural, case- and accent-aware
//!   ordering (`file 2` before `file 10`).
//! - [`Tokenizer`] splits text into folded [`Token`]s that remember where they
//!   came from, with [`WordTokenizer`] for prose and [`FilenameTokenizer`]
//!   for release-style file names.

mod fold;
mod sort;

pub use fold::TextFold;
pub use sort::SortKey;

#[cfg(test)]
mod tests;
