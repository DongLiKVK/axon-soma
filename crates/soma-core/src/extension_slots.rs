//! Extension Contract v1.1 declarative UI slot schema and validators (populated by W3-C).

use serde::{Deserialize, Serialize};

use crate::ExtensionHealth;

/// Capability string for declarative data-only UI slots (Contract v1.1).
pub const CAPABILITY_UI_SLOTS_V1: &str = "ui.slots.v1";

/// Declarative UI slot contribution declared inside `soma-extension.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionUiSlotV1 {
    pub id: String,
    pub target: String,
    pub title: String,
}

/// Public active UI slot view projected in `GET /v1/extensions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveUiSlotView {
    pub extension_id: String,
    pub extension_name: String,
    pub slot: ExtensionUiSlotV1,
}

/// Validates declared UI slots for safety and schema compliance.
pub fn validate_ui_slots(_slots: &[ExtensionUiSlotV1]) -> Result<(), (ExtensionHealth, String)> {
    Ok(())
}
