use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use thiserror::Error;

/// Canonical wire protocol version string.
pub const PROTOCOL_VERSION: &str = "1.0.0";

/// Structured semantic version (`MAJOR.MINOR.PATCH`) serialized as a semver string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProtocolVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl ProtocolVersion {
    /// Current protocol version matching [`PROTOCOL_VERSION`].
    pub const CURRENT: Self = Self {
        major: 1,
        minor: 0,
        patch: 0,
    };

    /// Creates a new [`ProtocolVersion`].
    #[must_use]
    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// Parses a strict `"MAJOR.MINOR.PATCH"` semver string.
    pub fn parse(input: &str) -> Result<Self, ProtocolError> {
        let mut parts = input.split('.');
        let (Some(major_str), Some(minor_str), Some(patch_str), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(ProtocolError::InvalidProtocolVersion {
                input: input.to_string(),
                reason: "expected exactly three dot-separated numeric components".to_string(),
            });
        };

        let parse_component = |raw: &str, label: &str| -> Result<u32, ProtocolError> {
            if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return Err(ProtocolError::InvalidProtocolVersion {
                    input: input.to_string(),
                    reason: format!("{label} component must contain only ASCII digits"),
                });
            }
            raw.parse::<u32>()
                .map_err(|err| ProtocolError::InvalidProtocolVersion {
                    input: input.to_string(),
                    reason: format!("invalid {label} component: {err}"),
                })
        };

        Ok(Self {
            major: parse_component(major_str, "major")?,
            minor: parse_component(minor_str, "minor")?,
            patch: parse_component(patch_str, "patch")?,
        })
    }

    /// Negotiates a compatible protocol version between `client` and `server`.
    ///
    /// Rules:
    /// 1. Major versions MUST match exactly; otherwise returns
    ///    [`ProtocolError::IncompatibleMajorVersion`].
    /// 2. Minor version selects `min(client.minor, server.minor)`.
    /// 3. Patch version selects `min(client.patch, server.patch)` when minor versions
    ///    are equal, or the patch of the lower-minor peer otherwise.
    pub fn negotiate(client: Self, server: Self) -> Result<Self, ProtocolError> {
        if client.major != server.major {
            return Err(ProtocolError::IncompatibleMajorVersion { client, server });
        }

        if client.minor == server.minor {
            Ok(Self {
                major: client.major,
                minor: client.minor,
                patch: client.patch.min(server.patch),
            })
        } else if client.minor < server.minor {
            Ok(client)
        } else {
            Ok(server)
        }
    }
}

impl Default for ProtocolVersion {
    fn default() -> Self {
        Self::CURRENT
    }
}

impl fmt::Display for ProtocolVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl FromStr for ProtocolVersion {
    type Err = ProtocolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for ProtocolVersion {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for ProtocolVersion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(de::Error::custom)
    }
}

/// Protocol-level errors for validation, version negotiation, and identifier checks.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProtocolError {
    #[error("invalid protocol version '{input}': {reason}")]
    InvalidProtocolVersion { input: String, reason: String },

    #[error("incompatible major protocol versions: client={client}, server={server}")]
    IncompatibleMajorVersion {
        client: ProtocolVersion,
        server: ProtocolVersion,
    },

    #[error("invalid identifier '{identifier}': {reason}")]
    InvalidIdentifier { identifier: String, reason: String },

    #[error("forbidden legacy identifier '{identifier}' violates rule '{rule}'")]
    ForbiddenLegacyIdentifier { identifier: String, rule: String },

    #[error("invalid base64: {reason}")]
    InvalidBase64 { reason: String },
}
