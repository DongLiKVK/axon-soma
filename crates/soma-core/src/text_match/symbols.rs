//! Shared symbol types, outline formatting, and lexical scanning primitives.

use std::fmt::Write as _;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::symbols_python::extract_python_symbols;
use super::symbols_rust::extract_rust_symbols;
use super::symbols_ts_js::extract_ts_js_symbols;

/// Supported programming languages for lightweight symbol indexing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolLanguage {
    Rust,
    Python,
    TypeScript,
    JavaScript,
}

/// Kind of top-level or nested code symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    Function,
    Method,
    Struct,
    Enum,
    Trait,
    Impl,
    Module,
    Class,
    Interface,
    TypeAlias,
    Export,
}

impl SymbolKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Function => "fn",
            Self::Method => "method",
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Trait => "trait",
            Self::Impl => "impl",
            Self::Module => "mod",
            Self::Class => "class",
            Self::Interface => "interface",
            Self::TypeAlias => "type",
            Self::Export => "export",
        }
    }
}

/// Extracted code symbol with 1-based inclusive line span.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeSymbol {
    pub name: String,
    pub kind: SymbolKind,
    pub language: SymbolLanguage,
    pub start_line: usize,
    pub end_line: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    pub signature: String,
}

/// Infers a [`SymbolLanguage`] from a file path's extension.
#[must_use]
pub fn detect_symbol_language(path: &str) -> Option<SymbolLanguage> {
    let ext = Path::new(path).extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "rs" => Some(SymbolLanguage::Rust),
        "py" | "pyi" => Some(SymbolLanguage::Python),
        "ts" | "tsx" | "mts" | "cts" => Some(SymbolLanguage::TypeScript),
        "js" | "jsx" | "mjs" | "cjs" => Some(SymbolLanguage::JavaScript),
        _ => None,
    }
}

/// Parses a user-supplied symbol kind label (including common aliases).
#[must_use]
pub fn parse_symbol_kind(raw: &str) -> Option<SymbolKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "fn" | "function" => Some(SymbolKind::Function),
        "method" => Some(SymbolKind::Method),
        "struct" => Some(SymbolKind::Struct),
        "enum" => Some(SymbolKind::Enum),
        "trait" => Some(SymbolKind::Trait),
        "impl" => Some(SymbolKind::Impl),
        "mod" | "module" => Some(SymbolKind::Module),
        "class" => Some(SymbolKind::Class),
        "interface" => Some(SymbolKind::Interface),
        "type" | "type_alias" | "typealias" => Some(SymbolKind::TypeAlias),
        "export" => Some(SymbolKind::Export),
        _ => None,
    }
}

/// Extracts code symbols from `content` using the language inferred from `path`.
#[must_use]
pub fn extract_symbols(path: &str, content: &str) -> Vec<CodeSymbol> {
    let Some(lang) = detect_symbol_language(path) else {
        return Vec::new();
    };
    extract_symbols_for_language(lang, content)
}

/// Extracts code symbols from `content` for an explicit [`SymbolLanguage`].
#[must_use]
pub fn extract_symbols_for_language(language: SymbolLanguage, content: &str) -> Vec<CodeSymbol> {
    match language {
        SymbolLanguage::Rust => extract_rust_symbols(content),
        SymbolLanguage::Python => extract_python_symbols(content),
        SymbolLanguage::TypeScript | SymbolLanguage::JavaScript => {
            extract_ts_js_symbols(language, content)
        }
    }
}

/// Formats a compact LLM-friendly symbol outline for `path`.
#[must_use]
pub fn format_symbol_outline(path: &str, symbols: &[CodeSymbol]) -> String {
    if symbols.is_empty() {
        return format!("// {path} (no symbols found)");
    }
    let mut out = format!("// {path} ({} symbols)", symbols.len());
    for sym in symbols {
        let range = if sym.start_line == sym.end_line {
            format!("L{}", sym.start_line)
        } else {
            format!("L{}..L{}", sym.start_line, sym.end_line)
        };
        let kind = sym.kind.as_str();
        let owner = sym
            .container
            .as_deref()
            .map(|c| format!(" [{c}]"))
            .unwrap_or_default();
        let sig = compact_signature(&sym.signature);
        let _ = write!(out, "\n{range:<12} {kind:<9} {}{owner} — {sig}", sym.name);
    }
    out
}

pub(super) fn compact_signature(sig: &str) -> String {
    let collapsed = sig.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_end_matches('{').trim();
    if trimmed.chars().count() > 100 {
        let cut: String = trimmed.chars().take(100).collect();
        format!("{cut}...")
    } else {
        trimmed.to_string()
    }
}

pub(super) fn is_ident_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_' || ch == '$'
}

pub(super) fn is_ident_continue(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '$'
}

pub(super) fn take_ident(s: &str) -> Option<(&str, &str)> {
    let mut chars = s.char_indices();
    let (_, first) = chars.next()?;
    if !is_ident_start(first) {
        return None;
    }
    let mut end = first.len_utf8();
    for (idx, ch) in chars {
        if is_ident_continue(ch) {
            end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    Some((&s[..end], &s[end..]))
}

pub(super) fn skip_balanced_group(s: &str, open: char, close: char) -> Option<&str> {
    if !s.starts_with(open) {
        return None;
    }
    let mut depth = 0usize;
    for (idx, ch) in s.char_indices() {
        if ch == open {
            depth += 1;
        } else if ch == close {
            depth -= 1;
            if depth == 0 {
                return Some(&s[idx + ch.len_utf8()..]);
            }
        }
    }
    None
}

pub(super) fn count_braces(line: &str) -> (usize, usize) {
    let mut open = 0usize;
    let mut close = 0usize;
    for ch in line.chars() {
        if ch == '{' {
            open += 1;
        } else if ch == '}' {
            close += 1;
        }
    }
    (open, close)
}

#[derive(Debug, Clone)]
pub(super) struct OpenBlock {
    pub(super) symbol_idx: usize,
    pub(super) name: String,
    pub(super) kind: SymbolKind,
    pub(super) open_depth: usize,
}

#[derive(Debug, Clone)]
pub(super) struct PendingDecl {
    pub(super) symbol_idx: usize,
    pub(super) name: String,
    pub(super) kind: SymbolKind,
    pub(super) awaiting_body: bool,
}
