use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use http::StatusCode;
use http_body_util::{BodyExt, Limited};
use serde_json::{Value, json};

use super::route_handlers::json_response;

const REQUEST_LIMIT: usize = 2048;
const HISTORY_LIMIT: u64 = 1024 * 1024;
const SESSION_LIMIT: usize = 100;
const ID_LIMIT: usize = 64;
const SPEC_LIMIT: usize = 64;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Submission {
    session: String,
    action: String,
    id: String,
    command: Option<String>,
    spec: Option<String>,
}

fn identifier(value: &str, limit: usize) -> bool {
    (1..=limit).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn canonical_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => matches!(b, b'0'..=b'9' | b'a'..=b'f'),
        })
}

fn valid_cargo_command(command: &str, spec: Option<&str>) -> bool {
    match spec {
        None => matches!(
            command,
            "请让 Axon 验证代码并交给 Lydi 验收" | "/工程 检查代码" | "/工程 验证代码"
        ),
        Some(name) => {
            let rest = command
                .strip_prefix("/工程 检查代码 ")
                .or_else(|| command.strip_prefix("/工程 验证代码 "));
            rest.map(str::trim) == Some(name)
        }
    }
}

fn parse_request(bytes: &[u8]) -> Option<Submission> {
    // Derived struct deserializers can also accept positional arrays.
    if bytes.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return None;
    }
    let input: Submission = serde_json::from_slice(bytes).ok()?;
    if !identifier(&input.session, SESSION_LIMIT) {
        return None;
    }
    match input.action.as_str() {
        "contract-check" => {
            if input.spec.is_some()
                || !identifier(&input.id, ID_LIMIT)
                || !canonical_uuid(&input.id)
            {
                return None;
            }
            if let Some(command) = input.command.as_deref()
                && !matches!(
                    command,
                    "请让 Axon 验证协议并交给 Lydi 验收" | "/工程 检查协议" | "/工程 验证协议"
                )
            {
                return None;
            }
            Some(input)
        }
        "cargo-check" => {
            if !identifier(&input.id, ID_LIMIT) || !canonical_uuid(&input.id) {
                return None;
            }
            if let Some(spec) = input.spec.as_deref()
                && !identifier(spec, SPEC_LIMIT)
            {
                return None;
            }
            if let Some(command) = input.command.as_deref()
                && !valid_cargo_command(command, input.spec.as_deref())
            {
                return None;
            }
            Some(input)
        }
        "history" if input.id.is_empty() && input.command.is_none() && input.spec.is_none() => {
            Some(input)
        }
        _ => None,
    }
}

// The configured tree must be controlled by trusted local processes. Reject
// symlinks at the directory and file boundaries used by the bridge.
fn check_directory(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        Ok(())
    } else {
        Err(io::Error::from(io::ErrorKind::InvalidData))
    }
}

fn publish(root: &Path, input: &Submission, bytes: &[u8]) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let inbox = root.join("inbox");
    match fs::create_dir(&inbox) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    check_directory(&inbox)?;
    let destination = inbox.join(format!("s-{}--{}.json", input.session, input.id));
    for _ in 0..16 {
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let temp = inbox.join(format!(".engineering-{}-{serial}.tmp", std::process::id()));
        let mut file = match OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let written = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        // Linking the finished inode, unlike renaming, never replaces a job.
        let result = written.and_then(|()| fs::hard_link(&temp, &destination));
        let _ = fs::remove_file(&temp);
        return result;
    }
    Err(io::Error::other("no available staging file"))
}

fn history(root: &Path, session: &str) -> io::Result<Value> {
    let events = root.join("events");
    match check_directory(&events) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(json!([])),
        result => result?,
    }
    let path = events.join(format!("s-{session}.json"));
    let metadata = match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(json!([])),
        result => result?,
    };
    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    if !metadata.is_file() || metadata.len() > HISTORY_LIMIT {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(HISTORY_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > HISTORY_LIMIT {
        return Err(invalid());
    }
    let mut data: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    let rows = data.as_array().ok_or_else(invalid)?;
    if rows
        .iter()
        .any(|row| row.get("session").and_then(Value::as_str) != Some(session))
    {
        return Err(invalid());
    }
    super::metadata::enrich(root, session, &mut data);
    Ok(data)
}

fn error(status: StatusCode, message: &str) -> http::Response<super::DesktopBody> {
    json_response(status, &json!({"error": message}))
}

pub(super) async fn handle(
    req: http::Request<hyper::body::Incoming>,
) -> http::Response<super::DesktopBody> {
    if req.method() != http::Method::POST {
        return error(StatusCode::METHOD_NOT_ALLOWED, "POST required");
    }
    let Some(config) = option_env!("SYNOE_DAILY_ROOT") else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "bridge disabled");
    };
    let root = Path::new(config);
    if !root.is_absolute() || check_directory(root).is_err() {
        return error(StatusCode::SERVICE_UNAVAILABLE, "bridge unavailable");
    }
    let bytes = match Limited::new(req.into_body(), REQUEST_LIMIT).collect().await {
        Ok(body) => body.to_bytes(),
        Err(e) if e.is::<http_body_util::LengthLimitError>() => {
            return error(StatusCode::PAYLOAD_TOO_LARGE, "request too large");
        }
        Err(_) => return error(StatusCode::BAD_REQUEST, "unreadable request"),
    };
    let Some(input) = parse_request(&bytes) else {
        return error(StatusCode::BAD_REQUEST, "invalid request");
    };
    if input.action == "history" {
        return match history(root, &input.session) {
            Ok(rows) => json_response(StatusCode::OK, &rows),
            Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "history unavailable"),
        };
    }
    let bytes = match prepare(root, &input) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            return error(StatusCode::CONFLICT, "duplicate");
        }
        Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "write failed"),
    };
    match publish(root, &input, &bytes) {
        Ok(()) => json_response(StatusCode::OK, &json!({"ok": true})),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            error(StatusCode::CONFLICT, "request already exists")
        }
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "submission failed"),
    }
}

fn prepare(root: &Path, input: &Submission) -> io::Result<Vec<u8>> {
    let mut payload = json!({
        "session": input.session,
        "action": input.action,
        "id": input.id,
    });
    if let Some(spec) = &input.spec {
        payload["spec"] = json!(spec);
    }
    let Some(command) = &input.command else {
        return Ok(payload.to_string().into_bytes());
    };

    let name = format!("s-{}--{}.json", input.session, input.id);
    match fs::symlink_metadata(root.join("inbox").join(&name)) {
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "inbox entry exists",
            ));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    let dir = root.join("commands");
    fs::create_dir_all(&dir)?;
    check_directory(&dir)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join(name))?;
    file.write_all(json!(command).to_string().as_bytes())?;
    file.sync_all()?;

    Ok(payload.to_string().into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifier_boundaries() {
        for limit in [SESSION_LIMIT, ID_LIMIT] {
            assert!(!identifier("", limit));
            assert!(identifier("x", limit));
            assert!(identifier(&"a".repeat(limit), limit));
            assert!(!identifier(&"a".repeat(limit + 1), limit));
            assert!(identifier("Az09_-", limit));
        }
    }

    #[test]
    fn invalid_identifier_characters() {
        for bad in [".", "../x", "x/y", "x\\y", "x:y", "a b", "a\n", "\0", "é"] {
            assert!(!identifier(bad, SESSION_LIMIT));
            assert!(!identifier(bad, ID_LIMIT));
        }
    }

    #[test]
    fn uuid_requires_exact_lowercase_groups() {
        let valid = "01234567-89ab-cdef-0123-456789abcdef";
        assert!(canonical_uuid(valid));
        assert!(!canonical_uuid(&valid.to_uppercase()));
        assert!(!canonical_uuid(&valid[..35]));
        assert!(!canonical_uuid(&format!("{valid}0")));
        assert!(!canonical_uuid(&valid.replace('a', "g")));
        assert!(!canonical_uuid(&valid.replace('-', "_")));
        assert!(!canonical_uuid("0123456-789ab-cdef-0123-456789abcdef"));
    }

    #[test]
    fn strict_request_shape_and_actions() {
        assert!(parse_request(br#"{"session":"a","action":"history","id":""}"#).is_some());
        assert!(parse_request(br#"["a","history",""]"#).is_none());
        assert!(parse_request(br#"{"session":"a","action":"history","id":"","x":0}"#).is_none());
        assert!(parse_request(br#"{"session":"a","action":"history","id":"x"}"#).is_none());
        assert!(parse_request(br#"{"session":"a","action":"contract-check","id":"x"}"#).is_none());
        let uid = "01234567-89ab-cdef-0123-456789abcdef";
        let ok = format!(
            r#"{{"session":"a","action":"cargo-check","id":"{uid}","command":"/工程 检查代码 demo_v1","spec":"demo_v1"}}"#
        );
        assert!(parse_request(ok.as_bytes()).is_some());
        let bad = format!(
            r#"{{"session":"a","action":"cargo-check","id":"{uid}","command":"/工程 检查代码 foo","spec":"bar"}}"#
        );
        assert!(parse_request(bad.as_bytes()).is_none());
    }

    #[test]
    fn cargo_check_prepare_and_history_enrichment() {
        let uid = "89abcdef-0123-4567-89ab-cdef01234567";
        let dir = std::env::temp_dir().join(format!("soma-eng-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("events")).unwrap();
        fs::create_dir_all(dir.join("review/trusted")).unwrap();
        let task = format!("daily-{}", uid.replace('-', ""));
        fs::create_dir_all(dir.join("runs").join(&task).join("1")).unwrap();
        let raw = format!(
            r#"{{"session":"s1","action":"cargo-check","id":"{uid}","command":"/工程 检查代码 demo_v1","spec":"demo_v1"}}"#
        );
        let parsed = parse_request(raw.as_bytes()).unwrap();
        let inbox_bytes = prepare(&dir, &parsed).unwrap();
        publish(&dir, &parsed, &inbox_bytes).unwrap();
        let job = "job_0123456789abcdef";
        fs::write(
            dir.join("review/trusted").join(format!("{job}.json")),
            format!(
                r#"{{"session":"s1","job":"{job}","task":"{task}","model":"m1","policy":"cargo-v1","attempt":2}}"#
            ),
        )
        .unwrap();
        fs::write(
            dir.join("runs").join(&task).join("1/ortu_rework.json"),
            r#"{"version_index":1}"#,
        )
        .unwrap();
        fs::write(
            dir.join("events/s-s1.json"),
            format!(
                r#"[{{"session":"s1","id":"{uid}","stage":"accepted","job":"{job}","detail":"ok","seq":1}}]"#
            ),
        )
        .unwrap();
        let rows = history(&dir, "s1").unwrap();
        let row = &rows.as_array().unwrap()[0];
        assert_eq!(row["action"], "cargo-check");
        assert_eq!(row["spec"], "demo_v1");
        assert_eq!(row["policy"], "cargo-v1");
        assert_eq!(row["attempt"], 2);
        assert_eq!(row["ortu_version"], 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
