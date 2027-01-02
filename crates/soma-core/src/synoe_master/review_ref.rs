//! Dedicated `review_ref` validation supporting `synoe.inbox-since/2`
//! (`rev:<snap_set>:<verification_sha256>`) while keeping generic `validate_ref_id` strict.

use crate::synoe_master::types::MasterError;
use crate::synoe_master::validation::{validate_ref_id, validate_sha256_hex};

/// Parses a strict `synoe.inbox-since/2` reference (`rev:<snap_set>:<verification_sha256>`)
/// and returns `(snap_set, verification_sha256)`.
pub fn parse_v2_review_ref(raw: &str) -> Result<(String, String), MasterError> {
    if raw.is_empty() || raw.len() > 256 {
        return Err(MasterError::InvalidInput(
            "review_ref length must be 1..=256".into(),
        ));
    }
    let parts: Vec<&str> = raw.split(':').collect();
    if parts.len() != 3 || parts[0] != "rev" {
        return Err(MasterError::InvalidInput(format!(
            "synoe.inbox-since/2 requires review_ref format rev:<snap_set>:<sha256>, got '{raw}'"
        )));
    }
    let snap = parts[1];
    let sha = parts[2];
    if !(1..=96).contains(&snap.len())
        || snap.contains("..")
        || snap.starts_with('.')
        || !snap
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
    {
        return Err(MasterError::InvalidInput(format!(
            "invalid synoe.inbox-since/2 review_ref snap_set '{snap}'"
        )));
    }
    validate_sha256_hex(sha)?;
    Ok((snap.to_string(), sha.to_string()))
}

/// Validates a `review_ref` specifically according to negotiated inbox schema version.
pub fn validate_review_ref(
    raw: &str,
    inbox_schema: Option<&str>,
    legacy_compat: bool,
) -> Result<(), MasterError> {
    if raw.is_empty() || raw.len() > 256 {
        return Err(MasterError::InvalidInput(
            "review_ref length must be 1..=256".into(),
        ));
    }
    if inbox_schema == Some("synoe.inbox-since/2") {
        if parse_v2_review_ref(raw).is_ok() {
            return Ok(());
        }
        if raw.starts_with("rev:") || !legacy_compat {
            return parse_v2_review_ref(raw).map(|_| ());
        }
    }
    validate_ref_id(raw)
}
