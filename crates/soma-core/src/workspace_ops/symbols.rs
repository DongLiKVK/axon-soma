use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::SomaError;
use crate::text_match::{
    CodeSymbol, GitIgnoreStack, SymbolKind, detect_symbol_language, extract_symbols,
    format_symbol_outline, glob_matches, parse_symbol_kind,
};

use super::path_guard::{path_explicitly_targets_soma, resolve_safe_path};
use super::search::read_searchable_text;
use super::types::{DEFAULT_MAX_SYMBOLS, MAX_SEARCH_FILES, MAX_SYMBOLS_LIMIT, SKIP_DIRS};

fn collect_search_files(
    canon_root: &Path,
    dir: &Path,
    limit: usize,
    include_soma: bool,
    mut gitignore: Option<&mut GitIgnoreStack>,
    visited_dirs: &mut HashSet<PathBuf>,
    out: &mut Vec<String>,
) {
    if out.len() >= limit {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if out.len() >= limit {
            break;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let Ok(canon_entry) = fs::canonicalize(&path) else {
            continue;
        };
        if !canon_entry.starts_with(canon_root) {
            continue;
        }
        let is_dir = if meta.file_type().is_symlink() {
            canon_entry.is_dir()
        } else {
            meta.is_dir()
        };
        let Ok(rel_path) = path.strip_prefix(canon_root) else {
            continue;
        };
        let rel = rel_path.to_string_lossy().replace('\\', "/");
        if is_dir {
            if SKIP_DIRS.contains(&name)
                || (name == ".soma" && !include_soma)
                || !visited_dirs.insert(canon_entry.clone())
            {
                continue;
            }
            if let Some(ig) = gitignore.as_deref()
                && ig.is_ignored(&rel, true)
            {
                continue;
            }
            let saved_rules = gitignore.as_deref().map(GitIgnoreStack::rule_count);
            if let Some(ig) = gitignore.as_deref_mut() {
                ig.push_dir(canon_root, &path);
            }
            collect_search_files(
                canon_root,
                &canon_entry,
                limit,
                include_soma,
                gitignore.as_deref_mut(),
                visited_dirs,
                out,
            );
            if let (Some(ig), Some(saved)) = (gitignore.as_deref_mut(), saved_rules) {
                ig.truncate_rules(saved);
            }
        } else {
            if let Some(ig) = gitignore.as_deref()
                && ig.is_ignored(&rel, false)
            {
                continue;
            }
            out.push(rel);
        }
    }
}

pub(super) fn collect_symbols_in_path(
    root: &Path,
    rel: &str,
    query: Option<&str>,
    kind_filter: Option<SymbolKind>,
    include_glob: Option<&str>,
    exclude_glob: Option<&str>,
    respect_gitignore: bool,
    max_symbols: usize,
) -> Result<(Vec<(String, CodeSymbol)>, bool), SomaError> {
    let include_soma = path_explicitly_targets_soma(rel, include_glob);
    let target = resolve_safe_path(root, rel, false)?;
    let canon_root = fs::canonicalize(root).map_err(|e| SomaError::Io(e.to_string()))?;
    let files = gather_target_files(
        &canon_root,
        &target,
        respect_gitignore,
        include_glob,
        exclude_glob,
        include_soma,
    );

    let q_lower = query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let mut out = Vec::new();
    let mut truncated = false;

    for rel_file in files {
        if detect_symbol_language(&rel_file).is_none() {
            continue;
        }
        let full = canon_root.join(&rel_file);
        let Ok(canon_file) = fs::canonicalize(&full) else {
            continue;
        };
        if !canon_file.starts_with(&canon_root) {
            continue;
        }
        let Some(content) = read_searchable_text(&canon_file) else {
            continue;
        };
        for sym in extract_symbols(&rel_file, &content) {
            if let Some(expected_kind) = kind_filter
                && sym.kind != expected_kind
            {
                continue;
            }
            if let Some(ql) = &q_lower
                && !sym.name.to_ascii_lowercase().contains(ql)
                && !sym
                    .container
                    .as_deref()
                    .is_some_and(|c| c.to_ascii_lowercase().contains(ql))
            {
                continue;
            }
            if out.len() >= max_symbols {
                truncated = true;
                return Ok((out, truncated));
            }
            out.push((rel_file.clone(), sym));
        }
    }

    Ok((out, truncated))
}

pub(super) fn gather_target_files(
    canon_root: &Path,
    target: &Path,
    respect_gitignore: bool,
    include_glob: Option<&str>,
    exclude_glob: Option<&str>,
    include_soma: bool,
) -> Vec<String> {
    let mut files = Vec::new();
    if target.is_file() {
        let rel = target
            .strip_prefix(canon_root)
            .unwrap_or(target)
            .to_string_lossy()
            .replace('\\', "/");
        files.push(rel);
    } else if respect_gitignore {
        let mut gitignore = GitIgnoreStack::load_for_root(canon_root);
        if let Ok(rel_dir) = target.strip_prefix(canon_root) {
            let mut cur = canon_root.to_path_buf();
            for comp in rel_dir.components() {
                cur.push(comp);
                if cur != canon_root {
                    gitignore.push_dir(canon_root, &cur);
                }
            }
        }
        let mut visited = HashSet::new();
        visited.insert(target.to_path_buf());
        collect_search_files(
            canon_root,
            target,
            MAX_SEARCH_FILES,
            include_soma,
            Some(&mut gitignore),
            &mut visited,
            &mut files,
        );
    } else {
        let mut visited = HashSet::new();
        visited.insert(target.to_path_buf());
        collect_search_files(
            canon_root,
            target,
            MAX_SEARCH_FILES,
            include_soma,
            None,
            &mut visited,
            &mut files,
        );
    }

    files.retain(|rel_file| {
        if let Some(pat) = include_glob
            && !glob_matches(pat, rel_file)
        {
            return false;
        }
        if let Some(pat) = exclude_glob
            && glob_matches(pat, rel_file)
        {
            return false;
        }
        true
    });
    files.sort();
    files
}

pub(super) fn exec_list_symbols(root: &Path, args: &Value) -> Result<String, SomaError> {
    let rel = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let query = args.get("query").and_then(Value::as_str);
    let kind_filter = match args
        .get("kind")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(
            parse_symbol_kind(raw)
                .ok_or_else(|| SomaError::InvalidRequest(format!("unknown symbol kind '{raw}'")))?,
        ),
        None => None,
    };
    let include_glob = args
        .get("include_glob")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let exclude_glob = args
        .get("exclude_glob")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let respect_gitignore = args
        .get("respect_gitignore")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let max_symbols = args
        .get("max_symbols")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_MAX_SYMBOLS, |v| {
            (v as usize).clamp(1, MAX_SYMBOLS_LIMIT)
        });

    let (items, truncated) = collect_symbols_in_path(
        root,
        rel,
        query,
        kind_filter,
        include_glob,
        exclude_glob,
        respect_gitignore,
        max_symbols,
    )?;

    if items.is_empty() {
        return Ok("(no symbols)".to_string());
    }

    let mut grouped: BTreeMap<String, Vec<CodeSymbol>> = BTreeMap::new();
    for (file, sym) in items {
        grouped.entry(file).or_default().push(sym);
    }

    let mut sections = Vec::with_capacity(grouped.len());
    for (file, syms) in grouped {
        sections.push(format_symbol_outline(&file, &syms));
    }
    let mut out = sections.join("\n\n");
    if truncated {
        out.push_str(&format!(
            "\n... [truncated at max_symbols={max_symbols}; narrow path, query, kind, or include_glob]"
        ));
    }
    Ok(out)
}
