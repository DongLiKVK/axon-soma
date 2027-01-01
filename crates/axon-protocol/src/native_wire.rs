use serde::{Deserialize, Serialize};
use std::collections::HashMap;

const SPEC: &str = include_str!("job-v2.json");

#[derive(Deserialize)]
struct Profile {
    v: u64,
    cap: String,
    max_bytes: usize,
    roles: HashMap<String, [String; 2]>,
    ids: Vec<String>,
    deadline_skew_ms: u64,
    repairs: u64,
}

fn profile() -> Result<Profile, String> {
    serde_json::from_str(SPEC).map_err(|e| format!("invalid wire profile: {e}"))
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Frame {
    pub v: u64,
    pub attempt: u64,
    pub seq: u64,
    pub issued: u64,
    pub budget: u64,
    pub used: u64,
    pub cap: String,
    pub kind: String,
    pub project: String,
    pub parent: String,
    pub task: String,
    pub job: String,
    pub base: String,
    pub model: String,
    pub policy: String,
    pub candidate: String,
    pub decision: String,
}

fn validate(f: &Frame, sender: &str, receiver: &str, now: u64, p: &Profile) -> Result<(), String> {
    if f.v != p.v || f.cap != p.cap {
        return Err("wire profile mismatch".into());
    }
    let [from, to] = p.roles.get(&f.kind).ok_or("unknown frame kind")?;
    if from != sender || to != receiver {
        return Err("incorrect role direction".into());
    }
    if now.abs_diff(f.issued) > p.deadline_skew_ms {
        return Err("timestamp outside permitted skew".into());
    }
    for id in &p.ids {
        let value = match id.as_str() {
            "project" => &f.project,
            "parent" => &f.parent,
            "task" => &f.task,
            "job" => &f.job,
            "base" => &f.base,
            "model" => &f.model,
            "policy" => &f.policy,
            _ => return Err(format!("unknown profile ID: {id}")),
        };
        if value.trim().is_empty() {
            return Err(format!("blank ID: {id}"));
        }
    }
    if f.attempt == 0 || f.attempt - 1 > p.repairs {
        return Err("invalid attempt".into());
    }
    if f.seq == 0 || f.budget == 0 || f.used > f.budget {
        return Err("invalid sequence or budget".into());
    }
    if f.kind == "submit" && (f.seq != 1 || f.used != 0) {
        return Err("invalid initial sequence or usage".into());
    }
    let deciding = matches!(f.kind.as_str(), "receipt" | "verdict");
    if deciding || matches!(f.kind.as_str(), "finish" | "review") {
        if f.candidate.len() != 64
            || !f
                .candidate
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err("invalid candidate digest".into());
        }
    } else if !f.candidate.is_empty() {
        return Err("unexpected candidate".into());
    }
    if deciding {
        if !matches!(f.decision.as_str(), "accepted" | "returned" | "manual") {
            return Err("invalid decision".into());
        }
    } else if !f.decision.is_empty() {
        return Err("unexpected decision".into());
    }
    Ok(())
}

pub fn receive(
    raw: &[u8],
    sender: &str,
    receiver: &str,
    now: u64,
    expected: &Frame,
) -> Result<Frame, String> {
    let p = profile()?;
    if raw.len() > p.max_bytes {
        return Err("incoming frame too large".into());
    }
    // Derived struct deserializers can also accept positional arrays.
    if raw.iter().copied().find(|b| !b.is_ascii_whitespace()) != Some(b'{') {
        return Err("expected a JSON object".into());
    }
    let f: Frame = serde_json::from_slice(raw).map_err(|e| e.to_string())?;
    validate(&f, sender, receiver, now, &p)?;
    if &f != expected {
        return Err("frame differs from trusted expectation".into());
    }
    Ok(f)
}

pub fn send(f: &Frame, sender: &str, receiver: &str, now: u64) -> Result<Vec<u8>, String> {
    let p = profile()?;
    validate(f, sender, receiver, now, &p)?;
    let raw = serde_json::to_vec(f).map_err(|e| e.to_string())?;
    if raw.len() > p.max_bytes {
        return Err("outgoing frame too large".into());
    }
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(kind: &str) -> Frame {
        let deciding = matches!(kind, "receipt" | "verdict");
        Frame {
            v: 2,
            cap: "synoe.job/2".into(),
            kind: kind.into(),
            attempt: 1,
            seq: 1,
            issued: 50000,
            budget: 10,
            used: 0,
            project: "p".into(),
            parent: "r".into(),
            task: "t".into(),
            job: "j".into(),
            base: "b".into(),
            model: "m".into(),
            policy: "q".into(),
            candidate: if deciding || matches!(kind, "finish" | "review") {
                "0123456789abcdef".repeat(4)
            } else {
                String::new()
            },
            decision: if deciding {
                "accepted".into()
            } else {
                String::new()
            },
        }
    }

    fn rejected(f: &Frame, a: &str, b: &str, now: u64) {
        let raw = serde_json::to_vec(f).expect("serialize test frame");
        assert!(send(f, a, b, now).is_err(), "sent {f:?}");
        assert!(receive(&raw, a, b, now, f).is_err(), "received {f:?}");
    }

    fn round_trip(f: &Frame, a: &str, b: &str, now: u64) -> Result<(), String> {
        let raw = send(f, a, b, now)?;
        assert_eq!(receive(&raw, a, b, now, f)?, *f);
        Ok(())
    }

    #[test]
    fn directions_and_kind_fields() -> Result<(), String> {
        for (kind, a, b) in [
            ("submit", "soma", "axon"),
            ("cancel", "soma", "axon"),
            ("progress", "axon", "soma"),
            ("finish", "axon", "soma"),
            ("review", "axon", "lydi"),
            ("receipt", "lydi", "soma"),
            ("verdict", "lydi", "axon"),
        ] {
            let mut f = frame(kind);
            round_trip(&f, a, b, f.issued)?;
            rejected(&f, b, a, f.issued);
            rejected(&f, "other", b, f.issued);
            rejected(&f, a, "other", f.issued);
            let mut bad = f.clone();
            bad.candidate = if f.candidate.is_empty() {
                "a".repeat(64)
            } else {
                String::new()
            };
            rejected(&bad, a, b, f.issued);
            if f.decision.is_empty() {
                f.decision = "manual".into();
                rejected(&f, a, b, f.issued);
            } else {
                for d in ["returned", "manual"] {
                    f.decision = d.into();
                    round_trip(&f, a, b, f.issued)?;
                }
                for d in ["", "Accepted", "reject"] {
                    f.decision = d.into();
                    rejected(&f, a, b, f.issued);
                }
            }
        }
        for candidate in [
            "a".repeat(63),
            "b".repeat(65),
            "F".repeat(64),
            "g".repeat(64),
            "é".repeat(32),
        ] {
            let f = Frame {
                candidate,
                ..frame("finish")
            };
            rejected(&f, "axon", "soma", f.issued);
        }
        Ok(())
    }

    #[test]
    fn invalid_submit_fields() {
        let changes: &[fn(&mut Frame)] = &[
            |f| f.v = 3,
            |f| f.cap.push('x'),
            |f| f.kind = "start".into(),
            |f| f.project.clear(),
            |f| f.parent.clear(),
            |f| f.task.clear(),
            |f| f.job.clear(),
            |f| f.base.clear(),
            |f| f.model.clear(),
            |f| f.policy = " \t\n".into(),
            |f| f.attempt = 0,
            |f| f.attempt = 4,
            |f| f.seq = 2,
            |f| f.used = 1,
            |f| f.budget = 0,
        ];
        for change in changes {
            let mut f = frame("submit");
            change(&mut f);
            rejected(&f, "soma", "axon", f.issued);
        }
    }

    #[test]
    fn numeric_boundaries() -> Result<(), String> {
        let mut f = Frame {
            attempt: 3,
            seq: u64::MAX,
            used: 10,
            ..frame("progress")
        };
        for now in [20000, 80000] {
            round_trip(&f, "axon", "soma", now)?;
        }
        for now in [19999, 80001, u64::MAX] {
            rejected(&f, "axon", "soma", now);
        }
        f.issued = u64::MAX;
        rejected(&f, "axon", "soma", 0);
        round_trip(&f, "axon", "soma", u64::MAX)?;
        f.used = 11;
        rejected(&f, "axon", "soma", f.issued);
        f.used = 0;
        f.seq = 0;
        rejected(&f, "axon", "soma", f.issued);
        Ok(())
    }

    #[test]
    fn trusted_expectation() -> Result<(), String> {
        let f = frame("progress");
        let raw = send(&f, "axon", "soma", f.issued)?;
        for expected in [
            Frame {
                seq: 2,
                ..f.clone()
            },
            Frame {
                task: "other".into(),
                ..f.clone()
            },
            Frame {
                attempt: 2,
                ..f.clone()
            },
            Frame {
                used: 1,
                ..f.clone()
            },
            Frame {
                issued: f.issued + 1,
                ..f.clone()
            },
        ] {
            assert!(receive(&raw, "axon", "soma", f.issued, &expected).is_err());
        }
        Ok(())
    }

    #[test]
    fn malformed_objects() -> Result<(), String> {
        let f = frame("submit");
        let raw = send(&f, "soma", "axon", f.issued)?;
        let invalid = |r: &[u8]| receive(r, "soma", "axon", f.issued, &f).is_err();
        assert!(invalid(b"{\xff}"));
        assert!(invalid(b"{}"));
        assert!(invalid(b"[]"));
        assert!(invalid(&raw[..raw.len() - 1]));
        for prefix in ["{\"extra\":1,", "{\"seq\":1,"] {
            let bytes = [prefix.as_bytes(), &raw[1..]].concat();
            assert!(invalid(&bytes));
        }
        Ok(())
    }

    #[test]
    fn wire_size_in_bytes() -> Result<(), String> {
        let mut f = frame("submit");
        let limit = profile()?.max_bytes;
        let size = send(&f, "soma", "axon", f.issued)?.len();
        f.project
            .push_str(&"x".repeat(limit.checked_sub(size).ok_or("fixture too large")?));
        let mut raw = send(&f, "soma", "axon", f.issued)?;
        assert_eq!(raw.len(), limit);
        assert_eq!(receive(&raw, "soma", "axon", f.issued, &f)?, f);
        raw.push(b' ');
        assert!(receive(&raw, "soma", "axon", f.issued, &f).is_err());
        f.project.push('x');
        rejected(&f, "soma", "axon", f.issued);
        Ok(())
    }
}
