//! Lightweight pure-Rust symbol extractor for Python source files.

use super::symbols::{CodeSymbol, SymbolKind, SymbolLanguage, take_ident};

fn python_indent_width(line: &str) -> usize {
    let mut width = 0usize;
    for ch in line.chars() {
        match ch {
            ' ' => width += 1,
            '\t' => width += 4,
            _ => break,
        }
    }
    width
}

pub(super) fn parse_python_decl(trimmed: &str) -> Option<(SymbolKind, String)> {
    if let Some(rest) = trimmed.strip_prefix("async def ") {
        let (name, _) = take_ident(rest.trim_start())?;
        return Some((SymbolKind::Function, name.to_string()));
    }
    if let Some(rest) = trimmed.strip_prefix("def ") {
        let (name, _) = take_ident(rest.trim_start())?;
        return Some((SymbolKind::Function, name.to_string()));
    }
    if let Some(rest) = trimmed.strip_prefix("class ") {
        let (name, _) = take_ident(rest.trim_start())?;
        return Some((SymbolKind::Class, name.to_string()));
    }
    None
}

fn update_python_triple_quote(line: &str, state: &mut Option<&'static str>) -> bool {
    let starts_in_doc = state.is_some();
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut single_quote: Option<u8> = None;

    while i < bytes.len() {
        if let Some(delim) = *state {
            let db = delim.as_bytes();
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i..].starts_with(db) {
                *state = None;
                i += 3;
                continue;
            }
            i += 1;
            continue;
        }

        if let Some(q) = single_quote {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == q {
                single_quote = None;
            }
            i += 1;
            continue;
        }

        if bytes[i] == b'#' {
            break;
        }
        if bytes[i..].starts_with(b"\"\"\"") {
            *state = Some("\"\"\"");
            i += 3;
            continue;
        }
        if bytes[i..].starts_with(b"'''") {
            *state = Some("'''");
            i += 3;
            continue;
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            single_quote = Some(bytes[i]);
            i += 1;
            continue;
        }
        i += 1;
    }

    starts_in_doc
}

pub(super) fn extract_python_symbols(content: &str) -> Vec<CodeSymbol> {
    struct PyFrame {
        symbol_idx: usize,
        indent: usize,
        name: String,
        kind: SymbolKind,
        last_code_line: usize,
    }

    let mut symbols: Vec<CodeSymbol> = Vec::new();
    let mut stack: Vec<PyFrame> = Vec::new();
    let mut triple_quote: Option<&'static str> = None;

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let started_in_doc = update_python_triple_quote(raw_line, &mut triple_quote);
        let trimmed = raw_line.trim();
        let is_blank_or_comment = trimmed.is_empty() || trimmed.starts_with('#');

        if started_in_doc {
            for frame in &mut stack {
                frame.last_code_line = line_no;
            }
            continue;
        }

        if is_blank_or_comment {
            continue;
        }

        let indent = python_indent_width(raw_line);
        while let Some(top) = stack.last() {
            if indent <= top.indent {
                let finished = stack.pop().expect("checked non-empty");
                symbols[finished.symbol_idx].end_line = finished
                    .last_code_line
                    .max(symbols[finished.symbol_idx].start_line);
            } else {
                break;
            }
        }

        for frame in &mut stack {
            frame.last_code_line = line_no;
        }

        if let Some((raw_kind, name)) = parse_python_decl(trimmed) {
            let parent_class = stack
                .last()
                .filter(|f| f.kind == SymbolKind::Class)
                .map(|f| f.name.clone());
            let kind = if raw_kind == SymbolKind::Function && parent_class.is_some() {
                SymbolKind::Method
            } else {
                raw_kind
            };
            let sym_idx = symbols.len();
            symbols.push(CodeSymbol {
                name: name.clone(),
                kind,
                language: SymbolLanguage::Python,
                start_line: line_no,
                end_line: line_no,
                container: parent_class,
                signature: trimmed.to_string(),
            });
            stack.push(PyFrame {
                symbol_idx: sym_idx,
                indent,
                name,
                kind,
                last_code_line: line_no,
            });
        }
    }

    while let Some(finished) = stack.pop() {
        symbols[finished.symbol_idx].end_line = finished
            .last_code_line
            .max(symbols[finished.symbol_idx].start_line);
    }

    symbols
}
