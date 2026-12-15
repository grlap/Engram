use super::*;
use crate::storage::with_writer_admission_test_policy;
use std::time::Duration as WallDuration;

fn claim(verbs: &AgentVerbs, target: &str, time: i64) {
    verbs
        .claim(
            ClaimInput {
                work_ref: target.into(),
                ttl_seconds: Some(3600),
                recover: None,
            },
            at(time),
        )
        .unwrap();
}

fn revise_title(target: &str, title: &str) -> UpdateInput {
    UpdateInput {
        work_ref: Some(target.into()),
        action: UpdateAction::Revise {
            title: Some(title.into()),
            external: None,
            clear_external: false,
            outcome: None,
            acceptance: None,
            bindings: None,
            assignee: None,
            priority: None,
            defer: None,
            kind: None,
            labels: vec![],
            unlabels: vec![],
        },
    }
}

fn assert_committed_value_has_no_fabricated_state(
    value: &serde_json::Value,
    expected_readback: &str,
) {
    assert_eq!(value["outcome"], "committed");
    assert_eq!(value["readback"], expected_readback);
    assert!(value.get("obligations").is_none());
    assert!(value.get("obligation_page").is_none());
    assert!(value.get("allowed_next").is_none());
    assert!(value.get("claim").is_none());
    assert!(value.get("receipt").is_none());
    assert!(value.get("focus_change").is_none());
    assert_eq!(value["next"], serde_json::json!([expected_readback]));
}

fn assert_no_fabricated_state(receipt: &Receipt, expected_readback: &str) {
    assert!(!receipt.owed);
    assert_committed_value_has_no_fabricated_state(&receipt.value, expected_readback);
}

#[test]
fn update_pre_core_writer_admission_refusal_remains_an_error_without_mutation() {
    crate::operation_time::with_test_lock_wait(WallDuration::from_millis(30), || {
        let (_directory, verbs, path, project) = fixture();
        let other = add(&verbs, "Held focus item", None, false, 0);
        let target = add(&verbs, "Original title", None, false, 1);
        claim(&verbs, &other, 2);
        let store = SqliteStore::open(&path).unwrap();
        let other_id = store.resolve_work_ref(&project, &other).unwrap().work_id;
        assert_eq!(
            store
                .work_session_state(&project, &SessionId("agent".into()), at(2))
                .unwrap()
                .focused_work_id,
            Some(other_id)
        );

        // Fail before acquisition 1 (begin_work_protocol_attempt) and before
        // acquisition 2 (the core revise transaction itself). Neither commits.
        for fail_on_acquisition in [1_usize, 2] {
            let blocker = rusqlite::Connection::open(&path).unwrap();
            let mut acquisition = 0_usize;
            let error = with_writer_admission_test_policy(
                Some(WallDuration::from_millis(30)),
                move || {
                    acquisition += 1;
                    if acquisition == fail_on_acquisition {
                        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
                    }
                },
                || verbs.update(revise_title(&target, "Should not commit"), at(3)),
            )
            .unwrap_err();
            let wire = crate::store_error_value(&error.error);
            assert_eq!(wire["error"]["code"], "engram_store_error");
            assert_eq!(wire["error"]["details"]["reason"], "busy_budget_exhausted");
            assert_eq!(
                wire["error"]["details"]["certainty"],
                "acquisition_not_started"
            );
            assert_eq!(
                wire["error"]["details"]["sqlite_primary_code"],
                rusqlite::ffi::SQLITE_BUSY
            );
            let shown = verbs.show(&target, at(4)).unwrap();
            assert_eq!(shown.value["status"]["work"]["title"], "Original title");
            assert_eq!(
                store.resolve_work_ref(&project, &target).unwrap().revision,
                1
            );
            assert_eq!(
                store
                    .work_session_state(&project, &SessionId("agent".into()), at(4))
                    .unwrap()
                    .focused_work_id,
                Some(other_id)
            );
        }
        assert!(store.verify_all().unwrap().is_healthy());
    });
}

#[test]
fn update_selected_unblock_post_core_failure_returns_committed_and_exact_retry_has_no_duplicate_effect()
 {
    crate::operation_time::with_test_lock_wait(WallDuration::from_millis(30), || {
        let (_directory, verbs, path, project) = fixture();
        let other = add(&verbs, "Session focus stays here", None, false, 0);
        claim(&verbs, &other, 1);
        let target = add(&verbs, "Blocked item", None, false, 2);
        verbs
            .update(
                UpdateInput {
                    work_ref: Some(target.clone()),
                    action: UpdateAction::Blocked {
                        detail: "waiting on review".into(),
                    },
                },
                at(3),
            )
            .unwrap();
        // Return session focus to `other` before testing unblock on `target`.
        claim(&verbs, &other, 4);
        let store = SqliteStore::open(&path).unwrap();
        let other_id = store.resolve_work_ref(&project, &other).unwrap().work_id;
        let target_id = store.resolve_work_ref(&project, &target).unwrap().work_id;
        let blocker_id = store
            .inspect_work(target_id, at(4))
            .unwrap()
            .blockers
            .into_iter()
            .next()
            .unwrap()
            .blocker_id;
        let selector = crate::work_service::blocker_selector::encode(&blocker_id);
        let before_revision = store.resolve_work_ref(&project, &target).unwrap().revision;

        let blocker = rusqlite::Connection::open(&path).unwrap();
        let mut acquisition = 0_usize;
        let unblock_input = || UpdateInput {
            work_ref: Some(target.clone()),
            action: UpdateAction::Unblock {
                blocker: Some(selector.clone()),
            },
        };
        let receipt = with_writer_admission_test_policy(
            Some(WallDuration::from_millis(30)),
            move || {
                acquisition += 1;
                // 1: begin_work_protocol_attempt, 2: clear_work_blocker_with_attempt,
                // 3: finish_work_protocol_attempt (protocol_result_recording).
                if acquisition == 3 {
                    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
                }
            },
            || verbs.update(unblock_input(), at(5)),
        )
        .unwrap();
        let expected_readback = format!("engram work show '{target}'");
        assert_no_fabricated_state(&receipt, &expected_readback);
        assert_eq!(receipt.value["operation"], "unblock");
        assert_eq!(receipt.value["work_ref"], target);
        assert_eq!(receipt.value["cleared_blocker"], selector);
        let committed_revision = receipt.value["revision"].as_i64().unwrap();
        assert_eq!(committed_revision, before_revision + 1);
        assert_eq!(
            receipt.value["response_unavailable"]["phase"],
            "protocol_result_recording"
        );
        assert_eq!(
            receipt.value["response_unavailable"]["error_class"],
            "busy_budget_exhausted"
        );
        // Focus did not move because focus_selection never ran.
        assert_eq!(
            store
                .work_session_state(&project, &SessionId("agent".into()), at(5))
                .unwrap()
                .focused_work_id,
            Some(other_id)
        );
        let shown = verbs.show(&target, at(6)).unwrap();
        assert_eq!(
            store.resolve_work_ref(&project, &target).unwrap().revision,
            committed_revision
        );
        assert_eq!(shown.value["blockers"].as_array().unwrap().len(), 0);
        let history_before_retry = verbs
            .show_records(
                &target,
                &ShowInput {
                    history: true,
                    ..ShowInput::default()
                },
                at(6),
            )
            .unwrap()
            .value["history"]["total"]
            .as_u64()
            .unwrap();

        // Exact retry recovers the core-committed clear without duplicate effects.
        let replayed = verbs.update(unblock_input(), at(5)).unwrap();
        assert_eq!(replayed.value["operation"], "unblock");
        assert_eq!(replayed.value["cleared_blocker"], selector);
        assert_eq!(replayed.value["blockers_remaining"], 0);
        assert_eq!(replayed.value["receipt"]["revision"], committed_revision);
        let history_after_retry = verbs
            .show_records(
                &target,
                &ShowInput {
                    history: true,
                    ..ShowInput::default()
                },
                at(6),
            )
            .unwrap()
            .value["history"]["total"]
            .as_u64()
            .unwrap();
        assert_eq!(history_after_retry, history_before_retry);
        assert!(store.verify_all().unwrap().is_healthy());
    });
}

#[test]
fn update_block_focus_selection_failure_returns_committed_blocker_without_fabricated_focus() {
    crate::operation_time::with_test_lock_wait(WallDuration::from_millis(30), || {
        let (_directory, verbs, path, project) = fixture();
        let other = add(&verbs, "Held focus", None, false, 0);
        let target = add(&verbs, "Block target", None, false, 1);
        claim(&verbs, &other, 2);
        let store = SqliteStore::open(&path).unwrap();
        let other_id = store.resolve_work_ref(&project, &other).unwrap().work_id;
        let target_id = store.resolve_work_ref(&project, &target).unwrap().work_id;

        let blocker = rusqlite::Connection::open(&path).unwrap();
        let mut acquisition = 0_usize;
        let receipt = with_writer_admission_test_policy(
            Some(WallDuration::from_millis(30)),
            move || {
                acquisition += 1;
                // 1: begin_work_protocol_attempt, 2: add_work_blocker,
                // 3: finish_work_protocol_attempt, 4: focus_work_session.
                if acquisition == 4 {
                    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
                }
            },
            || {
                verbs.update(
                    UpdateInput {
                        work_ref: Some(target.clone()),
                        action: UpdateAction::Blocked {
                            detail: "waiting on fixture".into(),
                        },
                    },
                    at(3),
                )
            },
        )
        .unwrap();
        let expected_readback = format!("engram work show '{target}'");
        assert_no_fabricated_state(&receipt, &expected_readback);
        assert_eq!(receipt.value["operation"], "block");
        assert_eq!(receipt.value["work_ref"], target);
        assert_eq!(
            receipt.value["response_unavailable"]["phase"],
            "focus_selection"
        );
        assert_eq!(
            receipt.value["response_unavailable"]["error_class"],
            "busy_budget_exhausted"
        );
        let reported_selector = receipt.value["blocker"].as_str().unwrap().to_owned();
        let blockers = store.inspect_work(target_id, at(4)).unwrap().blockers;
        assert_eq!(blockers.len(), 1);
        assert_eq!(
            crate::work_service::blocker_selector::encode(&blockers[0].blocker_id),
            reported_selector
        );
        assert_eq!(
            store
                .work_session_state(&project, &SessionId("agent".into()), at(4))
                .unwrap()
                .focused_work_id,
            Some(other_id)
        );
        assert!(store.verify_all().unwrap().is_healthy());
    });
}

#[test]
fn update_reject_and_detach_post_core_failures_report_actual_durable_identity_and_retry() {
    crate::operation_time::with_test_lock_wait(WallDuration::from_millis(30), || {
        let (_directory, verbs, path, project) = fixture();
        let store = SqliteStore::open(&path).unwrap();
        let parent = add(&verbs, "Parent item", None, false, 0);
        let child = add(&verbs, "Required child", Some(&parent), false, 1);

        // Reject fails at protocol_result_recording and replays cleanly on exact retry.
        let reject_input = || UpdateInput {
            work_ref: Some(child.clone()),
            action: UpdateAction::Reject {
                reason: "scope superseded".into(),
            },
        };
        let blocker = rusqlite::Connection::open(&path).unwrap();
        let mut acquisition = 0_usize;
        let receipt = with_writer_admission_test_policy(
            Some(WallDuration::from_millis(30)),
            move || {
                acquisition += 1;
                if acquisition == 3 {
                    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
                }
            },
            || verbs.update(reject_input(), at(2)),
        )
        .unwrap();
        let expected_readback = format!("engram work show '{child}'");
        assert_no_fabricated_state(&receipt, &expected_readback);
        assert_eq!(receipt.value["operation"], "reject");
        assert_eq!(receipt.value["work_ref"], child);
        assert_eq!(receipt.value["lifecycle"], "cancelled");
        assert_eq!(receipt.value["parent_ref"], parent);
        assert_eq!(receipt.value["required_child_waived"], true);
        let rejected_revision = receipt.value["revision"].as_i64().unwrap();
        assert_eq!(
            receipt.value["response_unavailable"]["phase"],
            "protocol_result_recording"
        );
        let replayed = verbs.update(reject_input(), at(2)).unwrap();
        assert_eq!(replayed.value["operation"], "reject");
        assert_eq!(replayed.value["receipt"]["revision"], rejected_revision);

        // Detach a stranded optional child beneath a completed parent and fail
        // at protocol_result_recording; committed identity names the new root.
        let stranded_parent = add(&verbs, "Completed parent", None, false, 3);
        let stranded_child = add(&verbs, "Stranded child", Some(&stranded_parent), true, 4);
        claim(&verbs, &stranded_parent, 5);
        verbs
            .done(
                DoneInput {
                    work_ref: Some(stranded_parent.clone()),
                    summary: Some("parent delivered".into()),
                    ..DoneInput::default()
                },
                at(6),
            )
            .unwrap();
        let blocker = rusqlite::Connection::open(&path).unwrap();
        let mut acquisition = 0_usize;
        let detached = with_writer_admission_test_policy(
            Some(WallDuration::from_millis(30)),
            move || {
                acquisition += 1;
                if acquisition == 3 {
                    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
                }
            },
            || {
                verbs.update(
                    UpdateInput {
                        work_ref: Some(stranded_child.clone()),
                        action: UpdateAction::Detach {
                            reason: "continue independently".into(),
                        },
                    },
                    at(7),
                )
            },
        )
        .unwrap();
        let new_root = detached.value["work_ref"].as_str().unwrap().to_owned();
        assert_ne!(new_root, stranded_child);
        let detach_readback = format!("engram work show '{new_root}'");
        assert_no_fabricated_state(&detached, &detach_readback);
        assert_eq!(detached.value["operation"], "detach");
        assert_eq!(detached.value["revision"], 1);
        assert_eq!(detached.value["lifecycle"], "open");
        assert_eq!(
            detached.value["response_unavailable"]["phase"],
            "protocol_result_recording"
        );
        let root_view = verbs.show(&new_root, at(8)).unwrap();
        assert_eq!(root_view.value["status"]["work"]["title"], "Stranded child");
        assert_eq!(
            store
                .resolve_work_ref(&project, &new_root)
                .unwrap()
                .revision,
            1
        );
        assert!(store.verify_all().unwrap().is_healthy());
    });
}

#[test]
fn update_revise_post_core_failure_and_explicit_key_retry_preserve_one_revision() {
    crate::operation_time::with_test_lock_wait(WallDuration::from_millis(30), || {
        let (_directory, verbs, path, project) = fixture();
        let store = SqliteStore::open(&path).unwrap();
        let target = add(&verbs, "Initial title", None, false, 0);

        let blocker = rusqlite::Connection::open(&path).unwrap();
        let mut acquisition = 0_usize;
        let receipt = with_writer_admission_test_policy(
            Some(WallDuration::from_millis(30)),
            move || {
                acquisition += 1;
                if acquisition == 3 {
                    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
                }
            },
            || verbs.update(revise_title(&target, "Revised via word"), at(1)),
        )
        .unwrap();
        let expected_readback = format!("engram work show '{target}'");
        assert_no_fabricated_state(&receipt, &expected_readback);
        assert_eq!(receipt.value["operation"], "revise");
        assert_eq!(receipt.value["work_ref"], target);
        assert_eq!(receipt.value["revision"], 2);
        assert_eq!(
            receipt.value["response_unavailable"]["phase"],
            "protocol_result_recording"
        );
        let shown = verbs.show(&target, at(2)).unwrap();
        assert_eq!(shown.value["status"]["work"]["title"], "Revised via word");
        assert_eq!(
            store.resolve_work_ref(&project, &target).unwrap().revision,
            2
        );

        // Explicit-key service update failing at protocol_result_recording
        // replays the single committed revision on exact retry without bumping again.
        let explicit_patch = || WorkUpdateInput::Revise {
            patch: WorkRevisionPatch {
                acceptance_bindings: None,
                external_ref: None,
                clear_external: false,
                title: Some("Revised once with key".into()),
                outcome: None,
                acceptance: None,
                kind: None,
                priority: None,
                labels: None,
                add_labels: vec![],
                remove_labels: vec![],
                assigned_to: None,
                clear_assignment: false,
                deferred_until: None,
                clear_deferral: false,
                evaluation_mode: None,
                clear_evaluation_mode: false,
            },
            idempotency_key: "explicit-revise-key".into(),
        };
        let blocker = rusqlite::Connection::open(&path).unwrap();
        let mut acquisition = 0_usize;
        let err = with_writer_admission_test_policy(
            Some(WallDuration::from_millis(30)),
            move || {
                acquisition += 1;
                if acquisition == 3 {
                    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
                }
            },
            || {
                verbs
                    .service
                    .work_update_on(Some(&target), explicit_patch(), at(3))
            },
        )
        .unwrap_err();
        assert!(matches!(err, StoreError::WorkWriterAdmissionRefused { .. }));

        let replayed = verbs
            .service
            .work_update_on(Some(&target), explicit_patch(), at(3))
            .unwrap();
        assert_eq!(replayed.operation, "revise");
        assert_eq!(replayed.receipt.revision, 3);
        let shown = verbs.show(&target, at(4)).unwrap();
        assert_eq!(
            shown.value["status"]["work"]["title"],
            "Revised once with key"
        );
        assert_eq!(
            store.resolve_work_ref(&project, &target).unwrap().revision,
            3
        );
        assert!(store.verify_all().unwrap().is_healthy());
    });
}

#[test]
fn update_bare_unblock_post_core_failure_and_replay_report_cleared_blocker() {
    crate::operation_time::with_test_lock_wait(WallDuration::from_millis(30), || {
        let (_directory, verbs, path, project) = fixture();
        let store = SqliteStore::open(&path).unwrap();
        let other = add(&verbs, "Held focus item", None, false, 0);
        claim(&verbs, &other, 1);
        let other_id = store.resolve_work_ref(&project, &other).unwrap().work_id;

        // Bare `--unblock` failing at protocol_result_recording reports the
        // exact cleared blocker selector even though the caller omitted it.
        let target = add(&verbs, "Bare unblock target", None, false, 2);
        verbs
            .update(
                UpdateInput {
                    work_ref: Some(target.clone()),
                    action: UpdateAction::Blocked {
                        detail: "single active blocker".into(),
                    },
                },
                at(3),
            )
            .unwrap();
        claim(&verbs, &other, 4);
        let target_id = store.resolve_work_ref(&project, &target).unwrap().work_id;
        let blocker_id = store
            .inspect_work(target_id, at(4))
            .unwrap()
            .blockers
            .into_iter()
            .next()
            .unwrap()
            .blocker_id;
        let selector = crate::work_service::blocker_selector::encode(&blocker_id);
        let before_revision = store.resolve_work_ref(&project, &target).unwrap().revision;

        let blocker = rusqlite::Connection::open(&path).unwrap();
        let mut acquisition = 0_usize;
        let receipt = with_writer_admission_test_policy(
            Some(WallDuration::from_millis(30)),
            move || {
                acquisition += 1;
                if acquisition == 3 {
                    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
                }
            },
            || {
                verbs.update(
                    UpdateInput {
                        work_ref: Some(target.clone()),
                        action: UpdateAction::Unblock { blocker: None },
                    },
                    at(5),
                )
            },
        )
        .unwrap();
        let expected_readback = format!("engram work show '{target}'");
        assert_no_fabricated_state(&receipt, &expected_readback);
        assert_eq!(receipt.value["operation"], "unblock");
        assert_eq!(receipt.value["work_ref"], target);
        assert_eq!(receipt.value["cleared_blocker"], selector);
        assert_eq!(receipt.value["revision"], before_revision + 1);
        assert_eq!(
            receipt.value["response_unavailable"]["phase"],
            "protocol_result_recording"
        );
        assert_eq!(
            store
                .work_session_state(&project, &SessionId("agent".into()), at(5))
                .unwrap()
                .focused_work_id,
            Some(other_id)
        );

        // Keyed bare unblock failing at focus_selection preserves cleared_blocker
        // on both the initial call and a subsequent attempt.result replay.
        let second = add(&verbs, "Replay unblock target", None, false, 6);
        verbs
            .update(
                UpdateInput {
                    work_ref: Some(second.clone()),
                    action: UpdateAction::Blocked {
                        detail: "replayed bare blocker".into(),
                    },
                },
                at(7),
            )
            .unwrap();
        claim(&verbs, &other, 8);
        let second_id = store.resolve_work_ref(&project, &second).unwrap().work_id;
        let second_blocker_id = store
            .inspect_work(second_id, at(8))
            .unwrap()
            .blockers
            .into_iter()
            .next()
            .unwrap()
            .blocker_id;
        let second_selector = crate::work_service::blocker_selector::encode(&second_blocker_id);
        let keyed_bare_unblock = || WorkUpdateInput::Unblock {
            blocker_id: None,
            idempotency_key: "bare-unblock-replay-key".into(),
        };

        let blocker = rusqlite::Connection::open(&path).unwrap();
        let mut acquisition = 0_usize;
        let first_degraded = with_writer_admission_test_policy(
            Some(WallDuration::from_millis(30)),
            move || {
                acquisition += 1;
                // 1: begin_attempt, 2: clear_blocker, 3: finish_attempt, 4: focus_selection.
                if acquisition == 4 {
                    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
                }
            },
            || {
                verbs.service.work_update_or_committed_value(
                    Some(&second),
                    keyed_bare_unblock(),
                    at(9),
                )
            },
        )
        .unwrap();
        let second_readback = format!("engram work show '{second}'");
        assert_committed_value_has_no_fabricated_state(&first_degraded, &second_readback);
        assert_eq!(first_degraded["cleared_blocker"], second_selector);
        assert_eq!(
            first_degraded["response_unavailable"]["phase"],
            "focus_selection"
        );

        let blocker = rusqlite::Connection::open(&path).unwrap();
        let mut acquisition = 0_usize;
        let replay_degraded = with_writer_admission_test_policy(
            Some(WallDuration::from_millis(30)),
            move || {
                acquisition += 1;
                // 1: begin_attempt (returns existing attempt.result), 2: focus_selection.
                if acquisition == 2 {
                    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
                }
            },
            || {
                verbs.service.work_update_or_committed_value(
                    Some(&second),
                    keyed_bare_unblock(),
                    at(9),
                )
            },
        )
        .unwrap();
        assert_committed_value_has_no_fabricated_state(&replay_degraded, &second_readback);
        assert_eq!(replay_degraded["cleared_blocker"], second_selector);
        assert_eq!(
            replay_degraded["response_unavailable"]["phase"],
            "focus_selection"
        );
        assert!(store.verify_all().unwrap().is_healthy());
    });
}

#[test]
fn update_release_and_waive_required_child_post_core_failures_preserve_durable_identity() {
    crate::operation_time::with_test_lock_wait(WallDuration::from_millis(30), || {
        let (_directory, verbs, path, project) = fixture();
        let store = SqliteStore::open(&path).unwrap();

        // Release with explicit reason failing at protocol_result_recording
        // returns actual claim_id, claim_fence, and waiver_recorded.
        let claimed_ref = add(&verbs, "Claimed item for release", None, false, 0);
        claim(&verbs, &claimed_ref, 1);
        let claimed_id = store
            .resolve_work_ref(&project, &claimed_ref)
            .unwrap()
            .work_id;
        let live_claim = store
            .current_work_claim(claimed_id)
            .unwrap()
            .expect("live claim");
        let blocker = rusqlite::Connection::open(&path).unwrap();
        let mut acquisition = 0_usize;
        let released = with_writer_admission_test_policy(
            Some(WallDuration::from_millis(30)),
            move || {
                acquisition += 1;
                if acquisition == 3 {
                    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
                }
            },
            || {
                verbs.update(
                    UpdateInput {
                        work_ref: Some(claimed_ref.clone()),
                        action: UpdateAction::Release {
                            reason: Some("handing back after diagnosis".into()),
                        },
                    },
                    at(2),
                )
            },
        )
        .unwrap();
        let release_readback = format!("engram work show '{claimed_ref}'");
        assert_no_fabricated_state(&released, &release_readback);
        assert_eq!(released.value["operation"], "release");
        assert_eq!(released.value["work_ref"], claimed_ref);
        assert_eq!(
            released.value["claim_id"],
            serde_json::json!(live_claim.claim_id)
        );
        // `release_work` advances the claim fence by 1 on release.
        assert_eq!(released.value["claim_fence"], live_claim.fence + 1);
        assert_eq!(released.value["waiver_recorded"], true);
        assert_eq!(
            released.value["response_unavailable"]["phase"],
            "protocol_result_recording"
        );

        // WaiveRequiredChild failing at focus_selection preserves waived_child
        // and waived_child_revision both on initial commit and on replay.
        let parent = add(&verbs, "Parent awaiting child", None, false, 3);
        let child = add(&verbs, "Disposed required child", Some(&parent), false, 4);
        verbs
            .update(
                UpdateInput {
                    work_ref: Some(child.clone()),
                    action: UpdateAction::Cancel {
                        reason: "superseded by parent design".into(),
                    },
                },
                at(5),
            )
            .unwrap();
        let child_item = store.resolve_work_ref(&project, &child).unwrap();
        claim(&verbs, &parent, 6);
        let waive_input = || WorkUpdateInput::WaiveRequiredChild {
            child: child.clone(),
            reason: "child cancelled with approval".into(),
            idempotency_key: "waive-child-replay-key".into(),
        };

        let blocker = rusqlite::Connection::open(&path).unwrap();
        let mut acquisition = 0_usize;
        let first_waiver = with_writer_admission_test_policy(
            Some(WallDuration::from_millis(30)),
            move || {
                acquisition += 1;
                // 1: begin_attempt, 2: waive_required_child, 3: finish_attempt, 4: focus_selection.
                if acquisition == 4 {
                    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
                }
            },
            || {
                verbs
                    .service
                    .work_update_or_committed_value(Some(&parent), waive_input(), at(7))
            },
        )
        .unwrap();
        let parent_readback = format!("engram work show '{parent}'");
        assert_committed_value_has_no_fabricated_state(&first_waiver, &parent_readback);
        assert_eq!(first_waiver["operation"], "waive_required_child");
        assert_eq!(first_waiver["work_ref"], parent);
        assert_eq!(
            first_waiver["waived_child"],
            serde_json::json!(child_item.work_id)
        );
        assert_eq!(first_waiver["waived_child_revision"], child_item.revision);
        assert_eq!(
            first_waiver["response_unavailable"]["phase"],
            "focus_selection"
        );

        // Replaying the completed attempt when focus_selection fails again
        // still recovers waived_child and waived_child_revision.
        let blocker = rusqlite::Connection::open(&path).unwrap();
        let mut acquisition = 0_usize;
        let replayed_waiver = with_writer_admission_test_policy(
            Some(WallDuration::from_millis(30)),
            move || {
                acquisition += 1;
                if acquisition == 2 {
                    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
                }
            },
            || {
                verbs
                    .service
                    .work_update_or_committed_value(Some(&parent), waive_input(), at(7))
            },
        )
        .unwrap();
        assert_committed_value_has_no_fabricated_state(&replayed_waiver, &parent_readback);
        assert_eq!(
            replayed_waiver["waived_child"],
            serde_json::json!(child_item.work_id)
        );
        assert_eq!(
            replayed_waiver["waived_child_revision"],
            child_item.revision
        );

        // Clean replay returns the full WorkUpdateResult with child work_id intact.
        let settled = verbs
            .service
            .work_update_or_committed_value(Some(&parent), waive_input(), at(7))
            .unwrap();
        assert_eq!(settled["operation"], "waive_required_child");
        assert_eq!(
            settled["receipt"]["result"]["work_id"],
            serde_json::json!(child_item.work_id)
        );
        assert_eq!(
            settled["receipt"]["result"]["work_revision"],
            child_item.revision
        );
        assert!(store.verify_all().unwrap().is_healthy());
    });
}

#[test]
fn core_update_reopen_post_core_failure_returns_committed_run_identity_and_replays_once() {
    crate::operation_time::with_test_lock_wait(WallDuration::from_millis(30), || {
        let (_directory, verbs, path, project) = fixture();
        let store = SqliteStore::open(&path).unwrap();
        let target = add(&verbs, "Completed item to reopen", None, false, 0);
        claim(&verbs, &target, 1);
        verbs
            .done(
                DoneInput {
                    work_ref: Some(target.clone()),
                    summary: Some("initial run done".into()),
                    ..DoneInput::default()
                },
                at(2),
            )
            .unwrap();
        let target_id = store.resolve_work_ref(&project, &target).unwrap().work_id;
        assert_eq!(
            store.get_work_item(target_id).unwrap().lifecycle,
            WorkLifecycle::Completed
        );

        let reopen_input = || WorkUpdateInput::Reopen {
            reason: "post-release regression found".into(),
            idempotency_key: "core-reopen-key".into(),
        };

        // Pre-core refusal before reopen_work commits remains an error and
        // leaves the item completed.
        let blocker = rusqlite::Connection::open(&path).unwrap();
        let mut acquisition = 0_usize;
        let pre_core_err = with_writer_admission_test_policy(
            Some(WallDuration::from_millis(30)),
            move || {
                acquisition += 1;
                if acquisition == 2 {
                    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
                }
            },
            || {
                verbs
                    .service
                    .work_update_or_committed_value(Some(&target), reopen_input(), at(3))
            },
        )
        .unwrap_err();
        assert!(matches!(
            pre_core_err,
            StoreError::WorkWriterAdmissionRefused { .. }
        ));
        assert_eq!(
            store.get_work_item(target_id).unwrap().lifecycle,
            WorkLifecycle::Completed
        );

        // Post-core failure at protocol_result_recording returns committed
        // success with the new WorkRun identity (run_id + generation) and does
        // not mislabel the run's revision (1) as the work item's revision.
        let blocker = rusqlite::Connection::open(&path).unwrap();
        let mut acquisition = 0_usize;
        let committed = with_writer_admission_test_policy(
            Some(WallDuration::from_millis(30)),
            move || {
                acquisition += 1;
                if acquisition == 3 {
                    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
                }
            },
            || {
                verbs
                    .service
                    .work_update_or_committed_value(Some(&target), reopen_input(), at(4))
            },
        )
        .unwrap();
        let expected_readback = format!("engram work show '{target}'");
        assert_committed_value_has_no_fabricated_state(&committed, &expected_readback);
        assert_eq!(committed["operation"], "reopen");
        assert_eq!(committed["work_ref"], target);
        assert_eq!(committed["generation"], 2);
        assert!(committed.get("revision").is_none());
        assert_eq!(
            committed["response_unavailable"]["phase"],
            "protocol_result_recording"
        );
        assert_eq!(
            committed["response_unavailable"]["error_class"],
            "busy_budget_exhausted"
        );
        let reopened_item = store.get_work_item(target_id).unwrap();
        assert_eq!(reopened_item.lifecycle, WorkLifecycle::Open);
        let active_run_id = reopened_item.active_run_id.expect("reopened run");
        assert_eq!(committed["run_id"], serde_json::json!(active_run_id));
        assert_eq!(store.get_work_run(active_run_id).unwrap().generation, 2);

        // Exact retry replays the single reopened run without bumping generation.
        let replayed = verbs
            .service
            .work_update_or_committed_value(Some(&target), reopen_input(), at(4))
            .unwrap();
        assert_eq!(replayed["operation"], "reopen");
        assert_eq!(
            replayed["receipt"]["result"]["run_id"],
            serde_json::json!(active_run_id)
        );
        assert_eq!(replayed["receipt"]["result"]["generation"], 2);
        assert_eq!(
            store.get_work_item(target_id).unwrap().active_run_id,
            Some(active_run_id)
        );
        assert!(store.verify_all().unwrap().is_healthy());
    });
}

#[test]
fn core_update_keyless_claim_and_next_ready_post_core_failures_return_committed_and_keep_renewal() {
    crate::operation_time::with_test_lock_wait(WallDuration::from_millis(30), || {
        let (_directory, verbs, path, project) = fixture();
        let store = SqliteStore::open(&path).unwrap();
        let other = add(&verbs, "Held session focus", None, false, 0);
        let target = add(&verbs, "Keyless claim target", None, false, 1);
        claim(&verbs, &other, 2);
        let other_id = store.resolve_work_ref(&project, &other).unwrap().work_id;

        // Keyless Claim failing at focus_selection returns committed claim
        // identity without moving focus, and repeating it still renews.
        let target_id = store.resolve_work_ref(&project, &target).unwrap().work_id;
        let keyless_claim = || WorkUpdateInput::Claim {
            ttl_seconds: Some(600),
            recovery_reason: None,
            idempotency_key: String::new(),
        };

        let blocker = rusqlite::Connection::open(&path).unwrap();
        let mut acquisition = 0_usize;
        let claimed = with_writer_admission_test_policy(
            Some(WallDuration::from_millis(30)),
            move || {
                acquisition += 1;
                // 1: claim_work_with_basis, 2: focus_work_session.
                if acquisition == 2 {
                    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
                }
            },
            || {
                verbs
                    .service
                    .work_update_or_committed_value(Some(&target), keyless_claim(), at(3))
            },
        )
        .unwrap();
        let target_readback = format!("engram work show '{target}'");
        assert_committed_value_has_no_fabricated_state(&claimed, &target_readback);
        assert_eq!(claimed["operation"], "claim");
        assert_eq!(claimed["work_ref"], target);
        assert_eq!(claimed["response_unavailable"]["phase"], "focus_selection");
        let live_claim = store
            .current_work_claim(target_id)
            .unwrap()
            .expect("committed claim");
        assert_eq!(claimed["claim_id"], serde_json::json!(live_claim.claim_id));
        assert_eq!(claimed["claim_fence"], live_claim.fence);
        assert_eq!(
            store
                .work_session_state(&project, &SessionId("agent".into()), at(3))
                .unwrap()
                .focused_work_id,
            Some(other_id)
        );

        // Keyless renewal semantics remain intact on repeat at a later time.
        let renewed = verbs
            .service
            .work_update_or_committed_value(Some(&target), keyless_claim(), at(10))
            .unwrap();
        assert_eq!(renewed["operation"], "claim");
        let renewed_claim = store
            .current_work_claim(target_id)
            .unwrap()
            .expect("renewed claim");
        assert_eq!(renewed_claim.claim_id, live_claim.claim_id);
        assert!(renewed_claim.expires_at > live_claim.expires_at);

        // Keyless ClaimNextReady failing at focus_selection reports the
        // selected child's short_ref and claim identity rather than the parent.
        let parent = add(&verbs, "Parent with ready child", None, false, 11);
        let child = add(&verbs, "First ready child", Some(&parent), false, 12);
        claim(&verbs, &other, 13);
        let child_id = store.resolve_work_ref(&project, &child).unwrap().work_id;
        let keyless_next_ready = || WorkUpdateInput::ClaimNextReady {
            ttl_seconds: Some(600),
            recovery_reason: None,
            idempotency_key: String::new(),
        };

        let blocker = rusqlite::Connection::open(&path).unwrap();
        let mut acquisition = 0_usize;
        let selected = with_writer_admission_test_policy(
            Some(WallDuration::from_millis(30)),
            move || {
                acquisition += 1;
                // 1: claim_next_ready_child, 2: focus_work_session.
                if acquisition == 2 {
                    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
                }
            },
            || {
                verbs.service.work_update_or_committed_value(
                    Some(&parent),
                    keyless_next_ready(),
                    at(14),
                )
            },
        )
        .unwrap();
        let child_readback = format!("engram work show '{child}'");
        assert_committed_value_has_no_fabricated_state(&selected, &child_readback);
        assert_eq!(selected["operation"], "claim_next_ready");
        assert_eq!(selected["work_ref"], child);
        assert_eq!(selected["response_unavailable"]["phase"], "focus_selection");
        let child_claim = store
            .current_work_claim(child_id)
            .unwrap()
            .expect("committed child claim");
        assert_eq!(
            selected["claim_id"],
            serde_json::json!(child_claim.claim_id)
        );
        assert_eq!(selected["claim_fence"], child_claim.fence);
        assert_eq!(
            store
                .work_session_state(&project, &SessionId("agent".into()), at(14))
                .unwrap()
                .focused_work_id,
            Some(other_id)
        );

        // Keyless next-ready renewal semantics also remain intact after the
        // degraded focus failure: repeating renews the same child claim.
        let renewed_next_ready = verbs
            .service
            .work_update_or_committed_value(Some(&parent), keyless_next_ready(), at(20))
            .unwrap();
        assert_eq!(renewed_next_ready["operation"], "claim_next_ready");
        assert_eq!(renewed_next_ready["receipt"]["work_ref"], child);
        assert_eq!(renewed_next_ready["receipt"]["result"]["renewed"], true);
        let renewed_child_claim = store
            .current_work_claim(child_id)
            .unwrap()
            .expect("renewed child claim");
        assert_eq!(renewed_child_claim.claim_id, child_claim.claim_id);
        assert!(renewed_child_claim.expires_at > child_claim.expires_at);
        assert!(store.verify_all().unwrap().is_healthy());
    });
}
