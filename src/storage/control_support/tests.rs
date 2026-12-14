use chrono::{TimeDelta, TimeZone};

use super::*;
use crate::storage::{
    control_policy_version_load_count, reset_control_policy_version_load_count, test_support::*,
};
use crate::*;

use crate::{DevelopmentNoopRedactor, domain::ProjectPolicyEpoch};

#[test]
fn policy_operation_result_enforces_the_canonical_byte_limit() {
    let now = Utc.timestamp_millis_opt(1_700_000_000_000).unwrap();
    let mut store = SqliteStore::open_in_memory().unwrap();
    let intent = CanonicalObject::freeze(&"result-size-boundary").unwrap();
    let transaction = store.connection.transaction().unwrap();
    // A JSON string adds two quote bytes to this ASCII payload.
    let at_limit = "x".repeat(MAX_CONTROL_POLICY_OPERATION_RESULT_BYTES - 2);
    assert_eq!(
        crate::canonical::canonical_bytes(&at_limit).unwrap().len(),
        MAX_CONTROL_POLICY_OPERATION_RESULT_BYTES
    );
    SqliteStore::persist_control_policy_operation(
        &transaction,
        "set_obligation_rule_set",
        "at-result-limit",
        &intent,
        &at_limit,
        now,
    )
    .expect("exact limit is admitted");
    let over_limit = format!("{at_limit}x");
    let error = SqliteStore::persist_control_policy_operation(
        &transaction,
        "set_obligation_rule_set",
        "over-result-limit",
        &intent,
        &over_limit,
        now,
    )
    .expect_err("one byte over the limit refuses");
    assert!(matches!(
        error,
        StoreError::InvalidControlProjection(message)
            if message == format!(
                "control policy operation result exceeds the {MAX_CONTROL_POLICY_OPERATION_RESULT_BYTES}-byte canonical limit"
            )
    ));
    let keys = transaction
        .prepare("SELECT idempotency_key FROM control_policy_operation_results")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(keys, ["at-result-limit"]);
    transaction.commit().unwrap();
    assert_projection_bytes(
        &store,
        "SELECT result_json FROM control_policy_operation_results
         WHERE operation = 'set_obligation_rule_set' AND idempotency_key = ?1",
        ["at-result-limit"],
        &at_limit,
    );
    crate::canonical::reset_canonical_parse_count();
    let replayed = SqliteStore::replay_control_policy_operation::<String>(
        &store.connection,
        "set_obligation_rule_set",
        "at-result-limit",
        &intent,
    )
    .expect("exact limit is replayable");
    assert_eq!(replayed, Some(at_limit));
    assert_eq!(
        crate::canonical::canonical_parse_count(),
        1,
        "matching replay must parse only result_json without pre-parsing intent_json"
    );

    // Simulate an oversized stored result to exercise the read-side guard
    // independently of the write-side refusal above.
    store
        .connection
        .execute(
            "UPDATE control_policy_operation_results SET result_json = ?1
             WHERE operation = 'set_obligation_rule_set' AND idempotency_key = ?2",
            params![
                crate::canonical::canonical_bytes(&over_limit).unwrap(),
                "at-result-limit"
            ],
        )
        .unwrap();
    let error = SqliteStore::replay_control_policy_operation::<String>(
        &store.connection,
        "set_obligation_rule_set",
        "at-result-limit",
        &intent,
    )
    .expect_err("one byte over the limit refuses replay too");
    assert!(matches!(
        error,
        StoreError::InvalidControlProjection(message)
            if message.starts_with("control policy operation result ")
                && message.ends_with(" exceeds its canonical byte limit")
    ));

    // Differing valid intent returns ControlOperationIdempotencyConflict.
    let other_intent = CanonicalObject::freeze(&serde_json::json!({
        "operation": "set_obligation_rule_set",
        "key": "different",
    }))
    .unwrap();
    let conflict = SqliteStore::replay_control_policy_operation::<String>(
        &store.connection,
        "set_obligation_rule_set",
        "at-result-limit",
        &other_intent,
    )
    .expect_err("differing valid intent must report idempotency conflict");
    assert!(matches!(
        conflict,
        StoreError::ControlOperationIdempotencyConflict { operation, key }
            if operation == "set_obligation_rule_set" && key == "at-result-limit"
    ));

    // Malformed stored intent JSON still fails with StoreError::Json ahead of
    // ControlOperationIdempotencyConflict, preserving exact refusal ordering.
    store
        .connection
        .execute(
            "UPDATE control_policy_operation_results SET intent_json = CAST('not-json' AS BLOB)
             WHERE operation = 'set_obligation_rule_set' AND idempotency_key = ?1",
            ["at-result-limit"],
        )
        .unwrap();
    let malformed = SqliteStore::replay_control_policy_operation::<String>(
        &store.connection,
        "set_obligation_rule_set",
        "at-result-limit",
        &intent,
    )
    .expect_err("malformed stored intent JSON must fail with Json before conflict");
    assert!(matches!(malformed, StoreError::Json(_)));
}

#[test]
fn live_control_policy_load_is_bounded_independently_of_history_depth() {
    let now = Utc.timestamp_millis_opt(1_700_000_000_000).unwrap();
    let mut store = SqliteStore::open_in_memory().expect("store");
    let mut active = store
        .control_diagnostics()
        .expect("initial diagnostics")
        .active_policy;
    for epoch in 2_i64..=51 {
        let rules = if epoch % 2 == 0 {
            crate::domain::ObligationRuleSet {
                schema_version: crate::OBLIGATION_RULE_SET_SCHEMA_VERSION,
                rules: Vec::new(),
            }
        } else {
            crate::control::builtin_obligation_rule_set()
        };
        let receipt = store
            .set_obligation_rule_set(
                &rules,
                &actor("policy-load-admin"),
                &format!("policy-load-{epoch}"),
                Some(&active),
                now + TimeDelta::milliseconds(epoch),
                &DevelopmentNoopRedactor,
            )
            .expect("extend policy history");
        assert_eq!(receipt.policy_epoch, ProjectPolicyEpoch(epoch));
        active = receipt.active_policy;
    }

    reset_control_policy_version_load_count();
    let loaded = SqliteStore::load_active_control_policy(&store.connection).unwrap();
    assert_eq!(loaded.policy_id, active);
    assert_eq!(control_policy_version_load_count(), 1);
}

/// The control policy head reads the state row, the version it selects and
/// whether a later version exists. A policy change committed between those
/// reads must not make the head look stale: the read stays on the policy it
/// began with.
#[test]
fn the_control_policy_head_reads_its_state_and_history_from_one_commit() {
    let directory = crate::test_support::temp_home().expect("temporary store directory");
    let database = directory.path().join("policy-race.db");
    let now = Utc.timestamp_millis_opt(1_700_000_000_000).unwrap();
    let mut writer = SqliteStore::open(&database).expect("advisory store");
    let reader = SqliteStore::open(&database).expect("reader store");
    let (before, _, _) = SqliteStore::load_control_policy_head(&reader.connection).expect("before");
    let read = crate::storage::concurrent_commit::read_across_a_concurrent_commit(
        &reader,
        |reader| SqliteStore::load_control_policy_head(&reader.connection),
        &["FROM control_policy_versions WHERE policy_epoch > ?1"],
        move || {
            writer
                .set_obligation_rule_set(
                    &crate::domain::ObligationRuleSet {
                        schema_version: crate::OBLIGATION_RULE_SET_SCHEMA_VERSION,
                        rules: Vec::new(),
                    },
                    &actor("policy-race-admin"),
                    "policy-race",
                    None,
                    now,
                    &DevelopmentNoopRedactor,
                )
                .map(|_| ())
                .map_err(|error| error.to_string())
        },
    );
    let (read, _, _) = read.expect("one commit state, no false inconsistency");
    assert_eq!(read.epoch, before.epoch);
    assert_eq!(read.policy_id, before.policy_id);
    let (after, _, _) = SqliteStore::load_control_policy_head(&reader.connection).expect("after");
    assert_eq!(after.epoch, ProjectPolicyEpoch(before.epoch.0 + 1));
}

#[test]
fn control_policy_version_load_reports_eof_ahead_of_field_type_error() {
    let store = SqliteStore::open_in_memory().expect("store");
    let active = store
        .control_diagnostics()
        .expect("initial diagnostics")
        .active_policy;
    crate::canonical::reset_canonical_parse_count();
    let (policy, _authority) =
        SqliteStore::load_control_policy_version(&store.connection, &active).expect("valid load");
    assert_eq!(
        crate::canonical::canonical_parse_count(),
        2,
        "valid policy version load parses policy and authority once each"
    );

    let truncated_wrong_type = br#"{"schema_version":"wrong","#;
    let store_authority = SqliteStore::open_in_memory().expect("store");
    let active_authority = store_authority
        .control_diagnostics()
        .expect("initial diagnostics")
        .active_policy;
    let (policy_for_authority, _) =
        SqliteStore::load_control_policy_version(&store_authority.connection, &active_authority)
            .expect("valid load");
    store_authority
        .connection
        .execute(
            "UPDATE objects SET canonical_json = ?1 WHERE object_id = ?2",
            params![
                truncated_wrong_type.as_slice(),
                policy_for_authority.authority.as_str()
            ],
        )
        .unwrap();
    let authority_error =
        SqliteStore::load_control_policy_version(&store_authority.connection, &active_authority)
            .expect_err("truncated authority row must fail");
    assert!(
        matches!(authority_error, StoreError::Json(ref error) if error.is_eof()),
        "expected syntax-first EOF for truncated authority row, got {authority_error:?}"
    );

    store
        .connection
        .execute(
            "UPDATE objects SET canonical_json = ?1 WHERE object_id = ?2",
            params![truncated_wrong_type.as_slice(), active.as_str()],
        )
        .unwrap();
    store
        .connection
        .execute(
            "UPDATE control_policy_versions SET policy_json = ?1 WHERE policy_id = ?2",
            params![truncated_wrong_type.as_slice(), active.as_str()],
        )
        .unwrap();
    let policy_error = SqliteStore::load_control_policy_version(&store.connection, &active)
        .expect_err("truncated policy row must fail");
    assert!(
        matches!(policy_error, StoreError::Json(ref error) if error.is_eof()),
        "expected syntax-first EOF for truncated policy row (authority {}), got {policy_error:?}",
        policy.authority
    );
}
