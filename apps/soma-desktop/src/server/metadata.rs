use serde_json::{Map, Value};
use std::fs::{self, File, Metadata};
use std::io::Read;
use std::path::Path;

const MAX_BYTES: u64 = 64 * 1024;

fn safe_session(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => matches!(b, b'0'..=b'9' | b'a'..=b'f'),
        })
}

fn read_json(path: &Path) -> Option<(Value, Metadata)> {
    let parents: Vec<_> = path.ancestors().skip(1).collect();
    for parent in parents.into_iter().rev() {
        if !parent.as_os_str().is_empty() && !fs::symlink_metadata(parent).ok()?.is_dir() {
            return None;
        }
    }
    let info = fs::symlink_metadata(path).ok()?;
    if !info.is_file() || info.len() > MAX_BYTES {
        return None;
    }
    let file = File::open(path).ok()?;
    let info = file.metadata().ok()?;
    if !info.is_file() || info.len() > MAX_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    Some((serde_json::from_slice(&bytes).ok()?, info))
}

fn elapsed_ms(root: &Path, session: &str, id: &str, name: &str, task: &str) -> Option<u64> {
    let modified = |path: &Path| {
        let (record, info) = read_json(path)?;
        if record["session"] != session || record["id"] != id {
            return None;
        }
        info.modified().ok()
    };
    let start = modified(&root.join("inbox").join(name))?;
    let end = modified(&root.join("completed").join(format!("{task}.json")))?;
    end.duration_since(start).ok()?.as_millis().try_into().ok()
}

fn enrich_inbox_fields(
    root: &Path,
    session: &str,
    id: &str,
    name: &str,
    row: &mut Map<String, Value>,
) {
    let Some((record, _)) = read_json(&root.join("inbox").join(name)) else {
        return;
    };
    if record["session"] != session || record["id"] != id {
        return;
    }
    if !row.contains_key("action")
        && let Some(action) = record.get("action").and_then(Value::as_str)
        && matches!(action, "contract-check" | "cargo-check")
    {
        row.insert("action".into(), action.into());
    }
    if !row.contains_key("spec")
        && let Some(spec) = record.get("spec").and_then(Value::as_str)
        && !spec.trim().is_empty()
    {
        row.insert("spec".into(), spec.into());
    }
}

fn enrich_trusted_fields(
    root: &Path,
    session: &str,
    job: &str,
    task: &str,
    row: &mut Map<String, Value>,
) {
    if !job.starts_with("job_")
        || job.len() != 20
        || !job[4..]
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return;
    }
    let path = root.join("review/trusted").join(format!("{job}.json"));
    let Some((record, _)) = read_json(&path) else {
        return;
    };
    if record["session"] != session || record["job"] != job || record["task"] != task {
        return;
    }
    if !row.contains_key("model")
        && let Some(model) = record.get("model").and_then(Value::as_str)
        && !model.trim().is_empty()
    {
        row.insert("model".into(), model.into());
    }
    if !row.contains_key("policy")
        && let Some(policy) = record.get("policy").and_then(Value::as_str)
        && matches!(policy, "mapping-v1" | "cargo-v1")
    {
        row.insert("policy".into(), policy.into());
    }
    if !row.contains_key("attempt")
        && let Some(attempt) = record.get("attempt").and_then(Value::as_u64)
        && (1..=3).contains(&attempt)
    {
        row.insert("attempt".into(), attempt.into());
    }
}

fn latest_ortu_version(root: &Path, task: &str) -> Option<u64> {
    let base = root.join("runs").join(task);
    for prev in ["2", "1"] {
        let path = base.join(prev).join("ortu_rework.json");
        if let Some((record, _)) = read_json(&path)
            && let Some(ver) = record.get("version_index").and_then(Value::as_u64)
            && (1..=3).contains(&ver)
        {
            return Some(ver);
        }
    }
    None
}

pub(super) fn enrich(root: &Path, session: &str, events: &mut Value) {
    let Some(rows) = events.as_array_mut().filter(|_| safe_session(session)) else {
        return;
    };
    for row in rows.iter_mut().filter_map(Value::as_object_mut) {
        if row.get("session").and_then(Value::as_str) != Some(session) {
            continue;
        }
        let Some(id) = row
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| uuid(s))
            .map(str::to_owned)
        else {
            continue;
        };
        let name = format!("s-{session}--{id}.json");
        let task = format!("daily-{}", id.replace('-', ""));
        let stage = row.get("stage").and_then(Value::as_str);
        if matches!(stage, Some("accepted" | "manual"))
            && !row.contains_key("elapsed_ms")
            && let Some(ms) = elapsed_ms(root, session, &id, &name, &task)
        {
            row.insert("elapsed_ms".into(), ms.into());
        }
        if !row.contains_key("command")
            && let Some((command @ Value::String(_), _)) =
                read_json(&root.join("commands").join(&name))
        {
            row.insert("command".into(), command);
        }
        enrich_inbox_fields(root, session, &id, &name, row);
        if let Some(job) = row.get("job").and_then(Value::as_str).map(str::to_owned) {
            enrich_trusted_fields(root, session, &job, &task, row);
        }
        if !row.contains_key("ortu_version")
            && let Some(ver) = latest_ortu_version(root, &task)
        {
            row.insert("ortu_version".into(), ver.into());
        }
    }
}
