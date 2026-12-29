#![forbid(unsafe_code)]

use std::fs;
use std::path::PathBuf;

use axon_protocol::ProtocolVersion;
use axon_protocol::sha256_hex;
use axon_protocol::synoe_v1::{
    CommandIdempotencyGuard, GenerationGuard, HIGH_RISK_FIELDS, IdempotencyOutcome,
    ManagedDispatchOutcome, PROTECTED_PAYLOAD_KEYS, SYNOE_MAX_ENVELOPE_BYTES, SYNOE_MAX_JSON_DEPTH,
    SYNOE_MAX_PAYLOAD_BYTES, SYNOE_PROTOCOL_VERSION_V1, SYNOE_V1_SCHEMA_JSON, StopReceiptStatus,
    SynoeAuthorizationGrant, SynoeControlState, SynoeEnvelopeV1, SynoeManagedDispatcher,
    SynoeMessageCategory, SynoeV1Error, SynoeValidationContext, classify_managed_kind,
    negotiate_managed_version, synoe_v1_schema_digest, validate_state_transition,
};
use serde_json::{Map, Value, json};

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join("synoe_v1")
}

fn read_fixture(name: &str) -> String {
    fs::read_to_string(fixtures_dir().join(name))
        .unwrap_or_else(|err| panic!("failed to read fixture {name}: {err}"))
}

fn stop_grant() -> SynoeAuthorizationGrant {
    SynoeAuthorizationGrant {
        authorized: true,
        project_id: "p1".to_string(),
        session_id: "s1".to_string(),
        goal_id: "g1".to_string(),
        run_id: Some("r1".to_string()),
        task_id: "t1".to_string(),
        attempt_id: "a1".to_string(),
        allowed_kinds: vec!["stop".to_string()],
    }
}

fn make_envelope_with_exact_wire_bytes(target_bytes: usize) -> SynoeEnvelopeV1 {
    let mut env = SynoeEnvelopeV1 {
        protocol_version: 1,
        project_id: "p1".to_string(),
        session_id: "s1".to_string(),
        goal_id: "g1".to_string(),
        run_id: Some("r1".to_string()),
        task_id: "t1".to_string(),
        attempt_id: "a1".to_string(),
        command_id: "c-boundary".to_string(),
        generation: 7,
        kind: "event.size".to_string(),
        payload: Map::new(),
        schema_digest: None,
        contract_version: None,
        policy_version: None,
        emitted_at_ms: None,
        content_ref: None,
    };
    env.payload.insert("p".to_string(), json!(""));
    let base_len = serde_json::to_string(&env).expect("base serialize").len();
    assert!(
        target_bytes >= base_len,
        "target {target_bytes} < base {base_len}"
    );
    let pad = "a".repeat(target_bytes - base_len);
    env.payload.insert("p".to_string(), json!(pad));
    let actual_len = serde_json::to_string(&env).expect("padded serialize").len();
    assert_eq!(actual_len, target_bytes);
    env
}

#[test]
fn all_positive_golden_fixtures_validate_and_round_trip() {
    let positives = [
        "positive_control.json",
        "positive_event.json",
        "positive_evidence.json",
        "positive_routing.json",
        "positive_edit.json",
        "positive_stop_receipt.json",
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
        ("negative_stale_stop_gen6.json", "stale_generation"),
        ("negative_version2_stop.json", "version_mismatch"),
        ("negative_envelope_6145_bytes.json", "payload_too_large"),
        ("negative_multibyte_utf8_overflow.json", "payload_too_large"),
        (
            "negative_stop_receipt_empty_payload.json",
            "invalid_receipt_payload",
        ),
        (
            "negative_stop_receipt_missing_fields.json",
            "invalid_receipt_payload",
        ),
        (
            "negative_stop_receipt_wrong_types.json",
            "invalid_receipt_payload",
        ),
        (
            "negative_stop_receipt_unobserved_closed.json",
            "invalid_receipt_payload",
        ),
        (
            "negative_stop_receipt_gen_mismatch.json",
            "invalid_receipt_payload",
        ),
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

        if name == "negative_envelope_6145_bytes.json" {
            assert_eq!(envelope_json.len(), 6_145);
            assert_eq!(doc["expected_envelope_bytes"].as_u64(), Some(6_145));
        }
        if name == "negative_multibyte_utf8_overflow.json" {
            assert!(
                envelope_json.chars().count() < SYNOE_MAX_ENVELOPE_BYTES,
                "multibyte fixture must have char count below limit"
            );
            assert!(
                envelope_json.len() > SYNOE_MAX_ENVELOPE_BYTES,
                "multibyte fixture must exceed UTF-8 byte limit"
            );
        }

        let err = SynoeEnvelopeV1::from_json_checked(&envelope_json, ctx)
            .expect_err(&format!("fixture {name} must be rejected"));

        match (expected_tag, &err) {
            ("version_mismatch", SynoeV1Error::VersionMismatch { .. }) => {}
            ("invalid_generation", SynoeV1Error::InvalidGeneration { generation: 0 }) => {}
            ("stale_generation", SynoeV1Error::StaleGeneration { current, actual }) => {
                assert_eq!(*current, ctx.current_generation);
                assert!(*actual < *current);
            }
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
            ("invalid_receipt_payload", SynoeV1Error::InvalidReceiptPayload { .. }) => {}
            _ => panic!("fixture {name}: expected {expected_tag}, got unexpected error: {err:?}"),
        }
    }
}

#[test]
fn conflicting_replay_and_unauthorized_identity_fixtures_fail_dispatch() {
    // conflicting stop replay fixture
    let raw_conflict = read_fixture("negative_conflicting_stop_replay.json");
    let conflict_doc: Value = serde_json::from_str(&raw_conflict).expect("conflict JSON");
    let grant: SynoeAuthorizationGrant =
        serde_json::from_value(conflict_doc["grant"].clone()).expect("grant");
    let ctx = SynoeValidationContext::new(
        conflict_doc["current_generation"].as_u64().unwrap(),
        conflict_doc["now_ms"].as_u64().unwrap(),
    );
    let mut dispatcher = SynoeManagedDispatcher::new(7).unwrap();
    let first_json = serde_json::to_string(&conflict_doc["first"]).unwrap();
    let second_json = serde_json::to_string(&conflict_doc["second"]).unwrap();

    assert!(matches!(
        dispatcher.dispatch_json(&first_json, ctx, Some(&grant)),
        Ok(ManagedDispatchOutcome::Accepted {
            receipt: Some(_),
            ..
        })
    ));
    assert_eq!(dispatcher.side_effect_count(), 1);
    assert!(matches!(
        dispatcher.dispatch_json(&second_json, ctx, Some(&grant)),
        Err(SynoeV1Error::ConflictingReplay { ref command_id, .. }) if command_id == "c1"
    ));
    assert_eq!(dispatcher.side_effect_count(), 1);

    // unauthorized identity fixture
    let raw_unauth = read_fixture("negative_unauthorized_identity.json");
    let unauth_doc: Value = serde_json::from_str(&raw_unauth).expect("unauth JSON");
    let unauth_grant: SynoeAuthorizationGrant =
        serde_json::from_value(unauth_doc["grant"].clone()).expect("unauth grant");
    let unauth_ctx = SynoeValidationContext::new(
        unauth_doc["current_generation"].as_u64().unwrap(),
        unauth_doc["now_ms"].as_u64().unwrap(),
    );
    let unauth_json = serde_json::to_string(&unauth_doc["envelope"]).unwrap();
    let mut unauth_dispatcher = SynoeManagedDispatcher::new(7).unwrap();
    assert!(matches!(
        unauth_dispatcher.dispatch_json(&unauth_json, unauth_ctx, Some(&unauth_grant)),
        Err(SynoeV1Error::UnauthorizedIdentity { ref field, .. })
            if Some(field.as_str()) == unauth_doc["expected_field"].as_str()
    ));
    assert_eq!(unauth_dispatcher.side_effect_count(), 0);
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
        "schema-v1.json",
        "managed-v1-stop.json",
        "positive_control.json",
        "positive_event.json",
        "positive_evidence.json",
        "positive_routing.json",
        "positive_edit.json",
        "positive_stop_receipt.json",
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
        "negative_stale_stop_gen6.json",
        "negative_version2_stop.json",
        "negative_conflicting_stop_replay.json",
        "negative_unauthorized_identity.json",
        "negative_envelope_6145_bytes.json",
        "negative_multibyte_utf8_overflow.json",
        "negative_stop_receipt_empty_payload.json",
        "negative_stop_receipt_missing_fields.json",
        "negative_stop_receipt_wrong_types.json",
        "negative_stop_receipt_unobserved_closed.json",
        "negative_stop_receipt_gen_mismatch.json",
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
fn full_envelope_wire_byte_boundaries_6143_6144_6145_and_multibyte_utf8() {
    let ctx = SynoeValidationContext::new(7, 1_700_000_010_000);

    // 6,143 bytes passes both from_json_checked and to_json_checked.
    let env_6143 = make_envelope_with_exact_wire_bytes(6_143);
    let json_6143 = env_6143.to_json_checked().expect("6143 to_json_checked");
    assert_eq!(json_6143.len(), 6_143);
    assert_eq!(
        SynoeEnvelopeV1::from_json_checked(&json_6143, ctx).expect("6143 from_json_checked"),
        env_6143
    );

    // 6,144 bytes passes both from_json_checked and to_json_checked.
    let env_6144 = make_envelope_with_exact_wire_bytes(6_144);
    let json_6144 = env_6144.to_json_checked().expect("6144 to_json_checked");
    assert_eq!(json_6144.len(), 6_144);
    assert_eq!(
        SynoeEnvelopeV1::from_json_checked(&json_6144, ctx).expect("6144 from_json_checked"),
        env_6144
    );

    // 6,145 bytes rejected by from_json_checked, validate, and to_json_checked.
    let env_6145 = make_envelope_with_exact_wire_bytes(6_145);
    let raw_6145 = serde_json::to_string(&env_6145).unwrap();
    assert_eq!(raw_6145.len(), 6_145);
    assert_eq!(
        env_6145.to_json_checked(),
        Err(SynoeV1Error::PayloadTooLarge {
            max_bytes: SYNOE_MAX_ENVELOPE_BYTES,
            actual_bytes: 6_145,
        })
    );
    assert_eq!(
        SynoeEnvelopeV1::from_json_checked(&raw_6145, ctx),
        Err(SynoeV1Error::PayloadTooLarge {
            max_bytes: SYNOE_MAX_ENVELOPE_BYTES,
            actual_bytes: 6_145,
        })
    );
    assert_eq!(
        env_6145.validate(ctx),
        Err(SynoeV1Error::PayloadTooLarge {
            max_bytes: SYNOE_MAX_ENVELOPE_BYTES,
            actual_bytes: 6_145,
        })
    );

    // Multi-byte UTF-8 overflow: char count < 6144, UTF-8 byte len > 6144.
    let mut mb_env = env_6143;
    mb_env.payload.insert(
        "p".to_string(),
        json!("中".repeat(1_500) + &"🚀".repeat(500)),
    );
    let mb_raw = serde_json::to_string(&mb_env).unwrap();
    assert!(mb_raw.chars().count() < SYNOE_MAX_ENVELOPE_BYTES);
    assert!(mb_raw.len() > SYNOE_MAX_ENVELOPE_BYTES);
    assert!(matches!(
        SynoeEnvelopeV1::from_json_checked(&mb_raw, ctx),
        Err(SynoeV1Error::PayloadTooLarge { .. })
    ));
    assert!(matches!(
        mb_env.to_json_checked(),
        Err(SynoeV1Error::PayloadTooLarge { .. })
    ));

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

    // Whitespace-only project_id and run_id rejected.
    let blank_id = json!({
        "protocol_version": 1,
        "project_id": "   ",
        "session_id": "sess-1",
        "goal_id": "goal-1",
        "task_id": "task-1",
        "attempt_id": "att-1",
        "command_id": "cmd-blank",
        "generation": 7,
        "kind": "event.blank",
        "payload": {}
    });
    assert_eq!(
        SynoeEnvelopeV1::from_value_checked(blank_id, ctx),
        Err(SynoeV1Error::EmptyField {
            field: "project_id".to_string()
        })
    );
    let blank_run_id = json!({
        "protocol_version": 1,
        "project_id": "proj-a",
        "session_id": "sess-1",
        "goal_id": "goal-1",
        "run_id": "  \t ",
        "task_id": "task-1",
        "attempt_id": "att-1",
        "command_id": "cmd-blank-run",
        "generation": 7,
        "kind": "event.blank",
        "payload": {}
    });
    assert_eq!(
        SynoeEnvelopeV1::from_value_checked(blank_run_id, ctx),
        Err(SynoeV1Error::EmptyField {
            field: "run_id".to_string()
        })
    );
}

#[test]
fn prepare_for_stage_entry_trims_excerpts_and_protects_required_keys() {
    let ctx = SynoeValidationContext::new(7, 1_700_000_010_000);
    let mut env = make_envelope_with_exact_wire_bytes(300);
    env.payload.insert(
        "permissions".to_string(),
        json!(["read_repo", "write_owned"]),
    );
    env.payload.insert(
        "write_boundaries".to_string(),
        json!(["crates/axon-protocol"]),
    );
    env.payload
        .insert("acceptance_constraints".to_string(), json!(["no_unsafe"]));
    env.payload
        .insert("excerpt".to_string(), json!("中🚀".repeat(1_200)));

    assert!(serde_json::to_string(&env).unwrap().len() > SYNOE_MAX_ENVELOPE_BYTES);

    // Protected keys must never be accepted in trimmable_excerpt_keys.
    for protected in PROTECTED_PAYLOAD_KEYS {
        assert_eq!(
            env.prepare_for_stage_entry(&[protected]),
            Err(SynoeV1Error::ProtectedFieldTruncationForbidden {
                field: (*protected).to_string(),
            })
        );
    }

    // Trimming only the explicit non-essential excerpt fits cleanly within 6,144 UTF-8 bytes.
    let prepared = env
        .prepare_for_stage_entry(&["excerpt"])
        .expect("prepare_for_stage_entry must trim excerpt");
    let wire = prepared.to_json_checked().expect("prepared fits");
    assert!(wire.len() <= SYNOE_MAX_ENVELOPE_BYTES);
    assert_eq!(prepared.payload["permissions"], env.payload["permissions"]);
    assert_eq!(
        prepared.payload["write_boundaries"],
        env.payload["write_boundaries"]
    );
    assert_eq!(
        prepared.payload["acceptance_constraints"],
        env.payload["acceptance_constraints"]
    );
    assert!(prepared.validate(ctx).is_ok());

    // When protected fields alone exceed 6,144 UTF-8 bytes, reject with PayloadTooLarge.
    let mut huge_protected = make_envelope_with_exact_wire_bytes(300);
    huge_protected
        .payload
        .insert("permissions".to_string(), json!("perm-".repeat(1_400)));
    huge_protected
        .payload
        .insert("excerpt".to_string(), json!("small"));
    assert!(matches!(
        huge_protected.prepare_for_stage_entry(&["excerpt"]),
        Err(SynoeV1Error::PayloadTooLarge { max_bytes, actual_bytes })
            if max_bytes == SYNOE_MAX_ENVELOPE_BYTES && actual_bytes > SYNOE_MAX_ENVELOPE_BYTES
    ));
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

#[test]
fn managed_v1_stop_fixture_exact_bytes_and_full_dispatch_lifecycle() {
    let path = fixtures_dir().join("managed-v1-stop.json");
    let raw_bytes = fs::read(&path).expect("read managed-v1-stop.json bytes");
    assert!(
        !raw_bytes.starts_with(&[0xEF, 0xBB, 0xBF]),
        "fixture must not have UTF-8 BOM"
    );
    assert!(
        !matches!(raw_bytes.last(), Some(b'\n' | b'\r')),
        "fixture must not have trailing newline"
    );
    assert_eq!(raw_bytes.len(), 180, "managed-v1-stop.json byte length");
    assert_eq!(
        sha256_hex(&raw_bytes),
        "fbb868978e74d2fffe8daf4b5e29f0d1614fe1620287410e398e851d58fcdee8",
        "managed-v1-stop.json sha256"
    );

    let raw = std::str::from_utf8(&raw_bytes).expect("valid utf-8");
    let ctx = SynoeValidationContext::new(7, 1_700_000_010_000);
    let env = SynoeEnvelopeV1::from_json_checked(raw, ctx)
        .expect("managed-v1-stop.json must be accepted by from_json_checked at generation 7");
    assert_eq!(env.generation, 7);
    assert_eq!(env.run_id.as_deref(), Some("r1"));
    assert_eq!(env.kind, "stop");

    let grant = stop_grant();
    let mut dispatcher = SynoeManagedDispatcher::new(7).expect("dispatcher");

    // Missing and denied authorization rejected without side effects.
    assert_eq!(
        dispatcher.dispatch_json(raw, ctx, None),
        Err(SynoeV1Error::MissingAuthorization)
    );
    let mut denied_grant = grant.clone();
    denied_grant.authorized = false;
    assert_eq!(
        dispatcher.dispatch_json(raw, ctx, Some(&denied_grant)),
        Err(SynoeV1Error::MissingAuthorization)
    );
    assert_eq!(dispatcher.side_effect_count(), 0);
    assert_eq!(dispatcher.accepted_command_count(), 0);

    // Matching grant accepts stop and emits StopReceiptPayload.
    let outcome = dispatcher
        .dispatch_json(raw, ctx, Some(&grant))
        .expect("authorized stop accepted");
    match outcome {
        ManagedDispatchOutcome::Accepted { envelope, receipt } => {
            assert_eq!(envelope.command_id, "c1");
            assert_eq!(envelope.generation, 7);
            let receipt = receipt.expect("stop receipt");
            assert_eq!(receipt.original_command_id, "c1");
            assert_eq!(receipt.generation, 7);
            assert_eq!(
                receipt.status,
                StopReceiptStatus::AcceptedPendingVerification
            );
            assert!(!receipt.egress_closed);
            assert_eq!(receipt.stop_confirmed_at_ms, None);
            assert_eq!(receipt.in_flight_requests, None);
            assert_eq!(receipt.observer_id, None);
        }
        other => panic!("expected Accepted, got {other:?}"),
    }
    assert_eq!(dispatcher.side_effect_count(), 1);
    assert_eq!(dispatcher.accepted_command_count(), 1);

    // Exact duplicate delivery is a no-op with unchanged side-effect count.
    assert_eq!(
        dispatcher.dispatch_json(raw, ctx, Some(&grant)),
        Ok(ManagedDispatchOutcome::DuplicateNoop {
            command_id: "c1".to_string(),
            generation: 7,
        })
    );
    assert_eq!(dispatcher.side_effect_count(), 1);

    // Stale gen 6 stop rejected even with lower ctx.current_generation, and retrying does NOT
    // pollute idempotency guard (stays StaleGeneration).
    let stale_json = json!({
        "protocol_version": 1,
        "project_id": "p1",
        "session_id": "s1",
        "goal_id": "g1",
        "run_id": "r1",
        "task_id": "t1",
        "attempt_id": "a1",
        "command_id": "c-stale-brand-new",
        "generation": 6,
        "kind": "stop",
        "payload": {}
    })
    .to_string();
    let lower_ctx = SynoeValidationContext::new(1, 1_700_000_010_000);
    for _ in 0..2 {
        assert_eq!(
            dispatcher.dispatch_json(&stale_json, lower_ctx, Some(&grant)),
            Err(SynoeV1Error::StaleGeneration {
                current: 7,
                actual: 6,
            })
        );
    }
    assert_eq!(dispatcher.accepted_command_count(), 1);
    assert_eq!(dispatcher.side_effect_count(), 1);

    // Version 2 stop rejected.
    let v2_json = raw.replace("\"protocol_version\":1", "\"protocol_version\":2");
    assert!(matches!(
        dispatcher.dispatch_json(&v2_json, ctx, Some(&grant)),
        Err(SynoeV1Error::VersionMismatch { expected: 1, .. })
    ));

    // High-risk field in stop envelope rejected.
    let risk_json = raw.replace("\"payload\":{}", "\"payload\":{\"override_policy\":true}");
    assert_eq!(
        dispatcher.dispatch_json(&risk_json, ctx, Some(&grant)),
        Err(SynoeV1Error::ForbiddenHighRiskField {
            field: "override_policy".to_string(),
        })
    );

    // Unauthorized identities (project_id, run_id, task_id, kind) rejected.
    let bad_project = json!({
        "protocol_version": 1, "project_id": "p2", "session_id": "s1", "goal_id": "g1",
        "run_id": "r1", "task_id": "t1", "attempt_id": "a1", "command_id": "c-bad-p",
        "generation": 7, "kind": "stop", "payload": {}
    })
    .to_string();
    assert!(matches!(
        dispatcher.dispatch_json(&bad_project, ctx, Some(&grant)),
        Err(SynoeV1Error::UnauthorizedIdentity { ref field, .. }) if field == "project_id"
    ));
    let bad_run = raw.replace("\"run_id\":\"r1\"", "\"run_id\":\"r2\"");
    assert!(matches!(
        dispatcher.dispatch_json(&bad_run, ctx, Some(&grant)),
        Err(SynoeV1Error::UnauthorizedIdentity { ref field, .. }) if field == "run_id"
    ));
    let bad_task = raw.replace("\"task_id\":\"t1\"", "\"task_id\":\"t2\"");
    assert!(matches!(
        dispatcher.dispatch_json(&bad_task, ctx, Some(&grant)),
        Err(SynoeV1Error::UnauthorizedIdentity { ref field, .. }) if field == "task_id"
    ));
    let bad_kind = raw.replace("\"kind\":\"stop\"", "\"kind\":\"event.ok\"");
    assert!(matches!(
        dispatcher.dispatch_json(&bad_kind, ctx, Some(&grant)),
        Err(SynoeV1Error::UnauthorizedIdentity { ref field, .. }) if field == "kind"
    ));

    // Conflicting replay of c1 (modified payload, kind, or run_id) rejected.
    let conflict_payload = raw.replace("\"payload\":{}", "\"payload\":{\"force\":true}");
    assert!(matches!(
        dispatcher.dispatch_json(&conflict_payload, ctx, Some(&grant)),
        Err(SynoeV1Error::ConflictingReplay { ref command_id, .. }) if command_id == "c1"
    ));
    let mut wider_grant = grant.clone();
    wider_grant.allowed_kinds.push("event.other".to_string());
    let conflict_kind = raw.replace("\"kind\":\"stop\"", "\"kind\":\"event.other\"");
    assert!(matches!(
        dispatcher.dispatch_json(&conflict_kind, ctx, Some(&wider_grant)),
        Err(SynoeV1Error::ConflictingReplay { ref command_id, .. }) if command_id == "c1"
    ));
    let mut r2_grant = grant;
    r2_grant.run_id = Some("r2".to_string());
    let conflict_run = raw.replace("\"run_id\":\"r1\"", "\"run_id\":\"r2\"");
    assert!(matches!(
        dispatcher.dispatch_json(&conflict_run, ctx, Some(&r2_grant)),
        Err(SynoeV1Error::ConflictingReplay { ref command_id, .. }) if command_id == "c1"
    ));
    assert_eq!(dispatcher.side_effect_count(), 1);
}

#[test]
fn schema_file_digest_version_negotiation_and_kind_classification() {
    let schema_disk = read_fixture("schema-v1.json");
    assert_eq!(schema_disk, SYNOE_V1_SCHEMA_JSON);

    let schema_json: Value = serde_json::from_str(&schema_disk).expect("schema-v1.json valid JSON");
    assert_eq!(
        schema_json["$schema"].as_str(),
        Some("https://json-schema.org/draft/2020-12/schema")
    );
    assert_eq!(schema_json["additionalProperties"], json!(false));
    assert_eq!(
        schema_json["properties"]["protocol_version"]["const"],
        json!(1)
    );
    assert_eq!(
        schema_json["x-synoe-wire-metering"]["max_envelope_bytes"],
        json!(6_144)
    );

    let lf_normalized = schema_disk.replace("\r\n", "\n");
    let crlf_variant = lf_normalized.replace('\n', "\r\n");
    assert_eq!(
        sha256_hex(lf_normalized.as_bytes()),
        synoe_v1_schema_digest()
    );
    assert_eq!(
        sha256_hex(crlf_variant.replace("\r\n", "\n").as_bytes()),
        synoe_v1_schema_digest()
    );

    // schema_digest mismatch rejected.
    let ctx = SynoeValidationContext::new(7, 1_700_000_010_000);
    let mut env = make_envelope_with_exact_wire_bytes(300);
    env.schema_digest = Some("0".repeat(64));
    assert_eq!(
        env.validate(ctx),
        Err(SynoeV1Error::SchemaDigestMismatch {
            expected: synoe_v1_schema_digest(),
            actual: "0".repeat(64),
        })
    );

    // canonical_digest distinguishes run_id.
    let mut r1 = make_envelope_with_exact_wire_bytes(300);
    let mut r2 = r1.clone();
    r2.run_id = Some("r2".to_string());
    let mut r_none = r1.clone();
    r_none.run_id = None;
    r1.run_id = Some("r1".to_string());
    assert_ne!(
        r1.canonical_digest().unwrap(),
        r2.canonical_digest().unwrap()
    );
    assert_ne!(
        r1.canonical_digest().unwrap(),
        r_none.canonical_digest().unwrap()
    );

    // negotiate_managed_version.
    assert_eq!(
        negotiate_managed_version(1, 1, "1.1.2", "1.2.0"),
        Ok(ProtocolVersion::new(1, 1, 2))
    );
    assert!(matches!(
        negotiate_managed_version(2, 1, "1.1.2", "1.1.2"),
        Err(SynoeV1Error::VersionMismatch { expected: 1, .. })
    ));
    assert!(matches!(
        negotiate_managed_version(1, 1, "2.0.0", "1.1.2"),
        Err(SynoeV1Error::ContractVersionIncompatible { .. })
    ));

    // classify_managed_kind.
    assert_eq!(
        classify_managed_kind("stop"),
        Ok(SynoeMessageCategory::Stop)
    );
    assert_eq!(
        classify_managed_kind("stop_receipt"),
        Ok(SynoeMessageCategory::Receipt)
    );
    assert_eq!(
        classify_managed_kind("task_control"),
        Ok(SynoeMessageCategory::Control)
    );
    assert_eq!(
        classify_managed_kind("control.start_task"),
        Ok(SynoeMessageCategory::Control)
    );
    assert_eq!(
        classify_managed_kind("receipt.ack"),
        Ok(SynoeMessageCategory::Receipt)
    );
    assert_eq!(
        classify_managed_kind("event.task_progress"),
        Ok(SynoeMessageCategory::Event)
    );
    assert_eq!(
        classify_managed_kind("evidence.verification_receipt"),
        Ok(SynoeMessageCategory::Evidence)
    );
    assert_eq!(
        classify_managed_kind("routing.select_lane"),
        Ok(SynoeMessageCategory::Routing)
    );
    assert_eq!(
        classify_managed_kind("edit.apply_patch"),
        Ok(SynoeMessageCategory::Edit)
    );
    for bad in ["", "unknown", "control.", "event.Bad", "shell.exec"] {
        assert_eq!(
            classify_managed_kind(bad),
            Err(SynoeV1Error::UnsupportedKind {
                kind: bad.to_string(),
            })
        );
    }
}

#[test]
fn stop_receipt_with_empty_payload_is_rejected() {
    let raw = read_fixture("managed-v1-stop.json");
    let mut doc: Value = serde_json::from_str(&raw).expect("managed-v1-stop.json valid JSON");
    assert_eq!(doc["kind"].as_str(), Some("stop"));
    assert_eq!(doc["payload"], json!({}));
    doc["kind"] = json!("stop_receipt");
    let mutated = serde_json::to_string(&doc).expect("serialize mutated envelope");

    let ctx = SynoeValidationContext::new(7, 1_700_000_010_000);
    let result = SynoeEnvelopeV1::from_json_checked(&mutated, ctx);
    assert!(
        matches!(result, Err(SynoeV1Error::InvalidReceiptPayload { .. })),
        "stop_receipt with empty payload {{}} must fail with InvalidReceiptPayload, got: {result:?}"
    );
}

#[test]
fn stop_receipt_lifecycle_covers_unconfirmed_inflight_confirmed_duplicate_late_and_correlation() {
    let stop_raw = read_fixture("managed-v1-stop.json");
    let ctx = SynoeValidationContext::new(7, 1_700_000_010_000);
    let stop_only_grant = stop_grant();
    let mut receipt_grant = stop_grant();
    receipt_grant.allowed_kinds.push("stop_receipt".to_string());

    let mut dispatcher = SynoeManagedDispatcher::new(7).expect("dispatcher");

    // 1. Unconfirmed stop acceptance emits accepted_pending_verification (never fabricates closure).
    match dispatcher
        .dispatch_json(&stop_raw, ctx, Some(&receipt_grant))
        .expect("stop accepted")
    {
        ManagedDispatchOutcome::Accepted { receipt, .. } => {
            let receipt = receipt.expect("unconfirmed receipt");
            assert_eq!(receipt.original_command_id, "c1");
            assert_eq!(receipt.generation, 7);
            assert_eq!(
                receipt.status,
                StopReceiptStatus::AcceptedPendingVerification
            );
            assert!(!receipt.egress_closed);
            assert_eq!(receipt.stop_confirmed_at_ms, None);
            assert_eq!(receipt.in_flight_requests, None);
            assert_eq!(receipt.observer_id, None);
        }
        other => panic!("expected Accepted, got {other:?}"),
    }
    assert_eq!(
        dispatcher.pending_stop("c1").map(|r| r.status),
        Some(StopReceiptStatus::AcceptedPendingVerification)
    );
    assert_eq!(dispatcher.side_effect_count(), 1);

    let make_receipt_json = |cmd_id: &str,
                             _orig_cmd_id: &str,
                             project_id: &str,
                             run_id: &str,
                             task_id: &str,
                             generation: u64,
                             payload: Value| {
        json!({
            "protocol_version": 1,
            "project_id": project_id,
            "session_id": "s1",
            "goal_id": "g1",
            "run_id": run_id,
            "task_id": task_id,
            "attempt_id": "a1",
            "command_id": cmd_id,
            "generation": generation,
            "kind": "stop_receipt",
            "payload": payload,
        })
        .to_string()
    };

    // Authorization requires "stop_receipt" in allowed_kinds.
    let inflight_json = make_receipt_json(
        "rcpt-1",
        "c1",
        "p1",
        "r1",
        "t1",
        7,
        json!({
            "original_command_id": "c1",
            "generation": 7,
            "status": "egress_closed_pending_in_flight",
            "egress_closed": true,
            "stop_confirmed_at_ms": 1_700_000_011_000u64,
            "in_flight_requests": ["req-1", "req-2"],
            "observer_id": "exec-obs-1"
        }),
    );
    assert!(matches!(
        dispatcher.dispatch_json(&inflight_json, ctx, Some(&stop_only_grant)),
        Err(SynoeV1Error::UnauthorizedIdentity { ref field, .. }) if field == "kind"
    ));

    // Unmatched original_command_id rejected without side effects.
    let unmatched_json = make_receipt_json(
        "rcpt-unmatched",
        "c-unknown",
        "p1",
        "r1",
        "t1",
        7,
        json!({
            "original_command_id": "c-unknown",
            "generation": 7,
            "status": "egress_closed_confirmed",
            "egress_closed": true,
            "stop_confirmed_at_ms": 1_700_000_011_000u64,
            "in_flight_requests": [],
            "observer_id": "exec-obs-1"
        }),
    );
    assert_eq!(
        dispatcher.dispatch_json(&unmatched_json, ctx, Some(&receipt_grant)),
        Err(SynoeV1Error::UnmatchedStopReceipt {
            original_command_id: "c-unknown".to_string(),
        })
    );

    // Correlation mismatch: wrong project_id, run_id, task_id, and generation.
    let mut wrong_project_grant = receipt_grant.clone();
    wrong_project_grant.project_id = "p2".to_string();
    let mismatch_project = make_receipt_json(
        "rcpt-bad-proj",
        "c1",
        "p2",
        "r1",
        "t1",
        7,
        json!({
            "original_command_id": "c1",
            "generation": 7,
            "status": "egress_closed_confirmed",
            "egress_closed": true,
            "stop_confirmed_at_ms": 1_700_000_011_000u64,
            "in_flight_requests": [],
            "observer_id": "exec-obs-1"
        }),
    );
    assert!(matches!(
        dispatcher.dispatch_json(&mismatch_project, ctx, Some(&wrong_project_grant)),
        Err(SynoeV1Error::StopReceiptCorrelationMismatch { ref field, .. })
            if field == "project_id"
    ));

    let mut wrong_run_grant = receipt_grant.clone();
    wrong_run_grant.run_id = Some("r2".to_string());
    let mismatch_run = make_receipt_json(
        "rcpt-bad-run",
        "c1",
        "p1",
        "r2",
        "t1",
        7,
        json!({
            "original_command_id": "c1",
            "generation": 7,
            "status": "egress_closed_confirmed",
            "egress_closed": true,
            "stop_confirmed_at_ms": 1_700_000_011_000u64,
            "in_flight_requests": [],
            "observer_id": "exec-obs-1"
        }),
    );
    assert!(matches!(
        dispatcher.dispatch_json(&mismatch_run, ctx, Some(&wrong_run_grant)),
        Err(SynoeV1Error::StopReceiptCorrelationMismatch { ref field, .. }) if field == "run_id"
    ));

    let mismatch_gen = make_receipt_json(
        "rcpt-bad-gen",
        "c1",
        "p1",
        "r1",
        "t1",
        8,
        json!({
            "original_command_id": "c1",
            "generation": 8,
            "status": "egress_closed_confirmed",
            "egress_closed": true,
            "stop_confirmed_at_ms": 1_700_000_011_000u64,
            "in_flight_requests": [],
            "observer_id": "exec-obs-1"
        }),
    );
    assert!(matches!(
        dispatcher.dispatch_json(&mismatch_gen, ctx, Some(&receipt_grant)),
        Err(SynoeV1Error::StopReceiptCorrelationMismatch { ref field, .. })
            if field == "generation"
    ));
    assert_eq!(dispatcher.side_effect_count(), 1);
    assert_eq!(dispatcher.current_generation(), 7);

    // 2. Observed in-flight receipt accepted and advances status.
    match dispatcher
        .dispatch_json(&inflight_json, ctx, Some(&receipt_grant))
        .expect("in-flight receipt accepted")
    {
        ManagedDispatchOutcome::Accepted { receipt, .. } => {
            let receipt = receipt.expect("validated receipt");
            assert_eq!(
                receipt.status,
                StopReceiptStatus::EgressClosedPendingInFlight
            );
            assert!(receipt.egress_closed);
            assert_eq!(receipt.stop_confirmed_at_ms, Some(1_700_000_011_000));
            assert_eq!(
                receipt.in_flight_requests,
                Some(vec!["req-1".to_string(), "req-2".to_string()])
            );
            assert_eq!(receipt.observer_id.as_deref(), Some("exec-obs-1"));
        }
        other => panic!("expected Accepted, got {other:?}"),
    }
    assert_eq!(
        dispatcher.pending_stop("c1").map(|r| r.status),
        Some(StopReceiptStatus::EgressClosedPendingInFlight)
    );
    assert_eq!(dispatcher.side_effect_count(), 2);

    // Regression from pending-in-flight back to accepted_pending_verification rejected.
    let regressive_unconfirmed = make_receipt_json(
        "rcpt-regress-unconf",
        "c1",
        "p1",
        "r1",
        "t1",
        7,
        json!({
            "original_command_id": "c1",
            "generation": 7,
            "status": "accepted_pending_verification",
            "egress_closed": false
        }),
    );
    assert_eq!(
        dispatcher.dispatch_json(&regressive_unconfirmed, ctx, Some(&receipt_grant)),
        Err(SynoeV1Error::LateStopReceipt {
            original_command_id: "c1".to_string(),
            current_status: StopReceiptStatus::EgressClosedPendingInFlight,
            incoming_status: StopReceiptStatus::AcceptedPendingVerification,
        })
    );

    // Updated in-flight observation allowed while still pending in-flight.
    let inflight_update_json = make_receipt_json(
        "rcpt-2",
        "c1",
        "p1",
        "r1",
        "t1",
        7,
        json!({
            "original_command_id": "c1",
            "generation": 7,
            "status": "egress_closed_pending_in_flight",
            "egress_closed": true,
            "stop_confirmed_at_ms": 1_700_000_012_000u64,
            "in_flight_requests": ["req-2"],
            "observer_id": "exec-obs-1"
        }),
    );
    assert!(matches!(
        dispatcher.dispatch_json(&inflight_update_json, ctx, Some(&receipt_grant)),
        Ok(ManagedDispatchOutcome::Accepted {
            receipt: Some(ref r),
            ..
        }) if r.in_flight_requests == Some(vec!["req-2".to_string()])
    ));
    assert_eq!(dispatcher.side_effect_count(), 3);

    // 3. Confirmed egress closed with empty in_flight_requests accepted.
    let confirmed_json = make_receipt_json(
        "rcpt-3",
        "c1",
        "p1",
        "r1",
        "t1",
        7,
        json!({
            "original_command_id": "c1",
            "generation": 7,
            "status": "egress_closed_confirmed",
            "egress_closed": true,
            "stop_confirmed_at_ms": 1_700_000_013_000u64,
            "in_flight_requests": [],
            "observer_id": "exec-obs-1"
        }),
    );
    match dispatcher
        .dispatch_json(&confirmed_json, ctx, Some(&receipt_grant))
        .expect("confirmed receipt accepted")
    {
        ManagedDispatchOutcome::Accepted { receipt, .. } => {
            let receipt = receipt.expect("confirmed receipt");
            assert_eq!(receipt.status, StopReceiptStatus::EgressClosedConfirmed);
            assert!(receipt.egress_closed);
            assert_eq!(receipt.in_flight_requests, Some(vec![]));
            assert_eq!(receipt.stop_confirmed_at_ms, Some(1_700_000_013_000));
            assert_eq!(receipt.observer_id.as_deref(), Some("exec-obs-1"));
        }
        other => panic!("expected Accepted, got {other:?}"),
    }
    assert_eq!(
        dispatcher.pending_stop("c1").map(|r| r.status),
        Some(StopReceiptStatus::EgressClosedConfirmed)
    );
    assert_eq!(dispatcher.side_effect_count(), 4);

    // 4. Exact duplicate receipt is DuplicateNoop with zero state change.
    assert_eq!(
        dispatcher.dispatch_json(&confirmed_json, ctx, Some(&receipt_grant)),
        Ok(ManagedDispatchOutcome::DuplicateNoop {
            command_id: "rcpt-3".to_string(),
            generation: 7,
        })
    );
    assert_eq!(dispatcher.side_effect_count(), 4);

    // Conflicting replay on receipt command_id rejected.
    let conflict_receipt = make_receipt_json(
        "rcpt-3",
        "c1",
        "p1",
        "r1",
        "t1",
        7,
        json!({
            "original_command_id": "c1",
            "generation": 7,
            "status": "egress_closed_confirmed",
            "egress_closed": true,
            "stop_confirmed_at_ms": 1_700_000_099_000u64,
            "in_flight_requests": [],
            "observer_id": "exec-obs-2"
        }),
    );
    assert!(matches!(
        dispatcher.dispatch_json(&conflict_receipt, ctx, Some(&receipt_grant)),
        Err(SynoeV1Error::ConflictingReplay { ref command_id, .. }) if command_id == "rcpt-3"
    ));

    // 5. Late/regressive receipts after EgressClosedConfirmed rejected with LateStopReceipt.
    let late_inflight = make_receipt_json(
        "rcpt-late-inflight",
        "c1",
        "p1",
        "r1",
        "t1",
        7,
        json!({
            "original_command_id": "c1",
            "generation": 7,
            "status": "egress_closed_pending_in_flight",
            "egress_closed": true,
            "stop_confirmed_at_ms": 1_700_000_014_000u64,
            "in_flight_requests": ["req-late"],
            "observer_id": "exec-obs-1"
        }),
    );
    assert_eq!(
        dispatcher.dispatch_json(&late_inflight, ctx, Some(&receipt_grant)),
        Err(SynoeV1Error::LateStopReceipt {
            original_command_id: "c1".to_string(),
            current_status: StopReceiptStatus::EgressClosedConfirmed,
            incoming_status: StopReceiptStatus::EgressClosedPendingInFlight,
        })
    );
    let late_confirmed = make_receipt_json(
        "rcpt-late-confirmed",
        "c1",
        "p1",
        "r1",
        "t1",
        7,
        json!({
            "original_command_id": "c1",
            "generation": 7,
            "status": "egress_closed_confirmed",
            "egress_closed": true,
            "stop_confirmed_at_ms": 1_700_000_015_000u64,
            "in_flight_requests": [],
            "observer_id": "exec-obs-1"
        }),
    );
    assert_eq!(
        dispatcher.dispatch_json(&late_confirmed, ctx, Some(&receipt_grant)),
        Err(SynoeV1Error::LateStopReceipt {
            original_command_id: "c1".to_string(),
            current_status: StopReceiptStatus::EgressClosedConfirmed,
            incoming_status: StopReceiptStatus::EgressClosedConfirmed,
        })
    );
    assert_eq!(dispatcher.side_effect_count(), 4);
}

#[test]
fn stop_receipt_payload_invariants_and_schema_binding() {
    let ctx = SynoeValidationContext::new(7, 1_700_000_010_000);
    let wrap = |payload: Value| {
        json!({
            "protocol_version": 1,
            "project_id": "p1",
            "session_id": "s1",
            "goal_id": "g1",
            "run_id": "r1",
            "task_id": "t1",
            "attempt_id": "a1",
            "command_id": "rcpt-inv",
            "generation": 7,
            "kind": "stop_receipt",
            "payload": payload
        })
        .to_string()
    };

    let invalid_payloads = [
        // Unknown field
        json!({
            "original_command_id": "c1",
            "generation": 7,
            "status": "accepted_pending_verification",
            "egress_closed": false,
            "extra": 1
        }),
        // Explicit null forbidden optional keys on accepted_pending_verification
        json!({
            "original_command_id": "c1",
            "generation": 7,
            "status": "accepted_pending_verification",
            "egress_closed": false,
            "stop_confirmed_at_ms": null
        }),
        json!({
            "original_command_id": "c1",
            "generation": 7,
            "status": "accepted_pending_verification",
            "egress_closed": false,
            "in_flight_requests": null
        }),
        json!({
            "original_command_id": "c1",
            "generation": 7,
            "status": "accepted_pending_verification",
            "egress_closed": false,
            "observer_id": null
        }),
        // Present optional keys forbidden on accepted_pending_verification
        json!({
            "original_command_id": "c1",
            "generation": 7,
            "status": "accepted_pending_verification",
            "egress_closed": false,
            "observer_id": "exec-obs-1"
        }),
        // Blank observer_id / blank in_flight_requests entry
        json!({
            "original_command_id": "c1",
            "generation": 7,
            "status": "egress_closed_pending_in_flight",
            "egress_closed": true,
            "stop_confirmed_at_ms": 1_700_000_011_000u64,
            "in_flight_requests": ["  "],
            "observer_id": "exec-obs-1"
        }),
        json!({
            "original_command_id": "c1",
            "generation": 7,
            "status": "egress_closed_confirmed",
            "egress_closed": true,
            "stop_confirmed_at_ms": 1_700_000_011_000u64,
            "in_flight_requests": [],
            "observer_id": "  "
        }),
        // Pending in-flight with empty list
        json!({
            "original_command_id": "c1",
            "generation": 7,
            "status": "egress_closed_pending_in_flight",
            "egress_closed": true,
            "stop_confirmed_at_ms": 1_700_000_011_000u64,
            "in_flight_requests": [],
            "observer_id": "exec-obs-1"
        }),
        // Confirmed with non-empty list
        json!({
            "original_command_id": "c1",
            "generation": 7,
            "status": "egress_closed_confirmed",
            "egress_closed": true,
            "stop_confirmed_at_ms": 1_700_000_011_000u64,
            "in_flight_requests": ["req-1"],
            "observer_id": "exec-obs-1"
        }),
    ];

    for payload in invalid_payloads {
        let raw = wrap(payload.clone());
        let res = SynoeEnvelopeV1::from_json_checked(&raw, ctx);
        assert!(
            matches!(res, Err(SynoeV1Error::InvalidReceiptPayload { .. })),
            "expected InvalidReceiptPayload for {payload}, got {res:?}"
        );
    }

    // Verify Draft 2020-12 schema binding and rejection tags.
    let schema_json: Value = serde_json::from_str(SYNOE_V1_SCHEMA_JSON).expect("schema JSON");
    assert_eq!(
        schema_json["allOf"][0]["if"]["properties"]["kind"]["const"],
        json!("stop_receipt")
    );
    assert_eq!(
        schema_json["allOf"][0]["then"]["properties"]["payload"]["$ref"],
        json!("#/$defs/stop_receipt_payload")
    );
    let rejections = schema_json["x-synoe-deterministic-rejections"]
        .as_array()
        .expect("rejections array");
    for tag in [
        "invalid_receipt_payload",
        "unmatched_stop_receipt",
        "stop_receipt_correlation_mismatch",
        "late_stop_receipt",
    ] {
        assert!(
            rejections.iter().any(|v| v.as_str() == Some(tag)),
            "missing rejection tag {tag} in schema-v1.json"
        );
    }
}
