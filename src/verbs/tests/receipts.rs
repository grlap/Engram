use super::*;

mod next_context;

fn receipt_with_text_len(target: usize) -> Receipt {
    let mut pad = target;
    for _ in 0..8 {
        let receipt = Receipt::assemble(
            vec!["x".repeat(pad)],
            Guidance {
                reminders: Vec::new(),
                next: Vec::new(),
            },
            json!({ "ok": true }),
            false,
        );
        let len = receipt.text().len();
        match len.cmp(&target) {
            std::cmp::Ordering::Equal => return receipt,
            std::cmp::Ordering::Less => pad += target - len,
            std::cmp::Ordering::Greater => pad = pad.saturating_sub(len - target),
        }
    }
    panic!("could not stabilize receipt text to {target} bytes");
}

#[test]
fn agent_receipt_fits_charges_the_cli_trailing_lf() {
    let over = receipt_with_text_len(MAX_AGENT_WORK_RESPONSE_BYTES - 1);
    assert_eq!(over.text().len(), MAX_AGENT_WORK_RESPONSE_BYTES - 1);
    assert_eq!(
        agent_receipt_terminal_bytes(&over.text()),
        MAX_AGENT_WORK_RESPONSE_BYTES
    );
    assert!(serde_json::to_vec(&over.value).unwrap().len() < MAX_AGENT_WORK_RESPONSE_BYTES);
    assert!(!agent_receipt_fits(&over, MAX_AGENT_WORK_RESPONSE_BYTES).expect("measure"));

    let under = receipt_with_text_len(MAX_AGENT_WORK_RESPONSE_BYTES - 2);
    assert_eq!(under.text().len(), MAX_AGENT_WORK_RESPONSE_BYTES - 2);
    assert!(agent_receipt_fits(&under, MAX_AGENT_WORK_RESPONSE_BYTES).expect("measure"));
}

fn test_next_cut() -> crate::work_service::WorkNextReadCut {
    crate::work_service::WorkNextReadCut {
        project_position: 0,
        observed_at: at(0),
    }
}

#[test]
fn note_summary_requires_an_exact_zero_even_when_visible_rows_need_no_action() {
    use crate::storage::WorkObligationCompletionAction;
    use crate::verbs::evaluation_guidance::EvaluationObligations;

    let mut page = page(VerificationKind::Test, WorkObligationState::Open);
    page.items[0].completion_action = Some(WorkObligationCompletionAction::DoneWaives);
    page.open_total = Some(35);
    page.omitted_count = 27;
    page.items.resize(8, page.items[0].clone());
    for total in [Some(0), Some(1), None] {
        page.action_required_total = total;
        let advisory = EvaluationObligations::from_page(&page, None, 8).unwrap();
        let detailed = advisory.reminder_lines();
        let note = advisory.note_reminder_lines();
        let before = serde_json::to_vec(&detailed).unwrap().len();
        let after = serde_json::to_vec(&note).unwrap().len();
        eprintln!("note obligation reminders, required={total:?}: {before} -> {after} JSON bytes");
        if total == Some(0) {
            assert_eq!(note.len(), 1);
            assert!(after < before);
        } else {
            assert_eq!(note, detailed);
            assert!(advisory.requires_action());
        }
    }
}

#[test]
fn compact_next_keeps_obligation_timing_and_exact_omissions_when_rows_shed() {
    use crate::verbs::evaluation_guidance::{EvaluationObligation, EvaluationObligations};
    use crate::work_service::WorkDiscoveryView;

    let advisory = EvaluationObligations {
        read_cut: Some(17),
        open_total: 6,
        omitted_open: 0,
        action_required_total: Some(6),
        items: (1..=6)
            .map(|position| EvaluationObligation {
                label: format!("open obligation {position} ({})", "long-rule".repeat(12)),
                check_kind: crate::VerificationKind::Test,
                remedy: "run the credited check or obtain an authorized waiver before evaluation",
                action_required_before_evaluation: true,
            })
            .collect(),
        timing: "A waiver after the evaluation basis makes the evaluation stale.",
    };
    let compact = CompactNextReceipt {
        recovery: None,
        backup_reminder: None,
        claim_lapse_reminder: None,
        ready_navigation: None,
        peek: None,
        read_cut: test_next_cut(),
        context_generation: None,
        discovery: WorkDiscoveryView::default(),
        focus: None,
        focus_sealed_source: None,
        focus_evaluation: None,
        evaluation_obligations: Some(advisory),
        held: Vec::new(),
        ready: Vec::new(),
        changes: Vec::new(),
        memories: None,
        omissions: Vec::new(),
        guidance: Guidance::default(),
    };
    let mut pressured = compact.clone();
    pressured.focus = Some(compact_test_row(0));
    let dropped = fit_compact_next_to(pressured, 1).expect("shed focus");
    assert!(dropped.focus.is_none());
    assert!(dropped.evaluation_obligations.is_none());

    let original_bytes = serde_json::to_vec(&compact_next_value(&compact))
        .expect("serialize")
        .len();
    let fitted = fit_compact_next_to(compact, original_bytes - 100).expect("fit");
    let advisory = fitted
        .evaluation_obligations
        .as_ref()
        .expect("timing preserved");
    assert!(advisory.omitted_open > 0);
    assert_eq!(
        advisory.items.len() + advisory.omitted_open,
        advisory.open_total
    );
    let rendered = compact_next_lines(&fitted).join("\n");
    assert!(rendered.contains("waiver after the evaluation basis"));
    assert!(rendered.contains(&format!("{} not shown", advisory.omitted_open)));
    assert!(rendered.contains("authorized waiver") || advisory.items.is_empty());
}

#[test]
fn resume_discovery_unicode_escape_expansion_fits_the_complete_terminal_receipt() {
    use crate::work_service::{WorkDiscoverySummary, WorkDiscoveryView};
    let controls = "\u{9b}".repeat(96);
    let row = |index| WorkDiscoverySummary {
        note_identity: None,
        current_status: None,
        status_observation: None,
        external_ref: None,
        work_ref: compact_test_row(index).work_ref,
        title: controls.clone(),
        holder: "another session".into(),
        note: Some(controls.clone()),
        note_session_id: Some(SessionId("reader".into())),
        continuity: None,
    };
    let compact = CompactNextReceipt {
        recovery: None,
        backup_reminder: None,
        claim_lapse_reminder: None,
        focus_sealed_source: None,
        focus_evaluation: None,
        evaluation_obligations: None,
        ready_navigation: None,
        peek: None,
        read_cut: test_next_cut(),
        context_generation: Some("termal-test".into()),
        discovery: WorkDiscoveryView {
            assigned: (0..5).map(row).collect(),
            participated: (5..10).map(row).collect(),
            assigned_omitted: 2,
            participated_omitted: 3,
            ..WorkDiscoveryView::default()
        },
        focus: None,
        held: Vec::new(),
        ready: (10..15).map(compact_test_row).collect(),
        changes: vec!["A delivered change".into()],
        memories: Some(ProjectMemorySignal {
            count: 1,
            changed: true,
            changes: None,
        }),
        omissions: Vec::new(),
        guidance: Guidance {
            reminders: vec!["Keep this reminder".into()],
            next: vec!["engram work next".into()],
        },
    };
    let render = |compact: &CompactNextReceipt| {
        Receipt::assemble(
            compact_next_lines(compact),
            compact.guidance.clone(),
            compact_next_value(compact),
            false,
        )
        .with_build_identity(&compact.read_cut, compact.context_generation.as_deref())
    };
    let before = render(&compact);
    assert!(serde_json::to_vec(&before.value).unwrap().len() < MAX_COMPACT_NEXT_JSON_BYTES);
    assert!(before.text().len() > MAX_AGENT_WORK_RESPONSE_BYTES);
    // The second budget proves that even the final footer participates in
    // fitting: the body alone fits, but the complete receipt must shed a row.
    for budget in [MAX_AGENT_WORK_RESPONSE_BYTES, before.text().len()] {
        let fitted = if budget == MAX_AGENT_WORK_RESPONSE_BYTES {
            fit_compact_next(compact.clone())
        } else {
            fit_compact_next_to(compact.clone(), budget)
        }
        .expect("escaped discovery fits both formats");
        let complete = render(&fitted);
        assert!(agent_receipt_terminal_bytes(&complete.text()) < budget);
        assert!(serde_json::to_vec(&complete.value).unwrap().len() < budget);
        assert!(complete.text().contains("\\u{9b}"));
        assert!(!complete.text().contains('\u{9b}'));
        assert!(
            complete
                .text()
                .lines()
                .last()
                .unwrap()
                .starts_with("build: ")
        );
        assert_eq!(
            fitted.discovery.assigned.len() + fitted.discovery.assigned_omitted,
            7
        );
        assert_eq!(
            fitted.discovery.participated.len() + fitted.discovery.participated_omitted,
            8
        );
        assert!(fitted.discovery.participated_omitted > 3);
        for section in [
            "ready",
            "held",
            "focus",
            "changes",
            "memories",
            "omissions",
            "reminders",
            "next",
        ] {
            assert_eq!(
                complete.value[section], before.value[section],
                "{section} preserved"
            );
        }
        for row in fitted
            .discovery
            .assigned
            .iter()
            .chain(&fitted.discovery.participated)
        {
            assert_eq!(row.title, controls);
            assert_eq!(row.note.as_ref(), Some(&controls));
        }
    }
}

#[test]
fn resume_discovery_sheds_before_existing_sections_and_keeps_exact_counts() {
    use crate::work_service::{WorkDiscoverySummary, WorkDiscoveryView};
    let mut receipt = CompactNextReceipt {
        recovery: None,
        backup_reminder: None,
        claim_lapse_reminder: None,
        focus_sealed_source: None,
        focus_evaluation: None,
        evaluation_obligations: None,
        ready_navigation: None,
        peek: None,
        read_cut: test_next_cut(),
        context_generation: Some("termal-test".into()),
        discovery: WorkDiscoveryView::default(),
        focus: Some(compact_test_row(0)),
        held: vec![compact_test_row(1)],
        ready: vec![compact_test_row(2)],
        changes: vec!["A delivered change".into()],
        memories: Some(ProjectMemorySignal {
            count: 1,
            changed: true,
            changes: None,
        }),
        omissions: Vec::new(),
        guidance: Guidance::default(),
    };
    let row = |index| WorkDiscoverySummary {
        note_identity: None,
        current_status: None,
        status_observation: None,
        external_ref: None,
        work_ref: compact_test_row(index).work_ref,
        title: "Discovery title".into(),
        holder: "another session".into(),
        note: Some("Own finding".repeat(12)),
        note_session_id: Some(SessionId("reader".into())),
        continuity: None,
    };
    receipt.discovery.assigned = (3..5).map(row).collect();
    receipt.discovery.participated = (5..10).map(row).collect();
    receipt.discovery.participated_omitted = 1;
    let mut baseline = receipt.clone();
    while baseline.discovery.shed_one() {}
    let limit = serde_json::to_vec(&compact_next_value(&baseline))
        .unwrap()
        .len()
        + 1;
    let fitted = fit_compact_next_to(receipt, limit).expect("discovery sheds");
    assert_eq!(compact_next_value(&fitted), compact_next_value(&baseline));
    assert_eq!(fitted.discovery.assigned_omitted, 2);
    assert_eq!(fitted.discovery.participated_omitted, 6);
    assert!(fitted.discovery.assigned.is_empty());
    assert!(fitted.discovery.participated.is_empty());
    assert!(compact_next_value(&fitted).get("participated").is_none());
    assert!(
        compact_next_lines(&fitted)
            .iter()
            .any(|line| line.contains("6 more participated"))
    );
}

#[test]
fn compact_next_trims_every_advisory_section_instead_of_failing() {
    let row = compact_test_row(0);
    let receipt = CompactNextReceipt {
        recovery: None,
        backup_reminder: None,
        claim_lapse_reminder: None,
        focus_sealed_source: None,
        focus_evaluation: None,
        evaluation_obligations: None,
        ready_navigation: None,
        peek: None,
        read_cut: test_next_cut(),
        context_generation: Some("termal-test".into()),
        discovery: crate::work_service::WorkDiscoveryView::default(),
        focus: Some(row.clone()),
        held: (1..=30).map(compact_test_row).collect(),
        ready: (31..=80).map(compact_test_row).collect(),
        changes: (0..8)
            .map(|index| format!("change {index}: {}", "x".repeat(90)).into())
            .collect(),
        memories: Some(ProjectMemorySignal {
            count: 3,
            changed: true,
            changes: None,
        }),
        omissions: Vec::new(),
        guidance: Guidance {
            reminders: (0..4)
                .map(|index| format!("reminder {index}: {}", "r".repeat(90)))
                .collect(),
            next: vec!["engram work show w-000000000000".into()],
        },
    };

    let fitted = fit_compact_next(receipt).expect("compact next fits");
    let complete = Receipt::assemble(
        compact_next_lines(&fitted),
        fitted.guidance.clone(),
        compact_next_value(&fitted),
        false,
    )
    .with_build_identity(&fitted.read_cut, fitted.context_generation.as_deref());
    assert!(complete.text().len() < MAX_COMPACT_NEXT_JSON_BYTES);
    assert_eq!(
        serde_json::to_string(&complete.value)
            .unwrap()
            .matches("build_fingerprint")
            .count(),
        1
    );
    assert!(
        serde_json::to_vec(&compact_next_value(&fitted))
            .expect("compact JSON")
            .len()
            < MAX_COMPACT_NEXT_JSON_BYTES
    );
    assert!(compact_omitted(&fitted, "changes") > 0);
    assert!(compact_omitted(&fitted, "ready") > 0);
    assert_eq!(compact_omitted(&fitted, "memories"), 0);
    assert!(fitted.memories.is_none());
    assert!(fitted.focus.is_some());
    assert!(
        !fitted.guidance.next.is_empty(),
        "{:?}",
        fitted.guidance.next
    );
    assert!(
        fitted
            .ready
            .iter()
            .chain(&fitted.held)
            .any(|row| row.labels_omitted.is_some_and(|omitted| omitted >= 2))
    );
    let line = compact_row_line(&row);
    assert!(line.contains("[bug]"));
    assert!(line.contains(" blocked \"Readable compact title"));
    assert!(line.contains("← w-000000000000"));
    assert!(line.contains("held by session-with-a-readable-name until 01:45"));
}

#[test]
fn compact_next_sheds_labels_in_navigation_priority_order() {
    let mut focus = compact_test_row(0);
    focus.labels = vec!["focus".into()];
    let mut held = compact_test_row(1);
    held.labels = vec!["held".into()];
    let mut first_ready = compact_test_row(2);
    first_ready.labels = vec!["first".into()];
    let mut last_ready = compact_test_row(3);
    last_ready.labels = vec!["label-with-a-quoted-\"value\"".into()];
    let last_ready_title = last_ready.title.clone();
    let receipt = CompactNextReceipt {
        recovery: None,
        backup_reminder: None,
        claim_lapse_reminder: None,
        focus_sealed_source: None,
        focus_evaluation: None,
        evaluation_obligations: None,
        ready_navigation: None,
        peek: None,
        read_cut: test_next_cut(),
        context_generation: Some("termal-test".into()),
        discovery: crate::work_service::WorkDiscoveryView::default(),
        focus: Some(focus),
        held: vec![held],
        ready: vec![first_ready, last_ready],
        changes: Vec::new(),
        memories: None,
        omissions: Vec::new(),
        guidance: Guidance::default(),
    };
    let before = serde_json::to_vec(&compact_next_value(&receipt))
        .expect("labeled receipt")
        .len();
    let fitted = fit_compact_next_to(receipt, before).expect("labels alone fit receipt");
    let after = serde_json::to_vec(&compact_next_value(&fitted))
        .expect("shed receipt")
        .len();
    assert!(after < before);
    assert_eq!(compact_omitted(&fitted, "ready"), 0);
    assert_eq!(fitted.ready.len(), 2);
    assert_eq!(fitted.ready[0].labels, vec!["first"]);
    let observed = &fitted.ready[1].labels;
    assert!(observed.is_empty(), "{observed:?}");
    assert_eq!(fitted.ready[1].labels_omitted, Some(1));
    assert_eq!(fitted.ready[1].title, last_ready_title);
    assert_eq!(fitted.held[0].labels, vec!["held"]);
    assert_eq!(
        fitted.focus.as_ref().expect("focus remains").labels,
        vec!["focus"]
    );
}

#[test]
fn compact_label_shed_restores_and_continues_to_a_reducing_row() {
    let mut first_ready = compact_test_row(1);
    first_ready.labels = vec!["long-escaped-\"label\"".into()];
    let mut last_ready = compact_test_row(2);
    last_ready.labels = vec!["x".into()];
    let receipt = CompactNextReceipt {
        recovery: None,
        backup_reminder: None,
        claim_lapse_reminder: None,
        focus_sealed_source: None,
        focus_evaluation: None,
        evaluation_obligations: None,
        ready_navigation: None,
        peek: None,
        read_cut: test_next_cut(),
        context_generation: Some("termal-test".into()),
        discovery: crate::work_service::WorkDiscoveryView::default(),
        focus: None,
        held: Vec::new(),
        ready: vec![first_ready, last_ready],
        changes: Vec::new(),
        memories: None,
        omissions: Vec::new(),
        guidance: Guidance::default(),
    };
    let mut short_candidate = receipt.clone();
    let short_row = &mut short_candidate.ready[1];
    short_row.labels.clear();
    short_row.labels_omitted = Some(1);
    let threshold = serde_json::to_vec(&compact_next_value(&short_candidate))
        .expect("short-label candidate")
        .len();
    let mut fitted = receipt;

    assert!(shed_compact_labels(&mut fitted, threshold).expect("later label shed"));
    let observed = &fitted.ready[0].labels;
    assert!(observed.is_empty(), "{observed:?}");
    assert_eq!(fitted.ready[0].labels_omitted, Some(1));
    assert_eq!(fitted.ready[1].labels, vec!["x"]);
    assert_eq!(fitted.ready[1].labels_omitted, None);
}

#[test]
fn compact_change_omissions_keep_staged_and_byte_budget_meanings_separate() {
    let mut omissions = vec![CompactSectionOmission {
        section: "changes".into(),
        reason: WorkSectionOmissionReason::Staged,
        omitted_count: 2,
    }];
    record_compact_omission(&mut omissions, "changes", 3);
    let receipt = CompactNextReceipt {
        recovery: None,
        backup_reminder: None,
        claim_lapse_reminder: None,
        focus_sealed_source: None,
        focus_evaluation: None,
        evaluation_obligations: None,
        ready_navigation: None,
        peek: None,
        read_cut: test_next_cut(),
        context_generation: Some("termal-test".into()),
        discovery: crate::work_service::WorkDiscoveryView::default(),
        focus: None,
        held: Vec::new(),
        ready: Vec::new(),
        changes: vec!["one visible change".into()],
        memories: None,
        omissions,
        guidance: Guidance::default(),
    };

    assert_eq!(receipt.omissions.len(), 2);
    assert_eq!(
        compact_omitted_for_reason(&receipt, "changes", WorkSectionOmissionReason::Staged),
        2
    );
    assert_eq!(
        compact_omitted_for_reason(&receipt, "changes", WorkSectionOmissionReason::ByteBudget),
        3
    );
    let lines = compact_next_lines(&receipt);
    assert!(
        lines.contains(
            &"changes by others (1 shown, 2 more arrive with your next call):".to_owned()
        )
    );
    assert!(
        lines
            .contains(&"  (3 change entries omitted from this response by byte budget)".to_owned())
    );

    let byte_budget_only = CompactNextReceipt {
        recovery: None,
        backup_reminder: None,
        claim_lapse_reminder: None,
        focus_sealed_source: None,
        focus_evaluation: None,
        evaluation_obligations: None,
        ready_navigation: None,
        peek: None,
        read_cut: test_next_cut(),
        context_generation: Some("termal-test".into()),
        discovery: crate::work_service::WorkDiscoveryView::default(),
        focus: None,
        held: Vec::new(),
        ready: Vec::new(),
        changes: Vec::new(),
        memories: None,
        omissions: vec![CompactSectionOmission {
            section: "changes".into(),
            reason: WorkSectionOmissionReason::ByteBudget,
            omitted_count: 4,
        }],
        guidance: Guidance::default(),
    };
    assert_eq!(
        compact_next_lines(&byte_budget_only),
        vec![
            "focus: none",
            "held by you (0 shown):",
            "ready (0 shown):",
            "changes by others (none shown):",
            "  (4 change entries omitted from this response by byte budget)",
        ]
    );
}

#[test]
fn text_receipts_never_carry_hashes_or_keys() {
    let receipt = Receipt::assemble(
        vec!["claimed w-0123456789ab \"Baseline\" (held by you until 13:05 UTC)".into()],
        Guidance {
            reminders: vec!["you hold this item but have not noted progress yet".into()],
            next: vec!["engram work note w-0123456789ab \"…\"".into()],
        },
        json!({
            "receipt": { "control_binding": { "claim_fence": 7 } },
            "seal": "a".repeat(64),
            "idempotency_key": "k",
        }),
        false,
    );
    let text = receipt.text();
    assert!(!text.contains(&"a".repeat(64)));
    assert!(!text.contains("fence"));
    assert!(!text.contains("idempotency"));
    assert!(text.ends_with("next:\n  engram work note w-0123456789ab \"…\""));
    assert_eq!(receipt.value["reminders"].as_array().map(Vec::len), Some(1));
    assert_eq!(receipt.value["seal"], json!("a".repeat(64)));
}

#[test]
fn effective_session_id_only_enriches_success_receipts() {
    let session = SessionId("local-process-test".into());
    let success = Receipt::assemble(Vec::new(), Guidance::default(), json!({}), false)
        .with_effective_session_id(&session);
    assert_eq!(
        success.value["effective_session_id"],
        json!("local-process-test")
    );

    let owed = Receipt::assemble(Vec::new(), Guidance::default(), json!({}), true)
        .with_effective_session_id(&session);
    assert_eq!(owed.value.get("effective_session_id"), None);
}

#[test]
fn text_receipts_disclose_capped_next_commands_without_truncating_json() {
    let commands = (1..=5)
        .map(|number| format!("engram work show w-{number:012}"))
        .collect::<Vec<_>>();
    let receipt = Receipt::assemble(
        vec!["ready".into()],
        Guidance {
            reminders: Vec::new(),
            next: commands.clone(),
        },
        json!({}),
        false,
    );

    let text = receipt.text();
    for command in &commands[..MAX_TEXT_NEXT_COMMANDS] {
        assert!(text.contains(command));
    }
    assert!(!text.contains(&commands[MAX_TEXT_NEXT_COMMANDS]));
    assert!(text.contains("(+1 more)"));
    assert_eq!(receipt.value["next"], json!(commands));
}

#[test]
fn compact_ready_reason_omits_only_the_plain_sentence() {
    assert_eq!(
        compact_ready_reason(WorkAvailability::Ready, &[crate::PLAIN_READY_REASON.into()]),
        None
    );
    assert_eq!(
        compact_ready_reason(
            WorkAvailability::Ready,
            &[crate::PLAIN_READY_REASON.into(), "unknown extra".into(),],
        ),
        Some("unknown extra".into())
    );
    assert_eq!(
        compact_ready_reason(
            WorkAvailability::Blocked,
            &[crate::PLAIN_READY_REASON.into(), "unknown extra".into(),],
        ),
        None
    );
}

#[test]
fn empty_changes_section_is_omitted_from_text() {
    let mut lines = vec!["ready w-0123456789ab".into()];
    append_changes_lines(&mut lines, &[], 0);
    assert_eq!(lines, vec!["ready w-0123456789ab"]);
}
