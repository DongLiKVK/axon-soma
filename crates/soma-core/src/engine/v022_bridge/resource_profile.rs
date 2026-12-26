#![forbid(unsafe_code)]

//! Typed client wrappers for `GET` and `POST /api/resource-profile`.

use http::Method;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::SomaError;
use crate::engine::AxonEngineClient;

use super::{DEFAULT_MAX_RESPONSE_BYTES, bounded_http_request, decode_ok_json};

const RESOURCE_PROFILE_PATH: &str = "/api/resource-profile";

/// Three-tier local host resource mode exposed by `/api/resource-profile`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceProfileMode {
    Light,
    Balanced,
    Full,
}

impl ResourceProfileMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Balanced => "balanced",
            Self::Full => "full",
        }
    }

    /// Parses a wire mode string into [`ResourceProfileMode`], failing closed on unknown values.
    pub fn parse(raw: &str) -> Result<Self, SomaError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "light" => Ok(Self::Light),
            "balanced" => Ok(Self::Balanced),
            "full" => Ok(Self::Full),
            other => Err(SomaError::InvalidRequest(format!(
                "unknown resource profile '{other}'"
            ))),
        }
    }
}

/// Slot and concurrency counts inside [`ResourceProfileSnapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceSlotCounts {
    pub global: usize,
    pub writer: usize,
    pub cli: usize,
}

/// Admission policy flags inside [`ResourceProfileSnapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceAdmissionView {
    pub readonly: bool,
    pub heavy_writer: bool,
    pub control_plane_reserved: bool,
    pub owned_files_exclusive: bool,
    pub cost_tier_observational_only: bool,
}

/// Snapshot returned by `GET` or `POST /api/resource-profile`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceProfileSnapshot {
    pub ok: bool,
    pub profile: ResourceProfileMode,
    #[serde(default)]
    pub previous_profile: Option<ResourceProfileMode>,
    #[serde(default)]
    pub allowed_profiles: Vec<String>,
    pub configured_slots: ResourceSlotCounts,
    pub runnable_concurrency: ResourceSlotCounts,
    pub admission: ResourceAdmissionView,
    #[serde(default)]
    pub host_guard: Option<Value>,
}

/// Calls `GET /api/resource-profile`.
pub async fn get_resource_profile(
    client: &AxonEngineClient,
) -> Result<ResourceProfileSnapshot, SomaError> {
    let (status, bytes) = bounded_http_request(
        client.config(),
        Method::GET,
        RESOURCE_PROFILE_PATH,
        None,
        DEFAULT_MAX_RESPONSE_BYTES,
    )
    .await?;
    let snap: ResourceProfileSnapshot =
        decode_ok_json(status, &bytes, "axon-rs /api/resource-profile")?;
    if !snap.ok {
        return Err(SomaError::Io(
            "axon-rs /api/resource-profile reported ok=false".into(),
        ));
    }
    Ok(snap)
}

/// Calls `POST /api/resource-profile` and verifies the echoed mode matches `mode`.
pub async fn set_resource_profile(
    client: &AxonEngineClient,
    mode: ResourceProfileMode,
) -> Result<ResourceProfileSnapshot, SomaError> {
    let body = serde_json::to_vec(&serde_json::json!({ "profile": mode.as_str() }))
        .map_err(|e| SomaError::Serialization(e.to_string()))?;
    let (status, bytes) = bounded_http_request(
        client.config(),
        Method::POST,
        RESOURCE_PROFILE_PATH,
        Some(body),
        DEFAULT_MAX_RESPONSE_BYTES,
    )
    .await?;
    let snap: ResourceProfileSnapshot =
        decode_ok_json(status, &bytes, "axon-rs /api/resource-profile")?;
    if !snap.ok {
        return Err(SomaError::Io(
            "axon-rs /api/resource-profile reported ok=false".into(),
        ));
    }
    if snap.profile != mode {
        return Err(SomaError::Io(format!(
            "resource profile mismatch: requested {}, got {}",
            mode.as_str(),
            snap.profile.as_str()
        )));
    }
    Ok(snap)
}
