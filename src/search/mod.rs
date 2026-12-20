//! Library search (plan step 6).
//!
//! ```text
//!  query box ──parse──▶ Query ──expand each term──▶ (TermId, Quality)…
//!                                   │  exact / prefix / Levenshtein DFA
//!                                   ▼  over the fst + delta dictionary
//!  panel filters ──▶ allowed ids ──▶ postings (id, field mask)
//!                                   │  AND across terms, OR across expansions
//!                                   ▼
//!                       BM25F-lite + nucleo bonus (or nucleo fallback)
//!                                   ▼
//!                  catalogue Position order ──▶ page + cursor ──▶ highlight
//! ```
//!
//! The index stores ids, folded terms and facet labels only. Text for
//! phrases, nucleo, sorting and highlighting comes from a [`RecordSource`](doc::RecordSource),
//! so tests feed plain structs and the app feeds its file table.

pub mod analyze;
pub mod dict;
pub mod doc;
pub mod http;
pub mod index;
pub mod live;
pub mod matcher;
pub mod query;
pub mod score;
pub mod sort;

#[cfg(test)]
mod tests;
