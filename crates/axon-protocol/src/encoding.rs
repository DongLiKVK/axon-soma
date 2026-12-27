use sha2::{Digest, Sha256};

use crate::version::ProtocolError;

/// Computes a 64-character lowercase hexadecimal SHA-256 digest.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encodes `input` using RFC 4648 standard base64 with `=` padding.
#[must_use]
pub fn base64_encode(input: &[u8]) -> String {
    if input.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, remainder) = input.as_chunks::<3>();
    for chunk in chunks {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        out.push(BASE64_ALPHABET[((n >> 18) & 0x3f) as usize] as char);
        out.push(BASE64_ALPHABET[((n >> 12) & 0x3f) as usize] as char);
        out.push(BASE64_ALPHABET[((n >> 6) & 0x3f) as usize] as char);
        out.push(BASE64_ALPHABET[(n & 0x3f) as usize] as char);
    }
    match remainder {
        [b0] => {
            let n = u32::from(*b0) << 16;
            out.push(BASE64_ALPHABET[((n >> 18) & 0x3f) as usize] as char);
            out.push(BASE64_ALPHABET[((n >> 12) & 0x3f) as usize] as char);
            out.push('=');
            out.push('=');
        }
        [b0, b1] => {
            let n = (u32::from(*b0) << 16) | (u32::from(*b1) << 8);
            out.push(BASE64_ALPHABET[((n >> 18) & 0x3f) as usize] as char);
            out.push(BASE64_ALPHABET[((n >> 12) & 0x3f) as usize] as char);
            out.push(BASE64_ALPHABET[((n >> 6) & 0x3f) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

fn base64_val(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Decodes RFC 4648 standard base64 with strict character and padding validation.
pub fn base64_decode(input: &str) -> Result<Vec<u8>, ProtocolError> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if !bytes.len().is_multiple_of(4) {
        return Err(ProtocolError::InvalidBase64 {
            reason: "length must be a multiple of 4".to_string(),
        });
    }

    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let num_chunks = bytes.len() / 4;
    for (chunk_idx, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let is_last = chunk_idx + 1 == num_chunks;
        let v0 = base64_val(chunk[0]).ok_or_else(|| ProtocolError::InvalidBase64 {
            reason: "invalid base64 character".to_string(),
        })?;
        let v1 = base64_val(chunk[1]).ok_or_else(|| ProtocolError::InvalidBase64 {
            reason: "invalid base64 character".to_string(),
        })?;

        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' {
                return Err(ProtocolError::InvalidBase64 {
                    reason: "invalid base64 padding".to_string(),
                });
            }
            if (v1 & 0x0f) != 0 {
                return Err(ProtocolError::InvalidBase64 {
                    reason: "non-canonical trailing bits in padded base64".to_string(),
                });
            }
            out.push((v0 << 2) | (v1 >> 4));
        } else if chunk[3] == b'=' {
            if !is_last {
                return Err(ProtocolError::InvalidBase64 {
                    reason: "invalid base64 padding".to_string(),
                });
            }
            let v2 = base64_val(chunk[2]).ok_or_else(|| ProtocolError::InvalidBase64 {
                reason: "invalid base64 character".to_string(),
            })?;
            if (v2 & 0x03) != 0 {
                return Err(ProtocolError::InvalidBase64 {
                    reason: "non-canonical trailing bits in padded base64".to_string(),
                });
            }
            out.push((v0 << 2) | (v1 >> 4));
            out.push((v1 << 4) | (v2 >> 2));
        } else {
            let v2 = base64_val(chunk[2]).ok_or_else(|| ProtocolError::InvalidBase64 {
                reason: "invalid base64 character".to_string(),
            })?;
            let v3 = base64_val(chunk[3]).ok_or_else(|| ProtocolError::InvalidBase64 {
                reason: "invalid base64 character".to_string(),
            })?;
            out.push((v0 << 2) | (v1 >> 4));
            out.push((v1 << 4) | (v2 >> 2));
            out.push((v2 << 6) | v3);
        }
    }

    Ok(out)
}
