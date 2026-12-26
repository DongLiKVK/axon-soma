//! Lightweight pure-Rust symbol extractor for TypeScript and JavaScript source files.

use super::symbols::{
    CodeSymbol, OpenBlock, PendingDecl, SymbolKind, SymbolLanguage, count_braces,
    skip_balanced_group, take_ident,
};

fn strip_ts_js_lines(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_block_comment = false;
    let mut quote: Option<char> = None;
    let mut in_template = false;
    let mut template_expr_depths: Vec<usize> = Vec::new();

    for raw_line in content.lines() {
        let chars: Vec<char> = raw_line.chars().collect();
        let mut i = 0usize;
        let mut cleaned = String::with_capacity(raw_line.len());

        while i < chars.len() {
            if in_block_comment {
                if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '/' {
                    in_block_comment = false;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }

            if let Some(q) = quote {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 2;
                } else if chars[i] == q {
                    quote = None;
                    cleaned.push(' ');
                    i += 1;
                } else {
                    i += 1;
                }
                continue;
            }

            if in_template {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 2;
                } else if chars[i] == '`' {
                    in_template = false;
                    cleaned.push(' ');
                    i += 1;
                } else if chars[i] == '$' && i + 1 < chars.len() && chars[i + 1] == '{' {
                    in_template = false;
                    template_expr_depths.push(1);
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }

            if !template_expr_depths.is_empty() {
                if chars[i] == '{' {
                    if let Some(d) = template_expr_depths.last_mut() {
                        *d += 1;
                    }
                } else if chars[i] == '}'
                    && let Some(d) = template_expr_depths.last_mut()
                {
                    *d -= 1;
                    if *d == 0 {
                        template_expr_depths.pop();
                        in_template = true;
                        i += 1;
                        continue;
                    }
                }
            }

            if chars[i] == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
                break;
            }
            if chars[i] == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
                in_block_comment = true;
                i += 2;
                continue;
            }
            if chars[i] == '"' || chars[i] == '\'' {
                quote = Some(chars[i]);
                cleaned.push(' ');
                i += 1;
                continue;
            }
            if chars[i] == '`' {
                in_template = true;
                cleaned.push(' ');
                i += 1;
                continue;
            }

            cleaned.push(chars[i]);
            i += 1;
        }

        out.push(cleaned);
    }

    out
}

fn strip_ts_modifiers(mut s: &str, allow_class_member: bool) -> &str {
    let base_kws = [
        "export",
        "default",
        "declare",
        "abstract",
        "async",
        "public",
        "private",
        "protected",
        "readonly",
        "override",
        "static",
    ];
    loop {
        s = s.trim_start();
        let mut matched = false;
        for kw in base_kws {
            if !allow_class_member
                && matches!(
                    kw,
                    "public" | "private" | "protected" | "readonly" | "override" | "static"
                )
            {
                continue;
            }
            if let Some(rest) = s.strip_prefix(kw)
                && rest.chars().next().is_some_and(char::is_whitespace)
            {
                s = rest;
                matched = true;
                break;
            }
        }
        if !matched {
            break;
        }
    }
    s.trim_start()
}

pub(super) fn parse_ts_js_decl(
    cleaned_line: &str,
    class_container: Option<&str>,
) -> Option<(SymbolKind, String)> {
    let trimmed = cleaned_line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with("import ") {
        return None;
    }

    if let Some(owner) = class_container {
        let mut s = strip_ts_modifiers(trimmed, true);
        if let Some(rest) = s.strip_prefix("get ") {
            s = rest.trim_start();
        } else if let Some(rest) = s.strip_prefix("set ") {
            s = rest.trim_start();
        }
        let s = s.strip_prefix('*').map_or(s, str::trim_start);
        if let Some((name, after_name)) = take_ident(s) {
            let blocked = [
                "if", "for", "while", "switch", "catch", "return", "new", "else", "do", "try",
                "super", "throw", "typeof", "await", "delete",
            ];
            let after_trim = after_name.trim_start();
            let after_generic =
                skip_balanced_group(after_trim, '<', '>').map_or(after_trim, str::trim_start);
            if !blocked.contains(&name) && after_generic.starts_with('(') {
                let _ = owner;
                return Some((SymbolKind::Method, name.to_string()));
            }
        }
        return None;
    }

    let is_exported = trimmed.starts_with("export ");
    let is_default_export = trimmed.starts_with("export default ");
    let s = strip_ts_modifiers(trimmed, false);

    if let Some(rest) = s.strip_prefix("function")
        && rest
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() || c == '*')
    {
        let rest = rest.trim_start();
        let rest = rest.strip_prefix('*').map_or(rest, str::trim_start);
        let name = take_ident(rest)
            .map(|(n, _)| n.to_string())
            .unwrap_or_else(|| "default".to_string());
        return Some((SymbolKind::Function, name));
    }

    if let Some(rest) = s.strip_prefix("class ") {
        let name = take_ident(rest.trim_start())
            .map(|(n, _)| n.to_string())
            .unwrap_or_else(|| "default".to_string());
        return Some((SymbolKind::Class, name));
    }

    if let Some(rest) = s.strip_prefix("interface ") {
        let (name, _) = take_ident(rest.trim_start())?;
        return Some((SymbolKind::Interface, name.to_string()));
    }

    if let Some(rest) = s.strip_prefix("type ") {
        let (name, after) = take_ident(rest.trim_start())?;
        let after_trim = after.trim_start();
        if after_trim.starts_with('=') || after_trim.starts_with('<') {
            return Some((SymbolKind::TypeAlias, name.to_string()));
        }
    }

    if is_exported {
        for kw in ["const ", "let ", "var "] {
            if let Some(rest) = s.strip_prefix(kw) {
                let (name, _) = take_ident(rest.trim_start())?;
                return Some((SymbolKind::Export, name.to_string()));
            }
        }
        if is_default_export {
            let expr = trimmed.trim_start_matches("export default ").trim();
            if !expr.is_empty() {
                let name = take_ident(expr)
                    .map(|(n, _)| n.to_string())
                    .unwrap_or_else(|| "default".to_string());
                return Some((SymbolKind::Export, name));
            }
        }
    }

    None
}

pub(super) fn extract_ts_js_symbols(language: SymbolLanguage, content: &str) -> Vec<CodeSymbol> {
    let raw_lines: Vec<&str> = content.lines().collect();
    let cleaned_lines = strip_ts_js_lines(content);
    let mut symbols: Vec<CodeSymbol> = Vec::new();
    let mut brace_depth = 0usize;
    let mut blocks: Vec<OpenBlock> = Vec::new();
    let mut pending: Option<PendingDecl> = None;

    for (idx, cleaned) in cleaned_lines.iter().enumerate() {
        let line_no = idx + 1;
        let raw_trimmed = raw_lines.get(idx).copied().unwrap_or("").trim();
        let code_trimmed = cleaned.trim();

        let top_block = blocks.last();
        let in_fn_or_method = blocks
            .iter()
            .any(|b| matches!(b.kind, SymbolKind::Function | SymbolKind::Method));
        let class_owner = top_block
            .filter(|b| b.kind == SymbolKind::Class && brace_depth == b.open_depth)
            .map(|b| b.name.clone());

        let (opens, closes) = count_braces(cleaned);

        if pending.is_none()
            && !in_fn_or_method
            && (brace_depth == 0 || class_owner.is_some())
            && let Some((kind, name)) = parse_ts_js_decl(cleaned, class_owner.as_deref())
        {
            let sym_idx = symbols.len();
            symbols.push(CodeSymbol {
                name: name.clone(),
                kind,
                language,
                start_line: line_no,
                end_line: line_no,
                container: if kind == SymbolKind::Method {
                    class_owner
                } else {
                    None
                },
                signature: raw_trimmed.to_string(),
            });
            pending = Some(PendingDecl {
                symbol_idx: sym_idx,
                name,
                kind,
                awaiting_body: true,
            });
        }

        if let Some(p) = pending.take()
            && p.awaiting_body
        {
            if opens > 0 {
                if opens > closes {
                    blocks.push(OpenBlock {
                        symbol_idx: p.symbol_idx,
                        name: p.name,
                        kind: p.kind,
                        open_depth: brace_depth + 1,
                    });
                } else {
                    symbols[p.symbol_idx].end_line = line_no;
                }
            } else if code_trimmed.ends_with(';')
                || (matches!(p.kind, SymbolKind::TypeAlias | SymbolKind::Export)
                    && !code_trimmed.ends_with('='))
            {
                symbols[p.symbol_idx].end_line = line_no;
            } else {
                pending = Some(p);
            }
        }

        let mut cur_depth = brace_depth;
        for ch in cleaned.chars() {
            if ch == '{' {
                cur_depth += 1;
            } else if ch == '}' {
                if let Some(finished) = blocks.pop_if(|top| cur_depth == top.open_depth) {
                    symbols[finished.symbol_idx].end_line = line_no;
                }
                cur_depth = cur_depth.saturating_sub(1);
            }
        }
        brace_depth = cur_depth;
    }

    let last_line = raw_lines.len().max(1);
    for open in blocks {
        symbols[open.symbol_idx].end_line = last_line;
    }
    if let Some(p) = pending {
        symbols[p.symbol_idx].end_line = symbols[p.symbol_idx].start_line;
    }

    symbols
}
