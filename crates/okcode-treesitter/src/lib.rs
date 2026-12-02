//! okcode-treesitter — tree-sitter extraction (lib/analysis/treesitter.js, + the tree-sitter path of parse.js#extract).
mod arena;
mod php;
mod phptags;
mod pytags;
mod pyvalues;
mod tstags;
mod treesitter;
pub use treesitter::*;
#[doc(hidden)]
pub use tstags::{IMPORT_PATTERNS as TS_IMPORT_PATTERNS, TAG_PATTERNS as TS_TAG_PATTERNS};
