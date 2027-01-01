use serde::{Deserialize, Serialize};

/// Session policy for approving mutating tool calls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    PlanOnly,
    #[default]
    SafeAuto,
    AutoEdit,
    /// Only the session bridge can grant commands with mandatory isolation.
    FullAuto,
    AskAll,
}

impl PermissionMode {
    /// Accepts canonical names and short aliases.
    #[must_use]
    pub fn parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "plan_only" | "plan" => Some(Self::PlanOnly),
            "safe_auto" | "safe" => Some(Self::SafeAuto),
            "auto_edit" | "edit" => Some(Self::AutoEdit),
            "full_auto" => Some(Self::FullAuto),
            "ask_all" | "ask" => Some(Self::AskAll),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PlanOnly => "plan_only",
            Self::SafeAuto => "safe_auto",
            Self::AutoEdit => "auto_edit",
            Self::FullAuto => "full_auto",
            Self::AskAll => "ask_all",
        }
    }
}
