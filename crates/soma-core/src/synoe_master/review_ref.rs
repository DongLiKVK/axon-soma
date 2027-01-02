//! Dedicated `review_ref` validation supporting `synoe.inbox-since/2`
//! (`rev:<snap_set>:<verification_sha256>`) while keeping generic `validate_ref_id` strict.

use crate::synoe_master::types::MasterError;
use crate::synoe_master::validation::{validate_ref_id, validate_sha256_hex};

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
        let parts: Vec<&str> = raw.split(':').collect();
        if parts.len() == 3 && parts[0] == "rev" {
            let snap = parts[1];
            let sha = parts[2];
            if !(1..=96).contains(&snap.len())
                || snap.contains("..")
                || !snap
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
            {
                return Err(MasterError::InvalidInput(format!(
                    "invalid synoe.inbox-since/2 review_ref snap_set '{snap}'"
                )));
            }
            validate_sha256_hex(sha)?;
            return Ok(());
        }
        if !legacy_compat {
            return Err(MasterError::InvalidInput(format!(
                "synoe.inbox-since/2 requires review_ref format rev:<snap_set>:<sha256>, got '{raw}'"
            )));
        }
    }
    validate_ref_id(raw)
}
