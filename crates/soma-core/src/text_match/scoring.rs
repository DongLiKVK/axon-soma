//! Search hit definition-weighting scorer.

use super::regex_ast::SimpleRegex;
use super::symbols::{SymbolLanguage, detect_symbol_language, take_ident};
use super::symbols_python::parse_python_decl;
use super::symbols_rust::{parse_rust_decl, strip_rust_modifiers};
use super::symbols_ts_js::parse_ts_js_decl;

fn extract_line_def_name(rel_path: &str, line: &str) -> Option<String> {
    let trimmed = line.trim();
    match detect_symbol_language(rel_path) {
        Some(SymbolLanguage::Rust) => parse_rust_decl(trimmed, false)
            .map(|(_, name)| name)
            .or_else(|| {
                let s = strip_rust_modifiers(trimmed);
                for kw in ["type ", "const ", "static "] {
                    if let Some(rest) = s.strip_prefix(kw) {
                        return take_ident(rest.trim_start()).map(|(n, _)| n.to_string());
                    }
                }
                None
            }),
        Some(SymbolLanguage::Python) => parse_python_decl(trimmed).map(|(_, name)| name),
        Some(SymbolLanguage::TypeScript | SymbolLanguage::JavaScript) => {
            parse_ts_js_decl(trimmed, None)
                .or_else(|| parse_ts_js_decl(trimmed, Some("_")))
                .map(|(_, name)| name)
        }
        None => parse_rust_decl(trimmed, false)
            .or_else(|| parse_python_decl(trimmed))
            .or_else(|| parse_ts_js_decl(trimmed, None))
            .map(|(_, name)| name),
    }
}

fn is_comment_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || trimmed.starts_with("* ")
        || trimmed == "*"
        || trimmed.starts_with('#')
}

/// Scores a single matching line so definitions rank ahead of usages and comments.
///
/// - `3`: definition line whose declared symbol name matches `query` / `regex`
/// - `2`: definition line matched elsewhere on the line
/// - `1`: normal non-comment code or text match
/// - `0`: comment line match
#[must_use]
pub fn score_search_match(
    rel_path: &str,
    line: &str,
    query: &str,
    regex: Option<&SimpleRegex>,
) -> u8 {
    if is_comment_line(line) {
        return 0;
    }

    if let Some(def_name) = extract_line_def_name(rel_path, line) {
        let name_matches = if let Some(re) = regex {
            re.is_match(&def_name)
        } else {
            def_name
                .to_ascii_lowercase()
                .contains(&query.to_ascii_lowercase())
        };
        if name_matches {
            return 3;
        }
        return 2;
    }

    // Check heuristic definition keywords even for nested Rust/TS/JS lines.
    let trimmed = line.trim();
    if let Some((_, _)) = parse_rust_decl(trimmed, true) {
        return 2;
    }

    1
}
