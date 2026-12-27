//! Standalone pure-Rust text matching, globbing, `.gitignore` filtering, and
//! multi-hunk unified diff utilities.

mod gitignore;
mod glob;
mod line_ending;
mod multi_replace;
mod regex_ast;
mod regex_nfa;
mod replace_match;
mod scoring;
mod sequential_fallback;
mod symbols;
mod symbols_python;
mod symbols_rust;
mod symbols_ts_js;
mod unified_diff;

pub use gitignore::GitIgnoreStack;
pub use glob::glob_matches;
pub use line_ending::{
    LineEnding, MultiReplaceResult, ReplaceHunk, apply_line_ending, detect_line_ending,
    format_edited_context_preview, normalize_to_lf,
};
pub use multi_replace::apply_multi_replace;
pub use regex_ast::SimpleRegex;
pub use scoring::score_search_match;
pub use symbols::{
    CodeSymbol, SymbolKind, SymbolLanguage, detect_symbol_language, extract_symbols,
    extract_symbols_for_language, format_symbol_outline, parse_symbol_kind,
};
pub use unified_diff::build_multi_hunk_unified_diff;

#[cfg(test)]
mod tests;
