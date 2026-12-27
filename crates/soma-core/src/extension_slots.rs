//! Extension Contract v1.1 declarative data-only UI slots (`ui.slots.v1`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::{ExtensionHealth, SomaError};

/// Capability string for declarative data-only UI slots (Contract v1.1).
pub const CAPABILITY_UI_SLOTS_V1: &str = "ui.slots.v1";

/// Maximum declarative UI slots allowed in a single extension manifest.
pub const MAX_UI_SLOTS_PER_EXTENSION: usize = 12;

/// Maximum key-value rows allowed in a `companion.card` slot.
pub const MAX_CARD_ITEMS: usize = 8;

/// Maximum configurable fields allowed in a `settings.section` slot.
pub const MAX_SETTINGS_FIELDS: usize = 16;

/// Maximum byte length for short UI labels, titles, badges, and option strings.
pub const MAX_LABEL_BYTES: usize = 120;

/// Maximum byte length for descriptions, card values, and setting default values.
pub const MAX_DESC_BYTES: usize = 320;

/// Maximum byte length for a `composer.action` template string.
pub const MAX_TEMPLATE_BYTES: usize = 1024;

const RESERVED_SLOT_IDS: &[&str] = &["core", "system", "soma", "internal", ".."];

const FORBIDDEN_INJECTION_PATTERNS: &[&str] = &[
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

/// Approved declarative mounting point for a Contract v1.1 UI slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UiSlotTarget {
    #[serde(rename = "composer.action")]
    ComposerAction,
    #[serde(rename = "companion.card")]
    CompanionCard,
    #[serde(rename = "settings.section")]
    SettingsSection,
}

/// Read-only key-value row rendered inside a `companion.card` slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiSlotKeyValue {
    pub label: String,
    pub value: String,
}

/// Supported control kind inside a `settings.section` slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiSlotFieldKind {
    Text,
    Toggle,
    Select,
}

/// Declarative setting field persisted by the host UI under `localStorage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiSlotSettingField {
    pub key: String,
    pub label: String,
    pub kind: UiSlotFieldKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
}

/// Declarative UI slot contribution declared inside `soma-extension.json`.
///
/// Additive-only contract: unknown fields from future versions are silently ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionUiSlotV1 {
    pub id: String,
    pub target: UiSlotTarget,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default)]
    pub order: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composer_template: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slash_command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<UiSlotKeyValue>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<UiSlotSettingField>,
}

/// Public active UI slot view projected in `GET /v1/extensions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveUiSlotView {
    pub extension_id: String,
    pub extension_name: String,
    pub slot: ExtensionUiSlotV1,
}

fn degrade(msg: impl Into<String>) -> (ExtensionHealth, String) {
    (ExtensionHealth::Degraded, msg.into())
}

fn is_safe_ident(raw: &str, max_len: usize) -> bool {
    !raw.is_empty()
        && raw.len() <= max_len
        && !raw.contains("..")
        && raw
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn check_safe_text(
    field: &str,
    value: &str,
    max_bytes: usize,
    require_non_empty: bool,
) -> Result<(), (ExtensionHealth, String)> {
    if require_non_empty && value.trim().is_empty() {
        return Err(degrade(format!(
            "ui_slot field '{field}' must not be empty"
        )));
    }
    if value.len() > max_bytes {
        return Err(degrade(format!(
            "ui_slot field '{field}' is {} bytes (limit: {max_bytes})",
            value.len()
        )));
    }
    if value.contains('\0') {
        return Err(degrade(format!(
            "ui_slot field '{field}' must not contain NUL bytes"
        )));
    }
    let lower = value.to_ascii_lowercase();
    for pattern in FORBIDDEN_INJECTION_PATTERNS {
        if lower.contains(pattern) {
            return Err(degrade(format!(
                "ui_slot field '{field}' contains forbidden markup or script pattern '{pattern}'"
            )));
        }
    }
    Ok(())
}

/// Validates declared UI slots for safety, bounds, uniqueness, and schema compliance.
pub fn validate_ui_slots(slots: &[ExtensionUiSlotV1]) -> Result<(), (ExtensionHealth, String)> {
    if slots.len() > MAX_UI_SLOTS_PER_EXTENSION {
        return Err(degrade(format!(
            "extension declares {} ui_slots (limit: {MAX_UI_SLOTS_PER_EXTENSION})",
            slots.len()
        )));
    }

    let mut seen_ids = BTreeSet::new();
    for (idx, slot) in slots.iter().enumerate() {
        let id = slot.id.trim();
        if RESERVED_SLOT_IDS.contains(&id) || id.contains("..") || !is_safe_ident(id, 64) {
            return Err(degrade(format!(
                "ui_slot #{idx} has invalid or reserved id '{}'",
                slot.id
            )));
        }
        if !seen_ids.insert(id.to_string()) {
            return Err(degrade(format!("duplicate ui_slot id '{id}' in manifest")));
        }
        check_safe_text(&format!("{id}.title"), &slot.title, MAX_LABEL_BYTES, true)?;
        check_safe_text(
            &format!("{id}.description"),
            &slot.description,
            MAX_DESC_BYTES,
            false,
        )?;
        if let Some(badge) = &slot.badge {
            check_safe_text(&format!("{id}.badge"), badge, MAX_LABEL_BYTES, true)?;
        }
        if let Some(tpl) = &slot.composer_template {
            check_safe_text(
                &format!("{id}.composer_template"),
                tpl,
                MAX_TEMPLATE_BYTES,
                true,
            )?;
        }
        if let Some(cmd) = &slot.slash_command {
            check_safe_text(&format!("{id}.slash_command"), cmd, 64, true)?;
            let valid_slash = cmd
                .strip_prefix('/')
                .is_some_and(|rest| is_safe_ident(rest, 63));
            if !valid_slash {
                return Err(degrade(format!(
                    "ui_slot '{id}' slash_command '{cmd}' must match '/[a-z0-9-_]+'"
                )));
            }
        }
        if slot.items.len() > MAX_CARD_ITEMS {
            return Err(degrade(format!(
                "ui_slot '{id}' declares {} items (limit: {MAX_CARD_ITEMS})",
                slot.items.len()
            )));
        }
        for (i, item) in slot.items.iter().enumerate() {
            check_safe_text(
                &format!("{id}.items[{i}].label"),
                &item.label,
                MAX_LABEL_BYTES,
                true,
            )?;
            check_safe_text(
                &format!("{id}.items[{i}].value"),
                &item.value,
                MAX_DESC_BYTES,
                false,
            )?;
        }
        if slot.fields.len() > MAX_SETTINGS_FIELDS {
            return Err(degrade(format!(
                "ui_slot '{id}' declares {} fields (limit: {MAX_SETTINGS_FIELDS})",
                slot.fields.len()
            )));
        }
        let mut seen_keys = BTreeSet::new();
        for (i, field) in slot.fields.iter().enumerate() {
            let key = field.key.trim();
            if !is_safe_ident(key, 64) {
                return Err(degrade(format!(
                    "ui_slot '{id}'.fields[{i}] has invalid key '{}'",
                    field.key
                )));
            }
            if !seen_keys.insert(key.to_string()) {
                return Err(degrade(format!(
                    "duplicate setting field key '{key}' in ui_slot '{id}'"
                )));
            }
            check_safe_text(
                &format!("{id}.fields[{key}].label"),
                &field.label,
                MAX_LABEL_BYTES,
                true,
            )?;
            if let Some(default_val) = &field.default_value {
                check_safe_text(
                    &format!("{id}.fields[{key}].default_value"),
                    default_val,
                    MAX_DESC_BYTES,
                    false,
                )?;
            }
            if field.kind == UiSlotFieldKind::Select && field.options.is_empty() {
                return Err(degrade(format!(
                    "ui_slot '{id}'.fields[{key}] of kind 'select' must define non-empty options"
                )));
            }
            for (oi, opt) in field.options.iter().enumerate() {
                check_safe_text(
                    &format!("{id}.fields[{key}].options[{oi}]"),
                    opt,
                    MAX_LABEL_BYTES,
                    true,
                )?;
            }
        }
    }
    Ok(())
}

/// Collects and deterministically sorts active UI slots by `(order, extension_id, slot.id)`.
pub fn collect_active_ui_slots<'a>(
    entries: impl IntoIterator<Item = (&'a str, &'a str, &'a [ExtensionUiSlotV1])>,
) -> Vec<ActiveUiSlotView> {
    let mut out = Vec::new();
    for (ext_id, ext_name, slots) in entries {
        for slot in slots {
            out.push(ActiveUiSlotView {
                extension_id: ext_id.to_string(),
                extension_name: ext_name.to_string(),
                slot: slot.clone(),
            });
        }
    }
    out.sort_by(|a, b| {
        a.slot
            .order
            .cmp(&b.slot.order)
            .then_with(|| a.extension_id.cmp(&b.extension_id))
            .then_with(|| a.slot.id.cmp(&b.slot.id))
    });
    out
}

pub(crate) fn load_enabled_state(path: &Path) -> BTreeMap<String, bool> {
    let Ok(bytes) = fs::read(path) else {
        return BTreeMap::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

pub(crate) fn save_enabled_state(
    path: &Path,
    state: &BTreeMap<String, bool>,
) -> Result<(), SomaError> {
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|err| SomaError::Serialization(err.to_string()))?;
    fs::write(path, bytes).map_err(|err| SomaError::Io(err.to_string()))
}
