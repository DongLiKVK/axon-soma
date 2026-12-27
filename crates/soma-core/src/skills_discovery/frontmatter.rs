#[derive(Debug, Default)]
pub(super) struct FrontmatterMeta {
    pub(super) name: Option<String>,
    pub(super) description: Option<String>,
}

/// Zero-dependency YAML frontmatter parser handling `---\n...\n---` blocks with `name:` and
/// `description:` (single/double quotes, folded `>` / literal `|` blocks, and indented
/// multiline continuations).
pub(super) fn parse_frontmatter(raw: &str) -> (FrontmatterMeta, &str) {
    let (_, meta, body) = parse_frontmatter_with_presence(raw);
    (meta, body)
}

pub(super) fn parse_frontmatter_with_presence(raw: &str) -> (bool, FrontmatterMeta, &str) {
    let input = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut offset = 0usize;

    let Some((first_line, next_offset)) = next_line_with_offset(input, offset) else {
        return (false, FrontmatterMeta::default(), input);
    };
    if first_line.trim_end_matches('\r').trim() != "---" {
        return (false, FrontmatterMeta::default(), input);
    }
    offset = next_offset;

    let fm_start = offset;
    let mut fm_end = None;
    let mut body_start = input.len();

    while let Some((line, after_line)) = next_line_with_offset(input, offset) {
        let trimmed = line.trim_end_matches('\r').trim();
        if trimmed == "---" || trimmed == "..." {
            fm_end = Some(offset);
            body_start = after_line;
            break;
        }
        offset = after_line;
    }

    let Some(fm_end) = fm_end else {
        return (false, FrontmatterMeta::default(), input);
    };

    let fm_block = &input[fm_start..fm_end];
    let meta = parse_frontmatter_fields(fm_block);
    let body = input[body_start..].trim_start_matches(['\r', '\n']);
    (true, meta, body)
}

fn next_line_with_offset(s: &str, start: usize) -> Option<(&str, usize)> {
    if start >= s.len() {
        return None;
    }
    match s[start..].find('\n') {
        Some(rel_nl) => {
            let line = &s[start..start + rel_nl];
            Some((line, start + rel_nl + 1))
        }
        None => Some((&s[start..], s.len())),
    }
}

fn parse_frontmatter_fields(block: &str) -> FrontmatterMeta {
    let lines: Vec<&str> = block.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut meta = FrontmatterMeta::default();
    let mut idx = 0usize;

    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            idx += 1;
            continue;
        }

        // Ignore indented lines that don't belong to a recognized key.
        if line.starts_with(' ') || line.starts_with('\t') {
            idx += 1;
            continue;
        }

        let Some((raw_key, raw_val)) = line.split_once(':') else {
            idx += 1;
            continue;
        };
        let key = raw_key.trim();
        let val = raw_val.trim();
        idx += 1;

        let parsed_value = if is_block_scalar_indicator(val) {
            let folded = val.starts_with('>');
            let mut block_lines = Vec::new();
            while idx < lines.len() {
                let next = lines[idx];
                if next.trim().is_empty() {
                    block_lines.push("");
                    idx += 1;
                } else if next.starts_with(' ') || next.starts_with('\t') {
                    block_lines.push(next);
                    idx += 1;
                } else {
                    break;
                }
            }
            join_block_scalar(&block_lines, folded)
        } else {
            let mut parts = Vec::new();
            if !val.is_empty() {
                parts.push(unquote_yaml_scalar(val));
            }
            while idx < lines.len() {
                let next = lines[idx];
                if next.starts_with(' ') || next.starts_with('\t') {
                    let cont = next.trim();
                    if !cont.is_empty() && !cont.starts_with('#') {
                        parts.push(unquote_yaml_scalar(cont));
                    }
                    idx += 1;
                } else {
                    break;
                }
            }
            parts.join(" ")
        };

        match key {
            "name" => meta.name = Some(parsed_value),
            "description" => meta.description = Some(parsed_value),
            _ => {}
        }
    }

    meta
}

fn is_block_scalar_indicator(val: &str) -> bool {
    matches!(val, ">" | ">-" | ">+" | "|" | "|-" | "|+")
}

fn join_block_scalar(lines: &[&str], folded: bool) -> String {
    let min_indent = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start_matches([' ', '\t']).len())
        .min()
        .unwrap_or(0);

    let stripped: Vec<&str> = lines
        .iter()
        .map(|l| {
            if l.trim().is_empty() {
                ""
            } else {
                &l[min_indent.min(l.len())..]
            }
        })
        .collect();

    if !folded {
        return stripped.join("\n").trim().to_string();
    }

    let mut out = String::new();
    let mut prev_was_blank = false;
    for line in stripped {
        if line.is_empty() {
            if !out.is_empty() {
                prev_was_blank = true;
            }
            continue;
        }
        if !out.is_empty() {
            if prev_was_blank {
                out.push('\n');
            } else {
                out.push(' ');
            }
        }
        out.push_str(line.trim());
        prev_was_blank = false;
    }
    out
}

fn unquote_yaml_scalar(val: &str) -> String {
    if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
        let inner = &val[1..val.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        out
    } else if val.len() >= 2 && val.starts_with('\'') && val.ends_with('\'') {
        val[1..val.len() - 1].replace("''", "'")
    } else {
        val.to_string()
    }
}
