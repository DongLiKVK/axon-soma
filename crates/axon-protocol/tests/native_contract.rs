use axon_protocol::native_wire::{Frame, receive, send};
use std::{env, fs, path::PathBuf};

const NOW: u64 = 1_000;
const MAX_BYTES: usize = 6_144;
const DEADLINE_SKEW_MS: u64 = 30_000;
const REPAIRS: u64 = 2;

const EVENTS: [(&str, u64, &str, &str); 7] = [
    ("submit", 1, "soma", "axon"),
    ("progress", 2, "axon", "soma"),
    ("finish", 3, "axon", "soma"),
    ("review", 4, "axon", "lydi"),
    ("receipt", 5, "lydi", "soma"),
    ("verdict", 6, "lydi", "axon"),
    ("cancel", 2, "soma", "axon"),
];

fn expected_frame(kind: &str, seq: u64) -> Frame {
    Frame {
        v: 2,
        cap: "synoe.job/2".into(),
        kind: kind.into(),
        seq,
        issued: NOW,
        project: "p".into(),
        parent: "s".into(),
        task: "t".into(),
        job: "j".into(),
        base: "b".into(),
        model: "m".into(),
        policy: "q".into(),
        attempt: 1,
        budget: 100,
        used: if matches!(kind, "submit" | "cancel") {
            0
        } else {
            10
        },
        candidate: match kind {
            "finish" | "review" | "receipt" | "verdict" => "a".repeat(64),
            _ => String::new(),
        },
        decision: match kind {
            "receipt" | "verdict" => "accepted".into(),
            _ => String::new(),
        },
    }
}

fn check_wire(bytes: &[u8], sender: &str, receiver: &str, expected: &Frame) {
    assert!(
        bytes.len() <= MAX_BYTES,
        "{} exceeds wire limit",
        expected.kind
    );
    let actual = receive(bytes, sender, receiver, NOW, expected)
        .unwrap_or_else(|err| panic!("receive {}: {}", expected.kind, err));
    assert_eq!(actual.v, expected.v);
    assert_eq!(actual.cap, expected.cap);
    assert_eq!(actual.kind, expected.kind);
    assert_eq!(actual.seq, expected.seq);
    assert_eq!(actual.issued, expected.issued);
    assert_eq!(actual.project, expected.project);
    assert_eq!(actual.parent, expected.parent);
    assert_eq!(actual.task, expected.task);
    assert_eq!(actual.job, expected.job);
    assert_eq!(actual.base, expected.base);
    assert_eq!(actual.model, expected.model);
    assert_eq!(actual.policy, expected.policy);
    assert_eq!(actual.attempt, expected.attempt);
    assert_eq!(actual.budget, expected.budget);
    assert_eq!(actual.used, expected.used);
    assert_eq!(actual.candidate, expected.candidate);
    assert_eq!(actual.decision, expected.decision);
}

fn round_trip(frame: &Frame, sender: &str, receiver: &str) -> Vec<u8> {
    let bytes = send(frame, sender, receiver, NOW)
        .unwrap_or_else(|err| panic!("send {}: {}", frame.kind, err));
    check_wire(&bytes, sender, receiver, frame);
    bytes
}

#[test]
fn bridge_events() {
    let input = env::var_os("SYNOE_WIRE_IN").map(PathBuf::from);
    let output = env::var_os("SYNOE_WIRE_OUT").map(PathBuf::from);
    if let Some(dir) = &output {
        fs::create_dir_all(dir).unwrap_or_else(|err| panic!("create {}: {}", dir.display(), err));
    }

    for (kind, seq, sender, receiver) in EVENTS {
        let expected = expected_frame(kind, seq);
        let bytes = round_trip(&expected, sender, receiver);
        let name = format!("{}.json", kind);
        // Validate the existing fixture before writing, even if the directories coincide.
        if let Some(dir) = &input {
            let path = dir.join(&name);
            let incoming =
                fs::read(&path).unwrap_or_else(|err| panic!("read {}: {}", path.display(), err));
            check_wire(&incoming, sender, receiver, &expected);
        }
        if let Some(dir) = &output {
            let path = dir.join(&name);
            fs::write(&path, &bytes)
                .unwrap_or_else(|err| panic!("write {}: {}", path.display(), err));
        }
    }
}

#[test]
fn reversed_roles_are_rejected() {
    for (kind, seq, sender, receiver) in EVENTS {
        let expected = expected_frame(kind, seq);
        let wire = round_trip(&expected, sender, receiver);
        assert!(
            receive(&wire, receiver, sender, NOW, &expected).is_err(),
            "accepted reversed {} roles",
            kind
        );
    }
}

#[test]
fn expired_frame_is_rejected() {
    let expected = expected_frame("submit", 1);
    let wire = round_trip(&expected, "soma", "axon");
    let late = expected.issued + DEADLINE_SKEW_MS + 1;
    assert!(receive(&wire, "soma", "axon", late, &expected).is_err());
}

#[test]
fn previous_generation_is_rejected() {
    let mut expected = expected_frame("progress", 2);
    let wire = round_trip(&expected, "axon", "soma");
    // Advance to a permitted repair, leaving the wire at the original attempt.
    expected.attempt += 1;
    assert!(expected.attempt <= 1 + REPAIRS);
    assert!(receive(&wire, "axon", "soma", NOW, &expected).is_err());
}

// The deterministic fixture has only simple strings and unsigned integer fields.
// Locate the exact numeric token without depending on key order or spacing.
fn change_number(json: &str, field: &str, old: u64, new: u64) -> String {
    let key = format!("\"{}\"", field);
    assert_eq!(
        json.matches(key.as_str()).count(),
        1,
        "expected one {}",
        key
    );
    let (_, tail) = json.split_once(key.as_str()).unwrap();
    let value = tail.trim_start().strip_prefix(':').unwrap().trim_start();
    let digits = value.bytes().take_while(u8::is_ascii_digit).count();
    assert_eq!(&value[..digits], old.to_string());
    assert!(matches!(
        value[digits..].trim_start().as_bytes().first(),
        Some(b',' | b'}')
    ));
    let start = json.len() - value.len();
    let mut changed = json.to_owned();
    changed.replace_range(start..start + digits, &new.to_string());
    changed
}

#[test]
fn invalid_wire_is_rejected() {
    let expected = expected_frame("progress", 2);
    let wire = round_trip(&expected, "axon", "soma");
    let json = std::str::from_utf8(&wire).expect("wire must be UTF-8 JSON");
    let body = json.trim_end().strip_suffix('}').expect("JSON object");
    assert!(body.trim_start().starts_with('{'));

    // Mutate a known-good serialization, bypassing any sender-side validation.
    // An identical duplicate value detects parsers that silently keep either copy.
    let cases = [
        (
            "unsupported version",
            change_number(json, "v", expected.v, 3),
        ),
        ("duplicate key", format!("{},\"v\":2}}", body)),
        ("extra field", format!("{},\"extra\":0}}", body)),
        (
            "over budget",
            change_number(json, "used", expected.used, expected.budget + 1),
        ),
    ];
    for (reason, invalid) in cases {
        assert_ne!(invalid, json, "no mutation for {}", reason);
        assert!(
            invalid.len() <= MAX_BYTES,
            "oversized fixture for {}",
            reason
        );
        assert!(
            receive(invalid.as_bytes(), "axon", "soma", NOW, &expected).is_err(),
            "accepted {}",
            reason
        );
    }
}
