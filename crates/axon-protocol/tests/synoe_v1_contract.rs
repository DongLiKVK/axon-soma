#![forbid(unsafe_code)]

use std::fs;
use std::path::PathBuf;

use axon_protocol::synoe_v1::{
    CommandIdempotencyGuard, GenerationGuard, HIGH_RISK_FIELDS, IdempotencyOutcome,
    SYNOE_MAX_JSON_DEPTH, SYNOE_MAX_PAYLOAD_BYTES, SYNOE_PROTOCOL_VERSION_V1, SynoeControlState,
    SynoeEnvelopeV1, SynoeV1Error, SynoeValidationContext, synoe_v1_schema_digest,
    validate_state_transition,
};
use serde_json::{Value, json};

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join("synoe_v1")
}

fn read_fixture(name: &str) -> String {
    fs::read_to_string(fixtures_dir().join(name))
        .unwrap_or_else(|err| panic!("failed to read fixture {name}: {err}"))
}

#[test]
fn all_positive_golden_fixtures_validate_and_round_trip() {
    let positives = [
        "positive_control.json",
        "positive_event.json",
        "positive_evidence.json",
        "positive_routing.json",
        "positive_edit.json",
    ];
    let expected_digest = synoe_v1_schema_digest();
    assert_eq!(expected_digest.len(), 64);

    let ctx = SynoeValidationContext::new(1, 1_700_000_010_000);
    for name in positives {
        let raw = read_fixture(name);
        let env = SynoeEnvelopeV1::from_json_checked(&raw, ctx)
            .unwrap_or_else(|err| panic!("positive fixture {name} failed: {err}"));
        assert_eq!(env.protocol_version, SYNOE_PROTOCOL_VERSION_V1);
        assert_eq!(
            env.schema_digest.as_deref(),
            Some(expected_digest.as_str()),
            "fixture {name} schema_digest mismatch"
        );

        let re_encoded = env
            .to_json_checked()
            .unwrap_or_else(|err| panic!("re-encode {name} failed: {err}"));
        let round_tripped = SynoeEnvelopeV1::from_json_checked(&re_encoded, ctx)
            .unwrap_or_else(|err| panic!("round-trip {name} failed: {err}"));
        assert_eq!(env, round_tripped, "round-trip mismatch for {name}");
    }
}

#[test]
fn negative_fixtures_produce_expected_deterministic_rejections() {
    let rejection_cases = [
        ("negative_version_mismatch.json", "version_mismatch"),
        ("negative_zero_generation.json", "invalid_generation"),
        ("negative_stale_generation.json", "stale_generation"),
        ("negative_oversized_payload.json", "payload_too_large"),
        ("negative_deep_json.json", "json_depth_exceeded"),
        ("negative_high_risk_field.json", "forbidden_high_risk_field"),
        ("negative_expired_content_ref.json", "expired_content_ref"),
        (
            "negative_cross_project_content_ref.json",
            "cross_project_content_ref",
        ),
        (
            "negative_arbitrary_path_content_ref.json",
            "arbitrary_content_ref_path",
        ),
        ("negative_non_object_payload.json", "non_object_payload"),
        ("negative_unknown_top_level_field.json", "unknown_field"),
    ];

    for (name, expected_tag) in rejection_cases {
        let raw = read_fixture(name);
        let doc: Value = serde_json::from_str(&raw).expect("fixture wrapper must be valid JSON");
        assert_eq!(doc["expected_outcome"].as_str(), Some(expected_tag));
        let ctx = SynoeValidationContext::new(
            doc["current_generation"]
                .as_u64()
                .expect("current_generation"),
            doc["now_ms"].as_u64().expect("now_ms"),
        );
        let envelope_json = serde_json::to_string(&doc["envelope"]).expect("envelope JSON");
        let err = SynoeEnvelopeV1::from_json_checked(&envelope_json, ctx)
            .expect_err(&format!("fixture {name} must be rejected"));

        match (expected_tag, &err) {
            ("version_mismatch", SynoeV1Error::VersionMismatch { .. }) => {}
            ("invalid_generation", SynoeV1Error::InvalidGeneration { generation: 0 }) => {}
            (
                "stale_generation",
                SynoeV1Error::StaleGeneration {
                    current: 5,
                    actual: 2,
                },
            ) => {}
            (
                "payload_too_large",
                SynoeV1Error::PayloadTooLarge {
                    max_bytes,
                    actual_bytes,
                },
            ) => {
                assert_eq!(*max_bytes, SYNOE_MAX_PAYLOAD_BYTES);
                assert!(*actual_bytes > SYNOE_MAX_PAYLOAD_BYTES);
            }
            (
                "json_depth_exceeded",
                SynoeV1Error::JsonDepthExceeded {
                    max_depth,
                    actual_depth,
                },
            ) => {
                assert_eq!(*max_depth, SYNOE_MAX_JSON_DEPTH);
                assert!(*actual_depth > SYNOE_MAX_JSON_DEPTH);
            }
            ("forbidden_high_risk_field", SynoeV1Error::ForbiddenHighRiskField { field }) => {
                assert_eq!(Some(field.as_str()), doc["expected_field"].as_str());
            }
            ("expired_content_ref", SynoeV1Error::ExpiredContentRef { .. }) => {}
            ("cross_project_content_ref", SynoeV1Error::CrossProjectContentRef { .. }) => {}
            ("arbitrary_content_ref_path", SynoeV1Error::ArbitraryContentRefPath { .. }) => {}
            ("non_object_payload", SynoeV1Error::NonObjectPayload) => {}
            ("unknown_field", SynoeV1Error::UnknownField { field }) => {
                assert_eq!(Some(field.as_str()), doc["expected_field"].as_str());
            }
            _ => panic!("fixture {name}: expected {expected_tag}, got unexpected error: {err:?}"),
        }
    }
}

#[test]
fn duplicate_command_fixtures_match_idempotency_outcomes() {
    let mut guard = CommandIdempotencyGuard::new();

    for (name, expect_conflict) in [
        ("negative_duplicate_command.json", false),
        ("negative_duplicate_command_conflict.json", true),
    ] {
        let raw = read_fixture(name);
        let doc: Value = serde_json::from_str(&raw).expect("fixture JSON");
        let ctx = SynoeValidationContext::new(
            doc["current_generation"]
                .as_u64()
                .expect("current_generation"),
            doc["now_ms"].as_u64().expect("now_ms"),
        );
        let first =
            SynoeEnvelopeV1::from_json_checked(&doc["first"].to_string(), ctx).expect("first");
        let second =
            SynoeEnvelopeV1::from_json_checked(&doc["second"].to_string(), ctx).expect("second");

        assert_eq!(
            guard.check_and_record(&first).unwrap(),
            IdempotencyOutcome::Accepted
        );
        let second_outcome = guard.check_and_record(&second).unwrap();
        if expect_conflict {
            assert_eq!(
                doc["expected_outcome"].as_str(),
                Some("conflicting_payload")
            );
            assert!(matches!(
                second_outcome,
                IdempotencyOutcome::ConflictingPayload { .. }
            ));
        } else {
            assert_eq!(doc["expected_outcome"].as_str(), Some("duplicate_noop"));
            assert_eq!(second_outcome, IdempotencyOutcome::DuplicateNoop);
        }
    }
    assert_eq!(guard.len(), 2);
}

#[test]
fn every_fixture_file_in_directory_is_known() {
    let expected = [
        "positive_control.json",
        "positive_event.json",
        "positive_evidence.json",
        "positive_routing.json",
        "positive_edit.json",
        "negative_version_mismatch.json",
        "negative_zero_generation.json",
        "negative_stale_generation.json",
        "negative_oversized_payload.json",
        "negative_deep_json.json",
        "negative_high_risk_field.json",
        "negative_duplicate_command.json",
        "negative_duplicate_command_conflict.json",
        "negative_expired_content_ref.json",
        "negative_cross_project_content_ref.json",
        "negative_arbitrary_path_content_ref.json",
        "negative_non_object_payload.json",
        "negative_unknown_top_level_field.json",
    ];
    let mut found: Vec<String> = fs::read_dir(fixtures_dir())
        .expect("read fixtures dir")
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    found.sort();
    let mut exp: Vec<String> = expected.iter().map(|s| (*s).to_string()).collect();
    exp.sort();
    assert_eq!(found, exp);
}

#[test]
fn all_high_risk_fields_rejected_top_level_and_nested() {
    let ctx = SynoeValidationContext::new(1, 1_700_000_010_000);
    for field in HIGH_RISK_FIELDS {
        let top = json!({
            "protocol_version": 1,
            "project_id": "proj-a",
            "session_id": "sess-1",
            "goal_id": "goal-1",
            "task_id": "task-1",
            "attempt_id": "att-1",
            "command_id": "cmd-1",
            "generation": 1,
            "kind": "control.start_task",
            "payload": {},
            (*field): true
        });
        assert_eq!(
            SynoeEnvelopeV1::from_value_checked(top, ctx),
            Err(SynoeV1Error::ForbiddenHighRiskField {
                field: (*field).to_string()
            })
        );

        let nested = json!({
            "protocol_version": 1,
            "project_id": "proj-a",
            "session_id": "sess-1",
            "goal_id": "goal-1",
            "task_id": "task-1",
            "attempt_id": "att-1",
            "command_id": "cmd-2",
            "generation": 1,
            "kind": "control.start_task",
            "payload": { "arr": [{ (*field): "override" }] }
        });
        assert_eq!(
            SynoeEnvelopeV1::from_value_checked(nested, ctx),
            Err(SynoeV1Error::ForbiddenHighRiskField {
                field: (*field).to_string()
            })
        );
    }
}

#[test]
fn payload_size_boundary_and_trimmed_strings_and_version_types() {
    let ctx = SynoeValidationContext::new(1, 1_700_000_010_000);

    // Exact 6,144 byte payload: {"p":"<6136 bytes>"} => 6 + 6136 + 2 = 6144 bytes.
    let exact_blob = "a".repeat(SYNOE_MAX_PAYLOAD_BYTES - 8);
    let exact = json!({
        "protocol_version": 1,
        "project_id": "proj-a",
        "session_id": "sess-1",
        "goal_id": "goal-1",
        "task_id": "task-1",
        "attempt_id": "att-1",
        "command_id": "cmd-exact",
        "generation": 1,
        "kind": "event.ok",
        "payload": { "p": exact_blob }
    });
    assert!(SynoeEnvelopeV1::from_value_checked(exact, ctx).is_ok());

    // 6,145 bytes fails.
    let over_blob = "a".repeat(SYNOE_MAX_PAYLOAD_BYTES - 7);
    let over = json!({
        "protocol_version": 1,
        "project_id": "proj-a",
        "session_id": "sess-1",
        "goal_id": "goal-1",
        "task_id": "task-1",
        "attempt_id": "att-1",
        "command_id": "cmd-over",
        "generation": 1,
        "kind": "event.over",
        "payload": { "p": over_blob }
    });
    assert_eq!(
        SynoeEnvelopeV1::from_value_checked(over, ctx),
        Err(SynoeV1Error::PayloadTooLarge {
            max_bytes: SYNOE_MAX_PAYLOAD_BYTES,
            actual_bytes: SYNOE_MAX_PAYLOAD_BYTES + 1,
        })
    );

    // Non-integer protocol_version rejected.
    for bad_ver in [json!("1"), json!(1.0), json!(true), json!(0), json!(2)] {
        let env = json!({
            "protocol_version": bad_ver,
            "project_id": "proj-a",
            "session_id": "sess-1",
            "goal_id": "goal-1",
            "task_id": "task-1",
            "attempt_id": "att-1",
            "command_id": "cmd-badver",
            "generation": 1,
            "kind": "event.badver",
            "payload": {}
        });
        assert!(matches!(
            SynoeEnvelopeV1::from_value_checked(env, ctx),
            Err(SynoeV1Error::VersionMismatch { .. })
        ));
    }

    // Whitespace-only identifier rejected.
    let blank_id = json!({
        "protocol_version": 1,
        "project_id": "   ",
        "session_id": "sess-1",
        "goal_id": "goal-1",
        "task_id": "task-1",
        "attempt_id": "att-1",
        "command_id": "cmd-blank",
        "generation": 1,
        "kind": "event.blank",
        "payload": {}
    });
    assert_eq!(
        SynoeEnvelopeV1::from_value_checked(blank_id, ctx),
        Err(SynoeV1Error::EmptyField {
            field: "project_id".to_string()
        })
    );
}

#[test]
fn generation_guard_and_state_transitions() {
    assert_eq!(
        GenerationGuard::new(0),
        Err(SynoeV1Error::InvalidGeneration { generation: 0 })
    );
    let mut guard = GenerationGuard::new(2).unwrap();
    assert_eq!(guard.current(), 2);
    assert_eq!(guard.check_and_advance(2), Ok(2));
    assert_eq!(guard.check_and_advance(4), Ok(4));
    assert_eq!(
        guard.check_and_advance(3),
        Err(SynoeV1Error::StaleGeneration {
            current: 4,
            actual: 3
        })
    );
    assert_eq!(
        guard.check_and_advance(0),
        Err(SynoeV1Error::InvalidGeneration { generation: 0 })
    );

    use SynoeControlState::*;
    assert_eq!(
        validate_state_transition(Pending, Authorized),
        Ok(Authorized)
    );
    assert_eq!(validate_state_transition(Authorized, Running), Ok(Running));
    assert_eq!(
        validate_state_transition(Running, StopRequested),
        Ok(StopRequested)
    );
    assert_eq!(
        validate_state_transition(StopRequested, Stopped),
        Ok(Stopped)
    );
    assert_eq!(validate_state_transition(Running, Verifying), Ok(Verifying));
    assert_eq!(
        validate_state_transition(Verifying, PendingDelivery),
        Ok(PendingDelivery)
    );
    assert_eq!(
        validate_state_transition(PendingDelivery, Completed),
        Ok(Completed)
    );

    // Illegal jumps and post-terminal transitions.
    assert!(validate_state_transition(Pending, Running).is_err());
    assert!(validate_state_transition(Pending, Completed).is_err());
    assert!(validate_state_transition(Stopped, Running).is_err());
    assert!(validate_state_transition(Completed, Running).is_err());
    assert!(validate_state_transition(Failed, Authorized).is_err());
    assert!(validate_state_transition(Cancelled, Running).is_err());
}
