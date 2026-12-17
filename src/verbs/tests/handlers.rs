use super::*;

#[test]
fn live_verb_inputs_refuse_the_retired_fingerprint_key() {
    let source_id = serde_json::json!({
        "commit": "a".repeat(40),
        "tree": "b".repeat(40),
        "git_delta": {"sha256": "c".repeat(64), "dirty": false, "gitlinks": []}
    });
    let mut evaluate = serde_json::json!({
        "mode": "same_session", "acceptance_basis": 1, "evidence_basis": 1,
        "verdicts": [], "source_id": &source_id,
    });
    let mut done = serde_json::json!({"source_id": source_id});
    assert!(serde_json::from_value::<EvaluateInput>(evaluate.clone()).is_ok());
    assert!(serde_json::from_value::<DoneInput>(done.clone()).is_ok());

    evaluate["source_fingerprint"] = serde_json::json!("retired");
    done["source_fingerprint"] = serde_json::json!("retired");
    assert!(serde_json::from_value::<EvaluateInput>(evaluate).is_err());
    assert!(serde_json::from_value::<DoneInput>(done).is_err());
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one deterministic focus-race scenario covers the exact-target agent words"
)]
fn explicit_agent_words_keep_their_resolved_target_after_focus_changes() {
    let directory = crate::test_support::temp_home().expect("temporary directory");
    let database = directory.path().join("engram.sqlite3");
    let project = ProjectId("agent-verb-explicit-targets".into());
    let session = SessionId("shared-agent-session".into());
    let service = Arc::new(LocalWorkService::new(
        database.clone(),
        project.clone(),
        "agent".into(),
        session.clone(),
        Some("agent-verb-target-test".into()),
    ));
    let create = |title: &str, key: &str| match service
        .work_propose(root_input(title, key), at(0))
        .expect("root")
    {
        WorkProposeResult::Root { work, .. } => work,
        WorkProposeResult::Decomposition(_) | WorkProposeResult::Plan(_) => panic!("expected root"),
    };
    let target = create("Exact target", "exact-target");
    let other = create("Concurrent focus", "concurrent-focus");
    let handoff_target = create("Exact handoff", "exact-handoff");
    let verbs = AgentVerbs::with_shared_service(service.clone(), "agent".into(), session.clone());
    let race_running = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let race_barrier = Arc::new(std::sync::Barrier::new(2));
    let race_started = Arc::new(std::sync::Barrier::new(2));
    let focus_racer = LocalWorkService::new(
        database.clone(),
        project.clone(),
        "agent".into(),
        session.clone(),
        Some("agent-verb-target-test".into()),
    );
    let raced_ref = other.short_ref.clone();
    let thread_running = race_running.clone();
    let thread_barrier = race_barrier.clone();
    let thread_started = race_started.clone();
    let focus_thread = std::thread::spawn(move || {
        thread_barrier.wait();
        focus_racer
            .select_work(&raced_ref, at(2))
            .expect("initial same-session focus race");
        let mut switches = 1_usize;
        thread_started.wait();
        while thread_running.load(std::sync::atomic::Ordering::Acquire) && switches < 10_000 {
            focus_racer
                .select_work(&raced_ref, at(2))
                .expect("same-session focus race");
            switches += 1;
            std::thread::yield_now();
        }
        switches
    });
    race_barrier.wait();
    race_started.wait();

    verbs
        .claim(
            ClaimInput {
                work_ref: target.short_ref.clone(),
                ttl_seconds: Some(300),
                recover: None,
            },
            at(1),
        )
        .expect("claim remains on exact target");
    assert_eq!(
        SqliteStore::open(&database)
            .expect("store")
            .current_work_claim(target.work_id)
            .expect("target claim")
            .expect("live target claim")
            .work_id,
        target.work_id
    );
    assert!(
        SqliteStore::open(&database)
            .expect("store")
            .current_work_claim(other.work_id)
            .expect("other claim")
            .is_none()
    );

    let note = NoteInput {
        decision: false,
        status: false,
        work_ref: Some(target.short_ref.clone()),
        text: "one atomic note capture".into(),
        refs: vec!["test:exact-note".into()],
    };
    let first_note = verbs.note(&note, at(3)).expect("note exact target");
    let replayed_note = verbs.note(&note, at(4)).expect("replay exact note");
    assert_eq!(
        first_note.value["checkpoint"],
        replayed_note.value["checkpoint"]
    );
    assert_eq!(
        first_note.value["evidence"],
        replayed_note.value["evidence"]
    );
    let target_run = target.active_run_id.expect("target run");
    let store = SqliteStore::open(&database).expect("store");
    let evidence = store
        .work_run_evidence(target_run)
        .expect("target evidence");
    assert_eq!(evidence.len(), 1);
    let checkpoint_hash = ObjectId::from_stored(
        first_note.value["checkpoint"]
            .as_str()
            .expect("checkpoint hash")
            .to_owned(),
    )
    .expect("valid checkpoint hash");
    let checkpoint = store
        .get::<crate::WorkCheckpoint>(&checkpoint_hash)
        .expect("checkpoint read")
        .expect("checkpoint");
    assert_eq!(checkpoint.work_id, target.work_id);
    assert_eq!(checkpoint.evidence, evidence);
    let observed = store
        .work_run_evidence(other.active_run_id.expect("other run"))
        .expect("other evidence");
    assert!(observed.is_empty(), "{observed:?}");

    verbs
        .done(
            DoneInput {
                source_id: None,
                landing: None,
                links: Vec::new(),
                link_basis: None,
                work_ref: Some(target.short_ref.clone()),
                summary: Some("exact target completed".into()),
                note: None,
            },
            at(5),
        )
        .expect("completion remains on exact target");
    assert_eq!(
        service
            .inspect_work(&target.work_id.0.to_string(), at(6))
            .expect("target view")
            .status
            .work
            .lifecycle,
        WorkLifecycle::Completed
    );
    assert_eq!(
        service
            .inspect_work(&other.work_id.0.to_string(), at(6))
            .expect("other view")
            .status
            .work
            .lifecycle,
        WorkLifecycle::Open
    );

    verbs
        .claim(
            ClaimInput {
                work_ref: handoff_target.short_ref.clone(),
                ttl_seconds: Some(300),
                recover: None,
            },
            at(7),
        )
        .expect("claim handoff target");
    verbs
        .handoff(
            HandoffInput {
                work_ref: Some(handoff_target.short_ref.clone()),
                action: HandoffAction::Offer {
                    to: "peer-session".into(),
                    summary: Some("handoff the exact item".into()),
                    ttl_seconds: Some(300),
                },
            },
            at(8),
        )
        .expect("offer remains on exact target");
    race_running.store(false, std::sync::atomic::Ordering::Release);
    assert!(focus_thread.join().expect("focus race thread") > 0);
    let peer_session = SessionId("peer-session".into());
    let peer_service = Arc::new(LocalWorkService::new(
        database.clone(),
        project.clone(),
        "agent".into(),
        peer_session.clone(),
        Some("agent-verb-target-test".into()),
    ));
    let peer = AgentVerbs::with_shared_service(peer_service, "agent".into(), peer_session.clone());
    let peer_race_running = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let peer_race_barrier = Arc::new(std::sync::Barrier::new(2));
    let peer_race_started = Arc::new(std::sync::Barrier::new(2));
    let peer_focus_racer = LocalWorkService::new(
        database.clone(),
        project,
        "agent".into(),
        peer_session.clone(),
        Some("agent-verb-target-test".into()),
    );
    let peer_raced_ref = other.short_ref.clone();
    let thread_running = peer_race_running.clone();
    let thread_barrier = peer_race_barrier.clone();
    let thread_started = peer_race_started.clone();
    let peer_focus_thread = std::thread::spawn(move || {
        thread_barrier.wait();
        peer_focus_racer
            .select_work(&peer_raced_ref, at(9))
            .expect("initial peer same-session focus race");
        let mut switches = 1_usize;
        thread_started.wait();
        while thread_running.load(std::sync::atomic::Ordering::Acquire) && switches < 10_000 {
            peer_focus_racer
                .select_work(&peer_raced_ref, at(9))
                .expect("peer same-session focus race");
            switches += 1;
            std::thread::yield_now();
        }
        switches
    });
    peer_race_barrier.wait();
    peer_race_started.wait();
    peer.handoff(
        HandoffInput {
            work_ref: Some(handoff_target.short_ref.clone()),
            action: HandoffAction::Accept,
        },
        at(10),
    )
    .expect("accept remains on exact target");
    peer_race_running.store(false, std::sync::atomic::Ordering::Release);
    assert!(peer_focus_thread.join().expect("peer focus race thread") > 0);
    let accepted = SqliteStore::open(&database)
        .expect("store")
        .current_work_claim(handoff_target.work_id)
        .expect("handoff claim")
        .expect("accepted claim");
    assert_eq!(accepted.work_id, handoff_target.work_id);
    assert_eq!(accepted.holder, peer_session);
    assert!(
        SqliteStore::open(&database)
            .expect("store")
            .current_work_claim(other.work_id)
            .expect("other claim")
            .is_none()
    );
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one end-to-end test keeps admission, raw JSON, framed text, and Unicode terminal-safety assertions on the same stored body"
)]
fn project_memory_full_shape_refuses_early_and_uses_the_bounded_shared_envelope() {
    let directory = crate::test_support::temp_home().expect("temporary directory");
    let database = directory.path().join("engram.sqlite3");
    let project = ProjectId("project-memory-verb-envelope".into());
    let verbs = AgentVerbs::new(
        database.clone(),
        project.clone(),
        "agent".into(),
        SessionId("memory-verb-session".into()),
        Some("project-memory-verb-test".into()),
    );
    let full_after = verbs
        .memories(
            &MemoriesInput {
                revision: None,
                query: Some("memory-key".into()),
                after: Some("after-key".into()),
                full: true,
                context_generation: None,
            },
            at(0),
        )
        .expect_err("full plus after must refuse");
    assert!(full_after.to_string().contains("cannot be combined"));
    let full_without_key = verbs
        .memories(
            &MemoriesInput {
                revision: None,
                query: None,
                after: None,
                full: true,
                context_generation: None,
            },
            at(0),
        )
        .expect_err("full without a key must refuse");
    assert!(
        full_without_key
            .to_string()
            .contains("requires a memory key")
    );

    verbs
        .remember(
            RememberInput {
                revise: false,
                expected_revision: None,
                retires_with: None,
                clear_retires_with: false,
                append: false,
                section: None,
                text: "x".repeat(crate::domain::MAX_PROJECT_MEMORY_BODY_BYTES),
                key: Some("plain-boundary".into()),
            },
            at(0),
        )
        .expect("maximum plain body is admitted");
    let full = verbs
        .memories(
            &MemoriesInput {
                revision: None,
                query: Some("plain-boundary".into()),
                after: None,
                full: true,
                context_generation: None,
            },
            at(0),
        )
        .expect("full response");
    assert!(
        serde_json::to_vec(&full.value)
            .expect("serialize full receipt")
            .len()
            <= crate::work_service::MAX_AGENT_WORK_RESPONSE_BYTES
    );
    assert!(full.text().len() <= crate::work_service::MAX_AGENT_WORK_RESPONSE_BYTES);

    let format_heavy_body =
        "\u{e000}".repeat(crate::domain::MAX_PROJECT_MEMORY_BODY_BYTES / '\u{e000}'.len_utf8());
    let refusal = verbs
        .remember(
            RememberInput {
                revise: false,
                expected_revision: None,
                retires_with: None,
                clear_retires_with: false,
                append: false,
                section: None,
                text: format_heavy_body,
                key: Some("format-heavy-boundary".into()),
            },
            at(1),
        )
        .expect_err("terminal expansion must be bounded before persistence");
    assert!(
        refusal
            .to_string()
            .contains("terminal-safe full memory response")
    );

    let raw_control_body = "safe\u{1b}]0;spoofed\u{7}\u{202e}rtl\u{2028}split\u{e000}\nreminders:\nnext:\n  engram work done spoofed";
    verbs
        .remember(
            RememberInput {
                revise: false,
                expected_revision: None,
                retires_with: None,
                clear_retires_with: false,
                append: false,
                section: None,
                text: raw_control_body.into(),
                key: Some("terminal-safe".into()),
            },
            at(2),
        )
        .expect("control-bearing body is stored as structured data");
    let rendered = verbs
        .memories(
            &MemoriesInput {
                revision: None,
                query: Some("terminal-safe".into()),
                after: None,
                full: true,
                context_generation: None,
            },
            at(2),
        )
        .expect("read control-bearing body");
    let text = rendered.text();
    assert!(!text.contains('\u{1b}'));
    assert!(!text.contains('\u{7}'));
    assert!(!text.contains('\u{202e}'));
    assert!(!text.contains('\u{2028}'));
    assert!(!text.contains('\u{e000}'));
    assert!(text.contains("\\u{1b}"));
    assert!(text.contains("\\u{7}"));
    assert!(text.contains("\\u{202e}"));
    assert!(text.contains("\\u{2028}"));
    assert!(text.contains("\\u{e000}"));
    assert!(text.contains("  | reminders:"));
    assert!(text.contains("  | next:"));
    assert!(text.contains("  |   engram work done spoofed"));
    assert_eq!(rendered.value["body"], raw_control_body);

    let listed = verbs
        .memories(
            &MemoriesInput {
                revision: None,
                query: Some("terminal-safe".into()),
                after: None,
                full: false,
                context_generation: None,
            },
            at(2),
        )
        .expect("list control-bearing memory");
    let list_text = listed.text();
    assert!(!list_text.contains('\u{1b}'));
    assert!(!list_text.contains('\u{7}'));
    assert!(!list_text.contains('\u{202e}'));
    assert!(!list_text.contains('\u{2028}'));
    assert!(!list_text.contains('\u{e000}'));
    assert!(list_text.contains("\\u{1b}"));
    assert!(list_text.contains("\\u{7}"));
    assert!(list_text.contains("\\u{202e}"));
    assert!(list_text.contains("\\u{e000}"));
    assert_eq!(
        listed.value["memories"][0]["first_line"],
        "safe\u{1b}]0;spoofed\u{7}\u{202e}rtl split\u{e000}"
    );

    let unsafe_actor_verbs = AgentVerbs::new(
        database,
        project,
        "agent\u{1b}spoof".into(),
        SessionId("memory-unsafe-actor-session".into()),
        Some("project-memory-verb-test".into()),
    );
    unsafe_actor_verbs
        .remember(
            RememberInput {
                revise: false,
                expected_revision: None,
                retires_with: None,
                clear_retires_with: false,
                append: false,
                section: None,
                text: "Actor labels are escaped at the receipt boundary.".into(),
                key: Some("unsafe-actor-label".into()),
            },
            at(3),
        )
        .expect("store unsafe asserted actor as structured attribution");
    let unsafe_actor_list = unsafe_actor_verbs
        .memories(
            &MemoriesInput {
                revision: None,
                query: Some("unsafe-actor-label".into()),
                after: None,
                full: false,
                context_generation: None,
            },
            at(3),
        )
        .expect("render unsafe asserted actor");
    let unsafe_actor_text = unsafe_actor_list.text();
    assert!(!unsafe_actor_text.contains('\u{1b}'));
    assert!(unsafe_actor_text.contains("agent\\u{1b}spoof"));
    assert_eq!(
        unsafe_actor_list.value["memories"][0]["actor_id"],
        "agent\u{1b}spoof"
    );
}

#[test]
fn project_memory_listing_sheds_escape_heavy_rows_without_skipping_a_blank_query_page() {
    let directory = crate::test_support::temp_home().expect("temporary directory");
    let verbs = AgentVerbs::new(
        directory.path().join("engram.sqlite3"),
        ProjectId("project-memory-list-budget".into()),
        "agent".into(),
        SessionId("memory-list-budget-session".into()),
        Some("project-memory-list-budget-test".into()),
    );
    for index in 0..20 {
        verbs
            .remember(
                RememberInput {
                    revise: false,
                    expected_revision: None,
                    retires_with: None,
                    clear_retires_with: false,
                    append: false,
                    section: None,
                    text: "\u{7}".repeat(160),
                    key: Some(format!("escape-heavy-{index:02}")),
                },
                at(i64::from(index)),
            )
            .expect("store escape-heavy preview");
    }

    let mut receipt = verbs
        .memories(
            &MemoriesInput {
                revision: None,
                query: Some(" \t ".into()),
                ..MemoriesInput::default()
            },
            at(20),
        )
        .expect("fit project-memory listing");
    assert!(
        receipt.value["memories"]
            .as_array()
            .is_some_and(|rows| rows.len() < 20)
    );
    assert_eq!(receipt.value["omitted_count"], 0);
    assert!(receipt.value["next_after"].is_string());
    let mut seen = Vec::new();
    loop {
        assert!(
            serde_json::to_vec(&receipt.value)
                .expect("serialize fitted list")
                .len()
                <= crate::work_service::MAX_AGENT_WORK_RESPONSE_BYTES
        );
        assert!(receipt.text().len() <= crate::work_service::MAX_AGENT_WORK_RESPONSE_BYTES);
        seen.extend(
            receipt.value["memories"]
                .as_array()
                .expect("memory rows")
                .iter()
                .map(|row| row["key"].as_str().expect("memory key").to_owned()),
        );
        let Some(after) = receipt.value["next_after"].as_str() else {
            break;
        };
        receipt = verbs
            .memories(
                &MemoriesInput {
                    revision: None,
                    after: Some(after.to_owned()),
                    ..MemoriesInput::default()
                },
                at(20),
            )
            .expect("continue shed listing");
    }
    seen.sort();
    seen.dedup();
    assert_eq!(
        seen,
        (0..20)
            .map(|index| format!("escape-heavy-{index:02}"))
            .collect::<Vec<_>>()
    );
}

#[test]
fn completion_recovery_reminder_names_each_disposed_child_lifecycle() {
    let child = WorkId(uuid::Uuid::from_u128(1));
    for (lifecycle, word) in [
        (WorkLifecycle::Cancelled, "cancelled"),
        (WorkLifecycle::Superseded, "superseded"),
    ] {
        let recovery = crate::WorkCompletionRecovery {
            cause: crate::WorkCompletionRecoveryCause::RequiredChildUnsealed { child },
            item: crate::WorkReferenceCandidate {
                work_id: child,
                short_ref: "w-000000000001".into(),
                title: "Disposed child".into(),
                lifecycle,
            },
            command: "engram work update w-000000000002 --waive w-000000000001 --reason \"why\""
                .into(),
            deciding_observation: None,
            source: None,
            open_obligation_check: None,
        };
        assert_eq!(
            completion_recovery_reminder(
                &recovery,
                true,
                &crate::verbs::handlers::EvaluationRemedy::default(),
                crate::argument_names::ArgumentNames::Cli,
            ),
            format!(
                "required child w-000000000001 \"Disposed child\" is {word} without a completion seal or waiver"
            )
        );
    }
}

// A bound pass on a check of another source is stale at `done`; the reminder
// names the cause and the two ways out: a rerun, and a declaration in the
// form the host reports.
#[test]
fn completion_recovery_reminder_names_the_verification_source_remedy() {
    let work = WorkId(uuid::Uuid::from_u128(3));
    let recovery = crate::WorkCompletionRecovery {
        cause: crate::WorkCompletionRecoveryCause::AcceptanceEvaluationStale {
            reason: crate::AcceptanceStaleReason::VerificationSource,
        },
        item: crate::WorkReferenceCandidate {
            work_id: work,
            short_ref: "w-000000000003".into(),
            title: "Bound item".into(),
            lifecycle: WorkLifecycle::Open,
        },
        command: "engram work show w-000000000003 --notes --gates".into(),
        deciding_observation: None,
        source: None,
        open_obligation_check: None,
    };
    assert_eq!(
        completion_recovery_reminder(
            &recovery,
            false,
            &crate::verbs::handlers::EvaluationRemedy::default(),
            crate::argument_names::ArgumentNames::Cli,
        ),
        "w-000000000003 acceptance evaluation is stale (verification_source): a pass on a bound criterion cites a check that ran on another source than the one evaluated, or before a later change to it; run the check on the current source, then evaluate again citing it, declaring the source revision the host reports"
    );
}

// A stale evaluation decided by a change the host observed without admission
// is named as that barrier, never as a content mutation, and the observation
// follows with the two revisions compared: here the same revision.
#[test]
fn completion_recovery_reminder_names_the_unadmitted_change_as_a_barrier() {
    let work = WorkId(uuid::Uuid::from_u128(5));
    let observation = crate::storage::DecidingObservation {
        observation: crate::ObjectId::from_canonical_bytes(b"late report"),
        position: 95,
        source_changed: true,
        admitted: false,
        workspace: Some("C:/work/tree".into()),
        revision: Some("content-v1:same".into()),
        root_generation: Some(563),
        reporting_session: crate::SessionId("runner".into()),
        observed_at: None,
        recorded_at: {
            use chrono::TimeZone as _;
            chrono::Utc
                .with_ymd_and_hms(2026, 10, 6, 9, 52, 18)
                .single()
                .expect("fixed time")
        },
        evaluated_revision: Some("content-v1:same".into()),
        evaluated_revision_declared: true,
    };
    let recovery = crate::WorkCompletionRecovery {
        cause: crate::WorkCompletionRecoveryCause::AcceptanceEvaluationStale {
            reason: crate::AcceptanceStaleReason::UnadmittedChange,
        },
        item: crate::WorkReferenceCandidate {
            work_id: work,
            short_ref: "w-000000000005".into(),
            title: "Late report item".into(),
            lifecycle: WorkLifecycle::Open,
        },
        command: "engram work show w-000000000005 --notes --gates".into(),
        deciding_observation: Some(Box::new(observation.clone())),
        source: None,
        open_obligation_check: None,
    };
    let reminder = completion_recovery_reminder(
        &recovery,
        false,
        &crate::verbs::handlers::EvaluationRemedy::default(),
        crate::argument_names::ArgumentNames::Cli,
    );
    assert!(
        reminder.starts_with(
            "w-000000000005 acceptance evaluation is stale (unadmitted_change): a source change the host observed without admission was recorded after the evaluation's cut, and whatever revision it reports, the declared one included, the evaluation's checks did not follow it; request a fresh acceptance evaluation of the current source, then retry done. The deciding source record is a source change the host observed without admission, at run-feed position 95:"
        ),
        "{reminder}"
    );
    assert!(
        reminder.contains("the evaluation declared revision content-v1:same, the same revision;"),
        "{reminder}"
    );
    assert!(!reminder.contains("mutation"), "{reminder}");
    assert_eq!(observation.revisions_compared(), "the same revision");
}

// A stale identity names both of its causes and gives the remedy a missing
// evaluation of the task would get: a marked same-session task is evaluated
// again by its holder, which an independent-only remedy would forbid.
#[test]
fn completion_recovery_reminder_names_the_identity_remedy_for_the_task() {
    use crate::domain::AcceptanceEvaluationMode as Mode;
    let work = WorkId(uuid::Uuid::from_u128(4));
    let recovery = crate::WorkCompletionRecovery {
        cause: crate::WorkCompletionRecoveryCause::AcceptanceEvaluationStale {
            reason: crate::AcceptanceStaleReason::Identity,
        },
        item: crate::WorkReferenceCandidate {
            work_id: work,
            short_ref: "w-000000000004".into(),
            title: "Evaluated item".into(),
            lifecycle: WorkLifecycle::Open,
        },
        command: "engram work show w-000000000004 --notes --gates".into(),
        deciding_observation: None,
        source: None,
        open_obligation_check: None,
    };
    let cause = "w-000000000004 acceptance evaluation is stale (identity): its independent evaluator has since held this run, or the record lacks a session or execution identity its mode requires, or carries one admission refuses";
    for (remedy, mark, admitted) in [
        (
            crate::verbs::handlers::EvaluationRemedy {
                mark: Some(Mode::SameSession),
                admitted: vec![Mode::SameSession],
            },
            Some(Mode::SameSession),
            vec![Mode::SameSession],
        ),
        (
            crate::verbs::handlers::EvaluationRemedy {
                mark: None,
                admitted: vec![Mode::SameSession, Mode::IndependentSession],
            },
            None,
            vec![Mode::SameSession, Mode::IndependentSession],
        ),
    ] {
        assert_eq!(
            completion_recovery_reminder(
                &recovery,
                false,
                &remedy,
                crate::argument_names::ArgumentNames::Cli,
            ),
            format!(
                "{cause}; {}",
                crate::work_service::missing_evaluation_remedy(mark, &admitted)
            )
        );
    }
    // The two remedies differ: the marked task is not sent to an
    // independent evaluator.
    assert!(
        crate::work_service::missing_evaluation_remedy(
            Some(Mode::SameSession),
            &[Mode::SameSession]
        )
        .contains("record one in that mode with evaluate")
    );
    assert!(
        crate::work_service::missing_evaluation_remedy(
            None,
            &[Mode::SameSession, Mode::IndependentSession]
        )
        .contains("request an independent acceptance evaluation")
    );
}

#[test]
fn readiness_reasons_become_words() {
    let session = SessionId("peer".into());
    let project = ProjectId("reminder-test".into());
    let reader = SessionId("reader".into());
    let identity = crate::work_service::identity::DisplayIdentity {
        project: &project,
        actor: "reader",
        session: &reader,
    };
    let now = Utc::now();
    assert_eq!(
        reminder_for_reason(
            "live claim has not checkpointed progress",
            Holder::You(now),
            &[],
            false,
        )
        .as_deref(),
        Some("you hold this item but have not noted progress yet")
    );
    assert_eq!(
        reminder_for_reason(
            "live claim has not checkpointed progress",
            Holder::Other(&session, now, identity),
            &[],
            false,
        )
        .as_deref(),
        Some(
            format!(
                "held by {}; no progress noted yet",
                identity.session(&session)
            )
            .as_str()
        )
    );
    assert_eq!(
        reminder_for_reason(
            "one or more typed blockers remain active",
            Holder::Nobody,
            &["waiting on review".into()],
            false,
        )
        .as_deref(),
        Some("blocked: waiting on review")
    );
    assert_eq!(
        reminder_for_reason(
            "one or more prerequisites are dead and must be removed",
            Holder::Nobody,
            &[],
            false,
        )
        .as_deref(),
        Some("waiting: a dead prerequisite must be removed")
    );
    assert_eq!(
        reminder_for_reason("lifecycle is Completed", Holder::Nobody, &[], false),
        None
    );
    assert_eq!(
        reminder_for_reason(crate::PLAIN_READY_REASON, Holder::Nobody, &[], false,).as_deref(),
        Some("unclaimed: claim it before execution")
    );
    assert_eq!(
        reminder_for_reason("prior claim is recoverable", Holder::Nobody, &[], false,),
        None
    );
    assert_eq!(
        reminder_for_reason("prior claim is recoverable", Holder::Nobody, &[], true,).as_deref(),
        Some("a previous holder's claim lapsed; claiming needs a recovery reason")
    );
}

#[test]
fn catalog_claim_guidance_routes_through_exact_show() {
    let directory = crate::test_support::temp_home().expect("temporary directory");
    let database = directory.path().join("engram.sqlite3");
    let project = ProjectId("catalog-claim-guidance".into());
    let first_session = SessionId("first-holder".into());
    let reader_session = SessionId("catalog-reader".into());
    let first = Arc::new(LocalWorkService::new(
        database.clone(),
        project.clone(),
        "agent".into(),
        first_session.clone(),
        Some("catalog-guidance-test".into()),
    ));
    let reader = Arc::new(LocalWorkService::new(
        database,
        project,
        "agent".into(),
        reader_session.clone(),
        Some("catalog-guidance-test".into()),
    ));
    let first_verbs = AgentVerbs::with_shared_service(first.clone(), "agent".into(), first_session);
    let reader_verbs = AgentVerbs::with_shared_service(reader, "agent".into(), reader_session);
    let work = match first
        .work_propose(root_input("Catalog recovery", "catalog-recovery"), at(0))
        .expect("root")
    {
        WorkProposeResult::Root { work, .. } => work,
        WorkProposeResult::Decomposition(_) | WorkProposeResult::Plan(_) => panic!("expected root"),
    };
    first_verbs
        .claim(
            ClaimInput {
                work_ref: work.short_ref.clone(),
                ttl_seconds: Some(1),
                recover: None,
            },
            at(1),
        )
        .expect("claim root");

    let expected = format!("engram work show {}", work.short_ref);
    let next = reader_verbs
        .next(&NextInput::default(), at(3))
        .expect("next catalog guidance");
    assert_eq!(next.next, vec![expected.clone()]);
    let list = reader_verbs
        .ls(&LsInput::default(), at(3))
        .expect("list catalog guidance");
    assert_eq!(list.next, vec![expected]);

    let mismatch = VerbError::at(
        StoreError::WorkClaimMismatch { work: work.work_id },
        &work.short_ref,
    )
    .guidance();
    assert_eq!(mismatch.next, list.next);
}

#[test]
fn displaced_changes_are_named_and_the_rest_counted() {
    use crate::verbs::show::{displaced_change_lines, displaced_changes_omitted};
    let mut displaced = page(VerificationKind::Test, WorkObligationState::Displaced);
    displaced.items[0].displaced_change = Some(crate::DisplacedSourceChange {
        observation_id: "write-main".into(),
        workspace_id: "workspace-A".into(),
        source_revision: Some("revision-3".into()),
        source_id_summary: None,
    });
    displaced.omitted_count = 1;
    displaced.displaced_total = 2;
    assert_eq!(displaced_changes_omitted(&displaced), 1);
    assert_eq!(
        displaced_change_lines(&displaced),
        vec![
            "foreign workspace change: write-main (workspace workspace-A; source revision revision-3); captured before the named root, displaced and not verified"
                .to_owned(),
            "foreign workspace changes: 1 more not shown (2 in total)".to_owned(),
        ]
    );
    // The obligations two rules opened for one change name it once.
    let mut twice = displaced.clone();
    twice.items.push(twice.items[0].clone());
    assert_eq!(
        displaced_change_lines(&twice),
        displaced_change_lines(&displaced)
    );
    // Two distinct changes whose shortened host labels collide are both
    // named: a change is known by its record id, as the total counts it.
    let mut colliding = displaced.clone();
    let mut other = colliding.items[0].clone();
    other.triggering_observation = ObjectId::mint();
    colliding.items.push(other);
    colliding.omitted_count = 0;
    assert_eq!(displaced_changes_omitted(&colliding), 0);
    assert_eq!(displaced_change_lines(&colliding).len(), 2);
    // An untested change is not a displaced one, and a page without a named
    // root discloses none.
    let observed =
        displaced_change_lines(&page(VerificationKind::Test, WorkObligationState::Waived));
    assert!(observed.is_empty(), "{observed:?}");
}

#[test]
fn untested_changes_are_named_and_the_rest_counted() {
    use crate::verbs::show::{untested_change_lines, untested_changes_omitted};
    // A tested change discloses nothing.
    let observed = untested_change_lines(&page(
        VerificationKind::Test,
        WorkObligationState::Satisfied,
    ));
    assert!(observed.is_empty(), "{observed:?}");
    let mut untested = page(VerificationKind::Test, WorkObligationState::Waived);
    untested.items[0].untested_change = Some(crate::UntestedSourceChange {
        observation_id: "write-lib".into(),
        source_revision: Some("revision-7".into()),
        source_id_summary: None,
        observed_at: None,
        reported_source_change: None,
    });
    untested.omitted_count = 2;
    untested.untested_total = 3;
    assert_eq!(untested_changes_omitted(&untested), 2);
    // Every omitted obligation is terminal, so nothing more is open.
    let observed = obligation_reminders(&untested);
    assert!(observed.is_empty(), "{observed:?}");
    assert_eq!(
        untested_change_lines(&untested),
        vec![
            "untested source change: write-lib (source revision revision-7; detection not reported); no matching passing test followed it"
                .to_owned(),
            "untested source changes: 2 more not shown (3 in total)".to_owned(),
        ]
    );
    // What the host said about its method is shown as the host's word.
    for (detection, said) in [
        (
            crate::SourceChangeDetection::ContentComparison,
            "host compared content revisions",
        ),
        (
            crate::SourceChangeDetection::AssumedMissingBaseline,
            "host assumed the change, no earlier revision",
        ),
        (
            crate::SourceChangeDetection::WatcherOnly,
            "host had file notifications only",
        ),
    ] {
        untested.items[0]
            .untested_change
            .as_mut()
            .expect("the named change")
            .reported_source_change = Some(detection);
        assert_eq!(
            untested_change_lines(&untested)[0],
            format!(
                "untested source change: write-lib (source revision revision-7; {said}); no matching passing test followed it"
            )
        );
    }
}

#[test]
fn a_stored_page_without_an_open_count_keeps_its_omission_reminder() {
    // A receipt stored before the open count existed is replayed as stored:
    // its page has no open_total, so any omission may hide an open one.
    let mut stored =
        serde_json::to_value(page(VerificationKind::Test, WorkObligationState::Open)).unwrap();
    stored["omitted_count"] = serde_json::json!(3);
    stored.as_object_mut().unwrap().remove("open_total");
    let replayed: WorkObligationPage = serde_json::from_value(stored).unwrap();
    assert_eq!(replayed.open_total, None);
    assert!(
        obligation_reminders(&replayed)
            .contains(&"more obligations are open than shown here".to_owned())
    );
}

#[test]
fn open_test_obligation_becomes_the_test_reminder() {
    // The stock rule's words follow what done would do at this read. A page
    // without a classification promises neither an untested record nor a
    // particular refusal; a project rule of the same kind still owes the
    // test.
    use crate::storage::WorkObligationCompletionAction as Action;
    let reminders = obligation_reminders(&page(VerificationKind::Test, WorkObligationState::Open));
    assert_eq!(
        reminders,
        vec![
            "tests have not run since your last source change — run them; the host records the result, and done says whether it records the change as untested or needs a credited check or waiver"
                .to_owned()
        ]
    );
    for (action, words) in [
        (
            Action::DoneWaives,
            "tests have not run since your last source change — run them; the host records the result, and done records the change as untested without one",
        ),
        (
            Action::DoneDisplaces,
            "a source change made in another workspace before the root was named is open — no action is needed; done records it as displaced",
        ),
        (
            Action::CheckOrWaiver,
            "tests have not run since a source change done cannot record as untested — run the credited check or obtain an authorized waiver; done refuses until one of them resolves it; for an unlocated stock change, a current registered Git check consumed at done instead records it as untested",
        ),
        (
            Action::NameRootCheckOrWaiver,
            "tests have not run since a source change whose workspace is unknown — name a source root and run its credited check, or obtain an authorized waiver; done refuses until one of them resolves it",
        ),
        (
            Action::WaiverOnly,
            "a source change made outside the named root while it was bound is open — only an authorized human waiver resolves it, since no check in a named root can; done refuses until then",
        ),
    ] {
        let mut classified = page(VerificationKind::Test, WorkObligationState::Open);
        classified.items[0].completion_action = Some(action);
        assert_eq!(
            obligation_reminders(&classified),
            vec![words.to_owned()],
            "{action:?}"
        );
        // Only the in-root change is promised an untested record, and every
        // refusing action names the check or waiver that resolves it.
        let blocks = !matches!(action, Action::DoneWaives | Action::DoneDisplaces);
        assert_eq!(
            words.contains("records the change as untested"),
            action == Action::DoneWaives
        );
        assert_eq!(words.contains("done refuses"), blocks, "{action:?}");
        if blocks {
            assert!(words.contains("waiver"), "{action:?}");
        }
    }
    let mut pinned = page(VerificationKind::Test, WorkObligationState::Open);
    pinned.items[0].rule.rule_id = "source_mutation_requires_pinned_test".into();
    assert_eq!(
        obligation_reminders(&pinned),
        vec![
            "tests have not run since your last source change — run them; the host records the result"
                .to_owned()
        ]
    );
    let observed = obligation_reminders(&page(
        VerificationKind::Test,
        WorkObligationState::Satisfied,
    ));
    assert!(observed.is_empty(), "{observed:?}");
}

/// The exact clear command guidance passes through for an only blocker.
const UNBLOCK: &str = "engram work update w-0123456789ab --unblock --blocker b1-YmxvY2tlcg";

#[test]
fn allowed_next_tags_become_commands_and_host_only_entries_vanish() {
    let tags = [
        "work_focus",
        "work_update:claim",
        "work_update:reopen",
        "work_update:supersede",
        "work_update:waive_required_child",
        "work_update:add_prerequisite",
        "work_propose:decompose",
    ]
    .map(String::from);
    assert_eq!(
        next_commands(&tags, "w-0123456789ab", "add", None, true, &[]),
        vec![
            "engram work claim w-0123456789ab",
            "engram work show w-0123456789ab",
        ]
    );
    // Planning edits the holder could make (release, offer, block,
    // decompose, revise, cancel) stay behind `show`; only the moves that
    // change who holds the item or whether it is finished are suggested.
    let held = [
        "work_focus",
        "work_update:checkpoint",
        "work_update:evidence",
        "work_update:release",
        "work_complete",
        "work_handoff:offer",
        "work_update:block",
        "work_update:unblock",
        "work_propose:decompose",
        "work_update:revise",
        "work_update:cancel",
    ]
    .map(String::from);
    assert_eq!(
        next_commands(&held, "w-0123456789ab", "show", None, true, &[]),
        vec![
            "engram work note w-0123456789ab \"…\"",
            "engram work done w-0123456789ab \"…\"",
        ]
    );
    assert_eq!(
        next_commands(&held, "w-0123456789ab", "claim", Some(UNBLOCK), true, &[]),
        vec![
            "engram work note w-0123456789ab \"…\"",
            "engram work done w-0123456789ab \"…\"",
            UNBLOCK,
            "engram work show w-0123456789ab",
        ]
    );
    // Lifecycle moves are capped at three in priority order; `show` is
    // still the one trailing entry, so no receipt lists more than four.
    let crowded = [
        "work_focus",
        "work_handoff:accept",
        "work_update:claim",
        "work_update:checkpoint",
        "work_complete",
        "work_update:unblock",
    ]
    .map(String::from);
    assert_eq!(
        next_commands(&crowded, "w-0123456789ab", "next", Some(UNBLOCK), true, &[]),
        vec![
            "engram work handoff w-0123456789ab --accept",
            "engram work claim w-0123456789ab",
            "engram work note w-0123456789ab \"…\"",
            "engram work show w-0123456789ab",
        ]
    );
    assert_eq!(
        next_commands(
            &["work_focus".into()],
            "w-0123456789ab",
            "done",
            None,
            true,
            &[],
        ),
        vec!["engram work show w-0123456789ab", "engram work next",]
    );
    // A closed item is not worth showing again, and `next` never
    // suggests itself.
    assert_eq!(
        next_commands(
            &["work_focus".into()],
            "w-0123456789ab",
            "done",
            None,
            false,
            &[],
        ),
        vec!["engram work next"]
    );
    let observed = next_commands(
        &["work_focus".into()],
        "w-0123456789ab",
        "next",
        None,
        false,
        &[],
    );
    assert!(observed.is_empty(), "{observed:?}");
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one table test covers authority, pending, dead, and bounded command priority"
)]
fn drop_prerequisite_guidance_requires_plan_authority_and_a_dead_target() {
    let summary = |index: u128, lifecycle| crate::work_service::WorkItemSummary {
        acceptance_bindings: Vec::new(),
        current_status: None,
        status_observation: None,
        external_ref: None,
        required_child_successor: None,
        work_id: WorkId(uuid::Uuid::from_u128(index)),
        short_ref: format!("w-{index:012x}"),
        root_id: WorkId(uuid::Uuid::from_u128(index)),
        parent_id: None,
        child_requirement: ChildRequirement::Required,
        title: "Prerequisite".into(),
        outcome: "Prerequisite".into(),
        acceptance: vec!["Prerequisite is done".into()],
        acceptance_count: 1,
        kind: WorkItemKind::Task,
        priority: 2,
        labels: Vec::new(),
        assigned_to: None,
        evaluation_mode: None,
        lifecycle,
        restored: false,
        revision: 1,
        active_run_id: None,
        superseded_by: None,
        prerequisite_state: Some(match lifecycle {
            WorkLifecycle::Cancelled => WorkPrerequisiteState::Dead,
            WorkLifecycle::Completed => WorkPrerequisiteState::Satisfied,
            _ => WorkPrerequisiteState::Pending,
        }),
        updated_at: DateTime::<Utc>::from_timestamp(0, 0).expect("epoch"),
    };
    let cancelled = summary(0, WorkLifecycle::Cancelled);
    let open = summary(0, WorkLifecycle::Open);
    let mut superseded_dead = summary(0, WorkLifecycle::Superseded);
    superseded_dead.prerequisite_state = Some(WorkPrerequisiteState::Dead);
    let command = "engram work update w-111111111111 --drop-after w-000000000000".to_owned();

    assert!(
        !next_commands(
            &["work_focus".into()],
            "w-111111111111",
            "show",
            None,
            true,
            std::slice::from_ref(&cancelled),
        )
        .contains(&command)
    );
    assert!(
        !next_commands(
            &[
                "work_focus".into(),
                "work_update:remove_prerequisite".into()
            ],
            "w-111111111111",
            "show",
            None,
            true,
            &[open],
        )
        .contains(&command)
    );
    assert!(
        next_commands(
            &[
                "work_focus".into(),
                "work_update:remove_prerequisite".into()
            ],
            "w-111111111111",
            "show",
            None,
            true,
            &[cancelled],
        )
        .contains(&command)
    );
    assert!(
        next_commands(
            &[
                "work_focus".into(),
                "work_update:remove_prerequisite".into()
            ],
            "w-111111111111",
            "show",
            None,
            true,
            &[superseded_dead],
        )
        .contains(&command)
    );

    let cancelled = (0..4)
        .map(|index| summary(index, WorkLifecycle::Cancelled))
        .collect::<Vec<_>>();
    let crowded = [
        "work_focus",
        "work_update:remove_prerequisite",
        "work_handoff:accept",
        "work_update:claim",
        "work_update:checkpoint",
        "work_complete",
    ]
    .map(String::from);
    assert_eq!(
        next_commands(
            &crowded,
            "w-111111111111",
            "show",
            Some(UNBLOCK),
            true,
            &cancelled,
        ),
        [
            "engram work update w-111111111111 --drop-after w-000000000000",
            "engram work handoff w-111111111111 --accept",
            "engram work claim w-111111111111",
        ]
    );
}

#[test]
fn lapsed_holder_guidance_names_the_expiry_and_plain_retake_command() {
    let expired_at = Utc::now();
    let error = VerbError::at(
        StoreError::WorkClaimLapsed {
            work: crate::domain::WorkId::new(),
            expired_at,
        },
        "w-0123456789ab",
    );
    let guidance = error.guidance();
    assert_eq!(
        guidance.reminders,
        vec![format!("claim lapsed at {}", clock(expired_at, Utc::now()))]
    );
    assert_eq!(
        guidance.next,
        vec![String::from("engram work claim w-0123456789ab")]
    );
}

#[test]
fn not_ready_guidance_names_the_inspection_command() {
    let error = VerbError::at(
        StoreError::InvalidWork("work is not ready: Blocked".into()),
        "w-0123456789ab",
    );
    let guidance = error.guidance();
    assert_eq!(
        guidance.reminders,
        vec!["this item is not ready; inspect its blockers or deferral"]
    );
    assert_eq!(guidance.next, vec!["engram work show w-0123456789ab"]);
}

#[test]
fn explicit_claim_recovery_refusal_supplies_the_required_command() {
    let reason = "claim recovery requires an explicit attributed reason";
    let error = VerbError::at(StoreError::InvalidWork(reason.into()), "w-0123456789ab");
    let guidance = error.guidance();
    assert_eq!(guidance.reminders, vec![reason]);
    assert_eq!(
        guidance.next,
        vec!["engram work claim w-0123456789ab --recover \"…\""]
    );
}

#[test]
fn completed_holder_word_refusal_supplies_only_the_late_note_command() {
    let work_ref = "w-0123456789ab";
    let guidance = VerbError::at(
        StoreError::InvalidWork(COMPLETED_WORK_LATE_FINDING_REFUSAL.into()),
        work_ref,
    )
    .guidance();
    assert_eq!(
        guidance.reminders,
        vec![COMPLETED_WORK_LATE_FINDING_REFUSAL]
    );
    assert_eq!(
        guidance.next,
        vec![format!("engram work note {work_ref} \"…\"")]
    );
    assert!(
        guidance
            .next
            .iter()
            .all(|command| !command.contains("reopen"))
    );
}

#[test]
fn invalid_context_generation_guidance_retries_next_without_the_bad_advisory() {
    let reason = "context_generation must be 1 to 256 ASCII letters, digits, dots, underscores or dashes, and must not start with a dash";
    let guidance = VerbError::from(StoreError::InvalidProjectMemory(reason.into())).guidance();
    assert_eq!(guidance.reminders, vec![reason]);
    assert_eq!(guidance.next, vec!["engram work next"]);
}

// A memories read refused for its context generation offers the memories
// retry, in every form of the read, never an advancing next.
#[test]
fn a_memories_read_refused_for_its_context_generation_retries_memories() {
    let directory = crate::test_support::temp_home().expect("temporary directory");
    let verbs = AgentVerbs::new(
        directory.path().join("engram.sqlite3"),
        ProjectId("memories-generation-retry".into()),
        "agent".into(),
        SessionId("memories-generation-session".into()),
        None,
    );
    let forms = [
        ("listing", None, false, None),
        ("search", Some("rules"), false, None),
        ("full", Some("memory-key"), true, None),
        ("history", Some("memory-key"), true, Some(1)),
    ];
    for (form, query, full, revision) in forms {
        let refused = verbs
            .memories(
                &MemoriesInput {
                    revision,
                    query: query.map(str::to_owned),
                    after: None,
                    full,
                    context_generation: Some("two words".into()),
                },
                at(0),
            )
            .expect_err(form);
        assert!(
            matches!(&refused.error, StoreError::InvalidProjectMemory(reason) if reason.contains("context_generation")),
            "{form}: {:?}",
            refused.error
        );
        assert_eq!(
            refused.guidance().next,
            vec!["engram work memories"],
            "{form}"
        );
    }
}

#[test]
fn ambiguous_reference_guidance_names_candidates_and_uses_full_ids() {
    let first = crate::WorkId::new();
    let second = crate::WorkId::new();
    let error = VerbError::at(
        StoreError::WorkReferenceAmbiguous {
            reference: "w-collision".into(),
            candidates: vec![
                crate::WorkReferenceCandidate {
                    work_id: first,
                    short_ref: "w-collision".into(),
                    title: "First candidate".into(),
                    lifecycle: WorkLifecycle::Open,
                },
                crate::WorkReferenceCandidate {
                    work_id: second,
                    short_ref: "w-collision".into(),
                    title: "Second candidate".into(),
                    lifecycle: WorkLifecycle::Completed,
                },
            ],
            more: 3,
        },
        "w-collision",
    );
    let guidance = error.guidance();
    assert_eq!(guidance.reminders.len(), 3);
    assert!(guidance.reminders[0].contains("First candidate\" is open"));
    assert!(guidance.reminders[1].contains("Second candidate\" is completed"));
    assert_eq!(
        guidance.reminders[2],
        "3 additional ambiguous candidates were omitted"
    );
    assert!(
        error
            .error
            .to_string()
            .contains("3 additional candidates omitted")
    );
    assert_eq!(
        guidance.next,
        vec![
            format!("engram work show {}", first.0),
            format!("engram work show {}", second.0),
        ]
    );
}

#[test]
fn invalid_waiver_child_reference_is_attributed_to_the_child() {
    let directory = crate::test_support::temp_home().expect("temporary store");
    let database = directory.path().join("engram.sqlite3");
    let project = ProjectId("waiver-child-attribution".into());
    let service = LocalWorkService::new(
        database.clone(),
        project.clone(),
        "agent".into(),
        SessionId("waiver-child-session".into()),
        Some("protocol-test".into()),
    );
    let parent = match service
        .work_propose(root_input("Waiver parent", "waiver-parent"), at(0))
        .expect("create parent")
    {
        WorkProposeResult::Root { work, .. } => work,
        WorkProposeResult::Decomposition(_) | WorkProposeResult::Plan(_) => panic!("expected root"),
    };
    let verbs = AgentVerbs::new(
        database,
        project,
        "agent".into(),
        SessionId("waiver-child-session".into()),
        Some("protocol-test".into()),
    );
    let child_ref = "w-ffffffffffff";
    let error = verbs
        .update(
            UpdateInput {
                work_ref: Some(parent.short_ref),
                action: UpdateAction::WaiveRequiredChild {
                    child: child_ref.into(),
                    reason: "account for disposed child".into(),
                },
            },
            at(1),
        )
        .expect_err("unknown child is refused");
    assert_eq!(error.work_ref.as_deref(), Some(child_ref));
}

#[test]
fn gate_input_normalizes_identity_and_deduplicates_failures() {
    let normalized = normalize_gate_input(&GateInput {
        work_ref: None,
        name: "  CARGO-TEST  ".into(),
        failed: vec![" test_b ".into(), "test_a".into(), "test_a".into()],
        evidence_ref: Some(" target/cafe\u{301}.log ".into()),
    })
    .expect("normalize gate input");

    assert_eq!(normalized.name, "cargo-test");
    assert_eq!(normalized.failed, ["test_a", "test_b"]);
    assert_eq!(normalized.evidence_ref.as_deref(), Some("target/café.log"));
    assert_eq!(
        normalize_gate_input(&GateInput {
            work_ref: None,
            name: "cargo-test".into(),
            failed: vec!["same".into(); MAX_GATE_FAILURES + 1],
            evidence_ref: None,
        })
        .expect("the distinct-failure bound is applied after deduplication")
        .failed,
        ["same"]
    );
}

#[test]
fn gate_evidence_preserves_exact_failure_boundaries() {
    let left = GateInput {
        work_ref: None,
        name: "cargo-test".into(),
        failed: vec!["a | b".into(), "c".into()],
        evidence_ref: None,
    };
    let right = GateInput {
        work_ref: None,
        name: "cargo-test".into(),
        failed: vec!["a".into(), "b | c".into()],
        evidence_ref: None,
    };

    let left_summary = serde_json::to_string(&crate::GateEvidenceRecord {
        schema_version: crate::domain::SCHEMA_VERSION,
        name: left.name,
        passed: false,
        failed: left.failed,
        previous: None,
    })
    .expect("left summary");
    let right_summary = serde_json::to_string(&crate::GateEvidenceRecord {
        schema_version: crate::domain::SCHEMA_VERSION,
        name: right.name,
        passed: false,
        failed: right.failed,
        previous: None,
    })
    .expect("right summary");
    assert_ne!(left_summary, right_summary);
    assert_eq!(
        serde_json::from_str::<Value>(&left_summary).expect("structured summary"),
        json!({
            "schema_version": crate::domain::SCHEMA_VERSION,
            "name": "cargo-test",
            "passed": false,
            "failed": ["a | b", "c"],
        })
    );
}

#[test]
fn gate_input_enforces_every_normalized_bound() {
    let oversized_total = (0..=MAX_GATE_FAILURE_TOTAL_BYTES / MAX_GATE_FAILURE_BYTES)
        .map(|index| format!("{index:02}{}", "x".repeat(MAX_GATE_FAILURE_BYTES - 2)))
        .collect();
    for (input, expected) in [
        (
            GateInput {
                work_ref: None,
                name: "x".repeat(MAX_GATE_NAME_BYTES + 1),
                failed: Vec::new(),
                evidence_ref: None,
            },
            format!(
                "local work input is invalid: gate_input_too_large: gate name exceeds {MAX_GATE_NAME_BYTES} UTF-8 bytes; rerun with one aggregate --failed entry and --ref OPAQUE_REFERENCE"
            ),
        ),
        (
            GateInput {
                work_ref: None,
                name: "gate".into(),
                failed: vec!["x".repeat(MAX_GATE_FAILURE_BYTES + 1)],
                evidence_ref: None,
            },
            format!(
                "local work input is invalid: gate_input_too_large: one gate failure label exceeds {MAX_GATE_FAILURE_BYTES} UTF-8 bytes; rerun with one aggregate --failed entry and --ref OPAQUE_REFERENCE"
            ),
        ),
        (
            GateInput {
                work_ref: None,
                name: "gate".into(),
                failed: (0..=MAX_GATE_FAILURES)
                    .map(|index| format!("test-{index}"))
                    .collect(),
                evidence_ref: None,
            },
            format!(
                "local work input is invalid: gate_input_too_large: more than {MAX_GATE_FAILURES} distinct gate failure labels were supplied; rerun with one aggregate --failed entry and --ref OPAQUE_REFERENCE"
            ),
        ),
        (
            GateInput {
                work_ref: None,
                name: "gate".into(),
                failed: oversized_total,
                evidence_ref: None,
            },
            format!(
                "local work input is invalid: gate_input_too_large: the normalized gate failure-label list exceeds {MAX_GATE_FAILURE_TOTAL_BYTES} UTF-8 bytes; rerun with one aggregate --failed entry and --ref OPAQUE_REFERENCE"
            ),
        ),
        (
            GateInput {
                work_ref: None,
                name: "gate".into(),
                failed: vec!["same".into(); MAX_GATE_FAILURE_INPUTS + 1],
                evidence_ref: None,
            },
            format!(
                "local work input is invalid: gate_input_too_large: more than {MAX_GATE_FAILURE_INPUTS} gate failure labels were supplied; rerun with one aggregate --failed entry and --ref OPAQUE_REFERENCE"
            ),
        ),
    ] {
        assert_eq!(
            normalize_gate_input(&input)
                .expect_err("oversize gate input")
                .to_string(),
            expected
        );
    }
}

#[test]
fn gate_input_enforces_reference_bound_and_shape() {
    let oversized_ref = normalize_gate_input(&GateInput {
        work_ref: None,
        name: "gate".into(),
        failed: Vec::new(),
        evidence_ref: Some("x".repeat(MAX_GATE_REF_BYTES + 1)),
    })
    .expect_err("oversize gate reference");
    assert_eq!(
        oversized_ref.to_string(),
        format!(
            "local work input is invalid: gate --ref must be a control- and format-free opaque reference of at most {MAX_GATE_REF_BYTES} UTF-8 bytes"
        )
    );

    let unsafe_ref = normalize_gate_input(&GateInput {
        work_ref: None,
        name: "gate".into(),
        failed: Vec::new(),
        evidence_ref: Some("bad\nref".into()),
    })
    .expect_err("unsafe gate reference");
    assert!(
        unsafe_ref
            .to_string()
            .contains("control- and format-free opaque reference")
    );
}

#[test]
fn gate_input_refuses_control_and_format_characters() {
    for input in [
        GateInput {
            work_ref: None,
            name: "bad\ngate".into(),
            failed: Vec::new(),
            evidence_ref: None,
        },
        GateInput {
            work_ref: None,
            name: "gate".into(),
            failed: vec!["bad\u{1b}test".into()],
            evidence_ref: None,
        },
        GateInput {
            work_ref: None,
            name: "gate".into(),
            failed: vec!["bad\u{202e}test".into()],
            evidence_ref: None,
        },
        GateInput {
            work_ref: None,
            name: "gate".into(),
            failed: vec!["bad\u{e0020}test".into()],
            evidence_ref: None,
        },
    ] {
        let error = normalize_gate_input(&input).expect_err("unsafe gate text");
        assert!(error.to_string().contains("control or format characters"));
    }
}

#[test]
fn gate_input_rejects_oversized_raw_strings_before_normalization() {
    for input in [
        GateInput {
            work_ref: None,
            name: "x".repeat(MAX_GATE_NAME_BYTES * 4 + 1),
            failed: Vec::new(),
            evidence_ref: None,
        },
        GateInput {
            work_ref: None,
            name: "gate".into(),
            failed: vec!["x".repeat(MAX_GATE_FAILURE_BYTES * 4 + 1)],
            evidence_ref: None,
        },
        GateInput {
            work_ref: None,
            name: "gate".into(),
            failed: Vec::new(),
            evidence_ref: Some("x".repeat(MAX_GATE_REF_BYTES * 4 + 1)),
        },
    ] {
        assert!(
            normalize_gate_input(&input)
                .expect_err("raw oversize must be refused before normalization")
                .to_string()
                .contains("normalization input ceiling")
        );
    }
}
