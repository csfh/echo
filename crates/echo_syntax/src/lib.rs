//! Grammar and syntax metadata facts for tooling generators.

#![forbid(unsafe_code)]

pub mod escapes;
pub mod leaders;
pub mod tree_sitter;

pub use escapes::{EscapeError, decode_escape, skip_bad_escape};
pub use leaders::{LEADERS, LeaderFamily, LeaderKind, is_leader_char};
pub use tree_sitter::{
    GrammarFile, leader_glyphs, leader_token_names, tree_sitter_package_files,
    write_tree_sitter_grammar,
};

/// Stable crate identity for workspace linkage checks.
pub fn crate_name() -> &'static str {
    env!("CARGO_PKG_NAME")
}
