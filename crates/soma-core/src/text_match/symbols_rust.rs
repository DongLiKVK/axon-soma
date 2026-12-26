//! Lightweight pure-Rust symbol extractor for Rust source files.

use super::symbols::{
    CodeSymbol, OpenBlock, PendingDecl, SymbolKind, SymbolLanguage, count_braces,
    is_ident_continue, skip_balanced_group, take_ident,
};

fn strip_rust_lines(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut block_comment_depth = 0usize;
    let mut in_string = false;
    let mut raw_hashes: Option<usize> = None;

    for raw_line in content.lines() {
        let chars: Vec<char> = raw_line.chars().collect();
        let mut i = 0usize;
        let mut cleaned = String::with_capacity(raw_line.len());

        while i < chars.len() {
            if block_comment_depth > 0 {
                if chars[i] == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
                    block_comment_depth += 1;
                    i += 2;
                } else if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '/' {
                    block_comment_depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }

            if let Some(hashes) = raw_hashes {
                if chars[i] == '"' {
                    let mut count = 0usize;
                    while count < hashes
                        && i + 1 + count < chars.len()
                        && chars[i + 1 + count] == '#'
                    {
                        count += 1;
                    }
                    if count == hashes {
                        raw_hashes = None;
                        i += 1 + hashes;
                        cleaned.push(' ');
                        continue;
                    }
                }
                i += 1;
                continue;
            }

            if in_string {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 2;
                } else if chars[i] == '"' {
                    in_string = false;
                    cleaned.push(' ');
                    i += 1;
                } else {
                    i += 1;
                }
                continue;
            }

            // Line comment.
            if chars[i] == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
                break;
            }
            // Block comment.
            if chars[i] == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
                block_comment_depth = 1;
                i += 2;
                continue;
            }
            // Raw string literal r"..." / r#"..."# / br#"..."#.
            if chars[i] == 'r'
                && (i == 0 || !is_ident_continue(chars[i - 1]) || chars[i - 1] == 'b')
            {
                let mut j = i + 1;
                while j < chars.len() && chars[j] == '#' {
                    j += 1;
                }
                if j < chars.len() && chars[j] == '"' {
                    let prev_ok = i == 0
                        || !is_ident_continue(chars[i - 1])
                        || (chars[i - 1] == 'b' && (i < 2 || !is_ident_continue(chars[i - 2])));
                    if prev_ok {
                        raw_hashes = Some(j - i - 1);
                        i = j + 1;
                        cleaned.push(' ');
                        continue;
                    }
                }
            }
            // Normal string literal.
            if chars[i] == '"' {
                in_string = true;
                cleaned.push(' ');
                i += 1;
                continue;
            }
            // Char literal (avoid confusing Rust lifetimes like `'a` or `'static`).
            if chars[i] == '\'' {
                if i + 2 < chars.len() && chars[i + 1] == '\\' {
                    if i + 3 < chars.len() && chars[i + 3] == '\'' {
                        cleaned.push(' ');
                        i += 4;
                        continue;
                    }
                    // Handles escaped hex/unicode like '\x27' or '\u{27}' on same line.
                    let mut j = i + 2;
                    while j < chars.len() && j <= i + 10 && chars[j] != '\'' {
                        j += 1;
                    }
                    if j < chars.len() && chars[j] == '\'' {
                        cleaned.push(' ');
                        i = j + 1;
                        continue;
                    }
                } else if i + 2 < chars.len() && chars[i + 2] == '\'' {
                    cleaned.push(' ');
                    i += 3;
                    continue;
                }
            }

            cleaned.push(chars[i]);
            i += 1;
        }

        out.push(cleaned);
    }

    out
}

pub(super) fn strip_rust_modifiers(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("pub") {
            let after_boundary = rest.chars().next();
            if after_boundary.is_none_or(|c| !is_ident_continue(c)) {
                let rest = rest.trim_start();
                if let Some(after_paren) = skip_balanced_group(rest, '(', ')') {
                    s = after_paren;
                    continue;
                }
                s = rest;
                continue;
            }
        }
        let mut matched = false;
        for kw in ["default", "async", "const", "unsafe"] {
            if let Some(rest) = s.strip_prefix(kw)
                && rest.chars().next().is_some_and(char::is_whitespace)
            {
                s = rest;
                matched = true;
                break;
            }
        }
        if matched {
            continue;
        }
        if let Some(rest) = s.strip_prefix("extern")
            && rest.chars().next().is_some_and(char::is_whitespace)
        {
            let rest = rest.trim_start();
            // After stripping strings, ABI like `"C"` may already be whitespace-collapsed.
            if let Some(after_quote) = rest.strip_prefix('"')
                && let Some(end_q) = after_quote.find('"')
            {
                s = &after_quote[end_q + 1..];
                continue;
            }
            s = rest;
            continue;
        }
        break;
    }
    s.trim_start()
}

fn normalize_rust_impl_name(after_impl: &str) -> String {
    let mut s = after_impl.trim_start();
    if let Some(rest) = skip_balanced_group(s, '<', '>') {
        s = rest.trim_start();
    }
    let head = s
        .split('{')
        .next()
        .unwrap_or(s)
        .split(" where ")
        .next()
        .unwrap_or(s)
        .trim();
    // Strip trailing `where` token at line end.
    let head = head.strip_suffix("where").unwrap_or(head).trim();
    // Remove generic argument groups `<...>` while keeping `Trait for Type`.
    let mut out = String::with_capacity(head.len());
    let mut angle_depth = 0usize;
    for ch in head.chars() {
        match ch {
            '<' => angle_depth += 1,
            '>' => angle_depth = angle_depth.saturating_sub(1),
            _ if angle_depth == 0 => out.push(ch),
            _ => {}
        }
    }
    let collapsed = out.split_whitespace().collect::<Vec<_>>().join(" ");
    let collapsed = collapsed.trim().to_string();
    if collapsed.is_empty() {
        "impl".to_string()
    } else {
        collapsed
    }
}

pub(super) fn parse_rust_decl(
    cleaned_line: &str,
    in_impl_or_trait: bool,
) -> Option<(SymbolKind, String)> {
    let trimmed = cleaned_line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("use ") {
        return None;
    }
    let s = strip_rust_modifiers(trimmed);

    if let Some(rest) = s.strip_prefix("fn ") {
        let (name, _) = take_ident(rest.trim_start())?;
        let kind = if in_impl_or_trait {
            SymbolKind::Method
        } else {
            SymbolKind::Function
        };
        return Some((kind, name.to_string()));
    }
    if let Some(rest) = s.strip_prefix("struct ") {
        let (name, _) = take_ident(rest.trim_start())?;
        return Some((SymbolKind::Struct, name.to_string()));
    }
    if let Some(rest) = s.strip_prefix("enum ") {
        let (name, _) = take_ident(rest.trim_start())?;
        return Some((SymbolKind::Enum, name.to_string()));
    }
    if let Some(rest) = s.strip_prefix("trait ") {
        let (name, _) = take_ident(rest.trim_start())?;
        return Some((SymbolKind::Trait, name.to_string()));
    }
    if let Some(rest) = s.strip_prefix("mod ") {
        let (name, _) = take_ident(rest.trim_start())?;
        return Some((SymbolKind::Module, name.to_string()));
    }
    if let Some(rest) = s.strip_prefix("impl")
        && rest
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() || c == '<')
    {
        let name = normalize_rust_impl_name(rest);
        return Some((SymbolKind::Impl, name));
    }
    None
}

pub(super) fn extract_rust_symbols(content: &str) -> Vec<CodeSymbol> {
    let raw_lines: Vec<&str> = content.lines().collect();
    let cleaned_lines = strip_rust_lines(content);
    let mut symbols: Vec<CodeSymbol> = Vec::new();
    let mut brace_depth = 0usize;
    let mut blocks: Vec<OpenBlock> = Vec::new();
    let mut pending: Option<PendingDecl> = None;

    for (idx, cleaned) in cleaned_lines.iter().enumerate() {
        let line_no = idx + 1;
        let raw_trimmed = raw_lines.get(idx).copied().unwrap_or("").trim();
        let code_trimmed = cleaned.trim();

        let container_frame = blocks.last();
        let in_impl_or_trait =
            container_frame.is_some_and(|b| matches!(b.kind, SymbolKind::Impl | SymbolKind::Trait));
        let container_name = container_frame.map(|b| b.name.clone());

        let (opens, closes) = count_braces(cleaned);

        // Allow declarations only when not inside a function/method body.
        let in_fn_body = blocks
            .iter()
            .any(|b| matches!(b.kind, SymbolKind::Function | SymbolKind::Method));

        if pending.is_none()
            && !in_fn_body
            && let Some((kind, name)) = parse_rust_decl(cleaned, in_impl_or_trait)
        {
            let sym_idx = symbols.len();
            symbols.push(CodeSymbol {
                name: name.clone(),
                kind,
                language: SymbolLanguage::Rust,
                start_line: line_no,
                end_line: line_no,
                container: container_name,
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
            } else if code_trimmed.ends_with(';') {
                symbols[p.symbol_idx].end_line = line_no;
            } else {
                pending = Some(p);
            }
        }

        // Update brace depth and close any finished blocks.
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
