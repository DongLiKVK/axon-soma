use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use http::{Request, Response, StatusCode};
use hyper::body::Incoming;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::DesktopError;
use crate::security::WINDOW_EVENT_MAX_BODY_BYTES;

use super::route_handlers::{error_response, json_response, read_body_with_limit};
use super::{DesktopBody, DesktopState};

pub(super) const UI_PREFS_FILE_NAME: &str = "desktop-ui-prefs.json";
const MAX_TERMINAL_HISTORY: usize = 40;
const MAX_TERMINAL_ENTRY_BYTES: usize = 512;
const MAX_EXTENSIONS: usize = 64;
const MAX_SETTINGS_KEYS_PER_EXT: usize = 16;
const MAX_SETTING_STRING_BYTES: usize = 320;
const MAX_IDENT_BYTES: usize = 64;
const FORBIDDEN_XSS_PATTERNS: &[&str] = &[
    "<script",
    "</script",
    "javascript:",
    "vbscript:",
    "data:text/html",
    "onerror=",
    "onload=",
    "onclick=",
    "<iframe",
    "<svg",
];

static PREFS_WRITE_LOCK: Mutex<()> = Mutex::new(());

// Desktop preferences also work when built without the embedded bridge.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum DefaultPermissionMode {
    PlanOnly,
    #[default]
    SafeAuto,
    AutoEdit,
    AskAll,
    FullAuto,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct UiPrefs {
    #[serde(default)]
    default_permission_mode: DefaultPermissionMode,
    #[serde(default)]
    pub(super) color_scheme: Option<String>,
    #[serde(default)]
    pub(super) terminal_history: Vec<String>,
    #[serde(default)]
    pub(super) extension_settings: BTreeMap<String, BTreeMap<String, Value>>,
}

#[derive(Debug, Serialize)]
struct UiPrefsResponse {
    default_permission_mode: DefaultPermissionMode,
    ok: bool,
    color_scheme: Option<String>,
    terminal_history: Vec<String>,
    extension_settings: BTreeMap<String, BTreeMap<String, Value>>,
}

impl From<UiPrefs> for UiPrefsResponse {
    fn from(prefs: UiPrefs) -> Self {
        Self {
            ok: true,
            default_permission_mode: prefs.default_permission_mode,
            color_scheme: prefs.color_scheme,
            terminal_history: prefs.terminal_history,
            extension_settings: prefs.extension_settings,
        }
    }
}

#[derive(Debug, Deserialize)]
struct UiPrefsPatch {
    default_permission_mode: Option<DefaultPermissionMode>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    color_scheme: Option<Option<String>>,
    #[serde(default)]
    terminal_history: Option<Vec<String>>,
    #[serde(default)]
    extension_settings: Option<BTreeMap<String, BTreeMap<String, Value>>>,
}

fn deserialize_double_option<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Some(Option::<String>::deserialize(deserializer)?))
}

fn read_prefs(path: &Path) -> Result<UiPrefs, DesktopError> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|err| DesktopError::Io(format!("failed to parse ui prefs: {err}"))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(UiPrefs::default()),
        Err(err) => Err(DesktopError::Io(format!("failed to read ui prefs: {err}"))),
    }
}

fn write_prefs_atomic(path: &Path, prefs: &UiPrefs) -> Result<(), DesktopError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| DesktopError::Io(format!("failed to create data dir: {err}")))?;
    }
    let payload = serde_json::to_vec_pretty(prefs)
        .map_err(|err| DesktopError::Io(format!("failed to serialize ui prefs: {err}")))?;
    let tmp_path = path.with_file_name(format!("{UI_PREFS_FILE_NAME}.tmp.{}", std::process::id()));
    fs::write(&tmp_path, &payload)
        .map_err(|err| DesktopError::Io(format!("failed to write ui prefs temp file: {err}")))?;
    if fs::rename(&tmp_path, path).is_err() {
        let _ = fs::remove_file(&tmp_path);
        fs::write(path, &payload)
            .map_err(|err| DesktopError::Io(format!("failed to write ui prefs: {err}")))?;
    }
    Ok(())
}

fn validate_color_scheme(scheme: Option<&str>) -> Result<(), DesktopError> {
    match scheme {
        None | Some("light") | Some("dark") => Ok(()),
        Some(other) => Err(DesktopError::InvalidRequest(format!(
            "invalid color_scheme: {other}"
        ))),
    }
}

fn validate_terminal_history(entries: Vec<String>) -> Result<Vec<String>, DesktopError> {
    if entries.len() > MAX_TERMINAL_HISTORY {
        return Err(DesktopError::InvalidRequest(format!(
            "terminal_history exceeds max length of {MAX_TERMINAL_HISTORY}"
        )));
    }
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.contains(['\r', '\n', '\0']) {
            return Err(DesktopError::InvalidRequest(
                "terminal_history entry must not contain CR, LF, or NUL".to_string(),
            ));
        }
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return Err(DesktopError::InvalidRequest(
                "terminal_history entry must not be empty".to_string(),
            ));
        }
        if trimmed.len() > MAX_TERMINAL_ENTRY_BYTES {
            return Err(DesktopError::InvalidRequest(format!(
                "terminal_history entry exceeds {MAX_TERMINAL_ENTRY_BYTES} bytes"
            )));
        }
        out.push(trimmed.to_string());
    }
    Ok(out)
}

fn validate_ext_id(ext_id: &str) -> Result<(), DesktopError> {
    if ext_id.is_empty() || ext_id.len() > MAX_IDENT_BYTES {
        return Err(DesktopError::InvalidRequest(
            "extension id must be 1..=64 ASCII bytes".to_string(),
        ));
    }
    if ext_id.contains("..") {
        return Err(DesktopError::InvalidRequest(
            "extension id must not contain '..'".to_string(),
        ));
    }
    if !ext_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(DesktopError::InvalidRequest(
            "extension id contains invalid characters".to_string(),
        ));
    }
    Ok(())
}

fn validate_setting_key(key: &str) -> Result<(), DesktopError> {
    if key.is_empty() || key.len() > MAX_IDENT_BYTES {
        return Err(DesktopError::InvalidRequest(
            "setting key must be 1..=64 ASCII bytes".to_string(),
        ));
    }
    if !key
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(DesktopError::InvalidRequest(
            "setting key contains invalid characters".to_string(),
        ));
    }
    Ok(())
}

fn validate_setting_value(val: &Value) -> Result<(), DesktopError> {
    match val {
        Value::Bool(_) => Ok(()),
        Value::String(s) => {
            if s.len() > MAX_SETTING_STRING_BYTES {
                return Err(DesktopError::InvalidRequest(format!(
                    "setting string exceeds {MAX_SETTING_STRING_BYTES} bytes"
                )));
            }
            if s.contains('\0') {
                return Err(DesktopError::InvalidRequest(
                    "setting string must not contain NUL".to_string(),
                ));
            }
            let lower = s.to_ascii_lowercase();
            if let Some(pat) = FORBIDDEN_XSS_PATTERNS.iter().find(|p| lower.contains(*p)) {
                return Err(DesktopError::InvalidRequest(format!(
                    "setting string contains forbidden pattern: {pat}"
                )));
            }
            Ok(())
        }
        _ => Err(DesktopError::InvalidRequest(
            "setting value must be a boolean or string".to_string(),
        )),
    }
}

fn merge_extension_settings(
    target: &mut BTreeMap<String, BTreeMap<String, Value>>,
    patch: BTreeMap<String, BTreeMap<String, Value>>,
) -> Result<(), DesktopError> {
    for (ext_id, kv_map) in patch {
        validate_ext_id(&ext_id)?;
        if kv_map.len() > MAX_SETTINGS_KEYS_PER_EXT {
            return Err(DesktopError::InvalidRequest(format!(
                "extension '{ext_id}' exceeds max of {MAX_SETTINGS_KEYS_PER_EXT} settings keys"
            )));
        }
        for (key, val) in &kv_map {
            validate_setting_key(key)?;
            validate_setting_value(val)?;
        }
        let entry = target.entry(ext_id).or_default();
        for (key, val) in kv_map {
            entry.insert(key, val);
        }
        if entry.len() > MAX_SETTINGS_KEYS_PER_EXT {
            return Err(DesktopError::InvalidRequest(format!(
                "extension settings exceed max of {MAX_SETTINGS_KEYS_PER_EXT} keys per extension"
            )));
        }
    }
    if target.len() > MAX_EXTENSIONS {
        return Err(DesktopError::InvalidRequest(format!(
            "extension_settings exceeds max of {MAX_EXTENSIONS} extensions"
        )));
    }
    Ok(())
}

fn apply_patch(prefs: &mut UiPrefs, patch: UiPrefsPatch) -> Result<(), DesktopError> {
    if let Some(mode) = patch.default_permission_mode {
        prefs.default_permission_mode = mode;
    }
    if let Some(color_scheme) = patch.color_scheme {
        validate_color_scheme(color_scheme.as_deref())?;
        prefs.color_scheme = color_scheme;
    }
    if let Some(history) = patch.terminal_history {
        prefs.terminal_history = validate_terminal_history(history)?;
    }
    if let Some(ext_patch) = patch.extension_settings {
        merge_extension_settings(&mut prefs.extension_settings, ext_patch)?;
    }
    Ok(())
}

pub(super) async fn handle_get_ui_prefs(state: Arc<DesktopState>) -> Response<DesktopBody> {
    let path = state.data_dir.join(UI_PREFS_FILE_NAME);
    match tokio::task::spawn_blocking(move || {
        let _guard = PREFS_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        read_prefs(&path)
    })
    .await
    {
        Ok(Ok(prefs)) => json_response(StatusCode::OK, &UiPrefsResponse::from(prefs)),
        Ok(Err(err)) => error_response(err),
        Err(_) => error_response(DesktopError::Io("ui prefs read task failed".to_string())),
    }
}

pub(super) async fn handle_post_ui_prefs(
    state: Arc<DesktopState>,
    req: Request<Incoming>,
) -> Response<DesktopBody> {
    let bytes = match read_body_with_limit(req.into_body(), WINDOW_EVENT_MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(err) => return error_response(err),
    };
    let patch: UiPrefsPatch = match serde_json::from_slice(&bytes) {
        Ok(val) => val,
        Err(err) => {
            return error_response(DesktopError::InvalidRequest(format!(
                "invalid ui prefs JSON body: {err}"
            )));
        }
    };
    let path = state.data_dir.join(UI_PREFS_FILE_NAME);
    match tokio::task::spawn_blocking(move || {
        let _guard = PREFS_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut prefs = read_prefs(&path)?;
        apply_patch(&mut prefs, patch)?;
        write_prefs_atomic(&path, &prefs)?;
        Ok::<_, DesktopError>(prefs)
    })
    .await
    {
        Ok(Ok(prefs)) => json_response(StatusCode::OK, &UiPrefsResponse::from(prefs)),
        Ok(Err(err)) => error_response(err),
        Err(_) => error_response(DesktopError::Io("ui prefs write task failed".to_string())),
    }
}
