//! Crash diagnostics persistence, env redaction, and bounded log rotation for the Tauri shell.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Default maximum number of retained `crash-*.log` files.
pub const MAX_RETAINED_CRASH_LOGS: usize = 10;

const SENSITIVE_KEY_TOKENS: &[&str] = &[
    "KEY",
    "TOKEN",
    "SECRET",
    "PASS",
    "AUTH",
    "CREDENTIAL",
    "COOKIE",
];

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

fn logs_dir_for(data_dir: &Path) -> PathBuf {
    data_dir.join("logs")
}

/// Returns `true` when an environment variable name is considered secret/sensitive.
#[must_use]
pub fn is_sensitive_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    SENSITIVE_KEY_TOKENS.iter().any(|tok| upper.contains(tok))
}

/// Sanitizes an environment snapshot, dropping values for sensitive keys while counting them.
#[must_use]
pub fn sanitize_env_snapshot<I, K, V>(iter: I) -> (Vec<(String, String)>, usize)
where
    I: IntoIterator<Item = (K, V)>,
    K: Into<String>,
    V: Into<String>,
{
    let mut safe_entries = Vec::new();
    let mut redacted_count = 0usize;
    for (k, v) in iter {
        let key = k.into();
        if is_sensitive_env_key(&key) {
            redacted_count = redacted_count.saturating_add(1);
            continue;
        }
        let val = v.into();
        // Keep only non-sensitive metadata keys short to prevent accidental payload dumps.
        let upper = key.to_ascii_uppercase();
        if matches!(
            upper.as_str(),
            "OS" | "PROCESSOR_ARCHITECTURE" | "NUMBER_OF_PROCESSORS" | "LANG" | "TERM"
        ) {
            safe_entries.push((key, val));
        }
    }
    safe_entries.sort_by(|a, b| a.0.cmp(&b.0));
    (safe_entries, redacted_count)
}

/// Lists crash log files sorted oldest -> newest by filename.
#[must_use]
fn list_crash_logs(logs_dir: &Path) -> Vec<PathBuf> {
    let Ok(read_dir) = fs::read_dir(logs_dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = read_dir
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with("crash-") && name.ends_with(".log"))
        })
        .collect();
    files.sort();
    files
}

/// Removes the oldest `crash-*.log` files so at most `keep_max` remain.
pub fn rotate_crash_logs(logs_dir: &Path, keep_max: usize) -> usize {
    let files = list_crash_logs(logs_dir);
    if files.len() <= keep_max {
        return 0;
    }
    let remove_count = files.len() - keep_max;
    let mut removed = 0usize;
    for path in files.into_iter().take(remove_count) {
        if fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Returns the most recent crash log path inside `<data_dir>/logs`, if any exists.
#[must_use]
pub fn latest_crash_log(data_dir: &Path) -> Option<PathBuf> {
    list_crash_logs(&logs_dir_for(data_dir)).pop()
}

/// Formats and writes a sanitized crash report, rotating old logs to `MAX_RETAINED_CRASH_LOGS`.
pub fn write_crash_report(
    data_dir: &Path,
    message: &str,
    location: Option<&str>,
    thread_name: &str,
) -> std::io::Result<PathBuf> {
    let logs_dir = logs_dir_for(data_dir);
    fs::create_dir_all(&logs_dir)?;

    let ts = now_ms();
    let mut path = logs_dir.join(format!("crash-{ts}.log"));
    let mut seq = 0u32;
    while path.exists() {
        seq = seq.saturating_add(1);
        path = logs_dir.join(format!("crash-{ts}-{seq}.log"));
    }

    let (safe_env, redacted_count) = sanitize_env_snapshot(std::env::vars());
    let mut body = String::new();
    body.push_str(&format!("timestamp_ms: {ts}\n"));
    body.push_str(&format!("thread: {thread_name}\n"));
    body.push_str(&format!("location: {}\n", location.unwrap_or("unknown")));
    body.push_str(&format!("message: {message}\n"));
    body.push_str(&format!("redacted_env_keys: {redacted_count}\n"));
    for (k, v) in safe_env {
        body.push_str(&format!("env.{k}: {v}\n"));
    }

    fs::write(&path, body)?;
    let _ = rotate_crash_logs(&logs_dir, MAX_RETAINED_CRASH_LOGS);
    Ok(path)
}

/// Installs a panic hook that persists a sanitized crash report before chaining to the prior hook.
pub fn install_panic_hook(data_dir: PathBuf) {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic payload".to_string()
        };
        let location = info
            .location()
            .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()));
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("unnamed");
        let _ = write_crash_report(&data_dir, &message, location.as_deref(), thread_name);
        prev(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_env_redacts_sensitive_keys_and_keeps_safe_metadata() {
        let input = vec![
            ("OPENAI_API_KEY", "dummy-openai-value"),
            ("AUTH_TOKEN", "dummy-token"),
            ("MY_SECRET_VAL", "dummy-secret"),
            ("DB_PASSWORD", "dummy-pass"),
            ("SESSION_COOKIE", "dummy-cookie"),
            ("USER_CREDENTIAL", "dummy-cred"),
            ("LANG", "en_US.UTF-8"),
            ("OS", "Windows_NT"),
            ("UNLISTED_VAR", "ignore-me"),
        ];
        let (safe, redacted) = sanitize_env_snapshot(input);
        assert_eq!(redacted, 6);
        assert_eq!(
            safe,
            vec![
                ("LANG".to_string(), "en_US.UTF-8".to_string()),
                ("OS".to_string(), "Windows_NT".to_string()),
            ]
        );
    }

    #[test]
    fn write_rotate_and_lookup_crash_logs() {
        let tmp = std::env::temp_dir().join(format!("soma-tauri-diag-{}", now_ms()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).expect("create temp dir");

        let mut last = None;
        for i in 0..13 {
            let logs = logs_dir_for(&tmp);
            fs::create_dir_all(&logs).expect("logs");
            let file = logs.join(format!("crash-{:05}.log", i));
            fs::write(&file, format!("msg {i}")).expect("write");
            last = Some(file);
        }
        let removed = rotate_crash_logs(&logs_dir_for(&tmp), MAX_RETAINED_CRASH_LOGS);
        assert_eq!(removed, 3);
        assert_eq!(list_crash_logs(&logs_dir_for(&tmp)).len(), 10);
        assert_eq!(latest_crash_log(&tmp), last);

        let written =
            write_crash_report(&tmp, "boom", Some("main.rs:10:1"), "main").expect("write");
        assert!(written.exists());
        let text = fs::read_to_string(&written).expect("read");
        assert!(text.contains("message: boom"));
        assert!(text.contains("redacted_env_keys:"));
        assert_eq!(list_crash_logs(&logs_dir_for(&tmp)).len(), 10);
        let _ = fs::remove_dir_all(&tmp);
    }
}
