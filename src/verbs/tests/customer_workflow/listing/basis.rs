use super::*;

// Parse the emitted ready navigation, not a separately constructed query.
fn ready_navigation(command: &str) -> LsInput {
    let mut words = command.split_whitespace();
    assert_eq!(words.next(), Some("engram"));
    assert_eq!(words.next(), Some("work"));
    assert_eq!(words.next(), Some("ls"));
    let mut input = LsInput::default();
    while let Some(word) = words.next() {
        match word {
            "--ready" => input.ready = true,
            "--limit" => input.limit = Some(words.next().unwrap().parse().unwrap()),
            "--after" => input.after = Some(words.next().unwrap().into()),
            other => panic!("unexpected navigation argument {other}"),
        }
    }
    assert!(input.ready);
    input
}

fn peek(verbs: &AgentVerbs, now: DateTime<Utc>) -> Receipt {
    verbs
        .next(
            &NextInput {
                peek: true,
                ..NextInput::default()
            },
            now,
        )
        .unwrap()
}

fn ready_next(receipt: &Receipt) -> LsInput {
    let input = ready_navigation(receipt.value["ready_next"].as_str().expect("ready_next"));
    assert!(input.after.is_some(), "{}", receipt.text());
    input
}

fn assert_catalog_changed(result: Result<Receipt, crate::verbs::VerbError>) {
    let error = result
        .expect_err("catalog change must refuse continuation")
        .error;
    assert!(
        matches!(
            &error,
            StoreError::WorkCatalogCursorInvalid { reason }
                if reason == "catalog changed; start a fresh listing"
        ),
        "{error:?}"
    );
}

fn candidates(verbs: &AgentVerbs) -> Vec<String> {
    (0..MAX_NEXT_READY_CANDIDATES + 2)
        .map(|index| {
            add(
                verbs,
                &format!("Candidate {index}"),
                None,
                false,
                i64::from(index),
            )
        })
        .collect()
}

#[test]
fn next_minted_ready_continuation_is_refused_by_an_unrelated_note_unlike_ls() {
    let (_directory, verbs, _path, _project) = fixture();
    let candidates = candidates(&verbs);
    let unrelated = candidates.last().unwrap().clone();
    let receipt = peek(&verbs, at(100));
    let navigation = ready_next(&receipt);
    let token = listing_token_value(navigation.after.as_deref().unwrap());
    assert_eq!(token["basis"]["kind"], "project_cut");
    assert!(token["basis"]["cut"]["project_position"].is_i64());
    assert!(verbs.ls(&navigation, at(101)).is_ok());
    let listed = verbs
        .ls(
            &LsInput {
                ready: true,
                limit: Some(1),
                ..LsInput::default()
            },
            at(101),
        )
        .unwrap();
    let continued = LsInput {
        ready: true,
        limit: Some(1),
        after: Some(listed.value["after"].as_str().unwrap().into()),
        ..LsInput::default()
    };
    let token = listing_token_value(continued.after.as_deref().unwrap());
    assert_eq!(token["basis"]["kind"], "live");
    assert_eq!(token["basis"]["first_page_total"], listed.value["total"]);
    assert_eq!(token["basis"]["shown_before"], 1);
    verbs
        .note(
            &NoteInput {
                decision: false,
                status: false,
                work_ref: Some(unrelated),
                text: "an observation that changes no listing".into(),
                refs: Vec::new(),
            },
            at(102),
        )
        .unwrap();
    // The project cut moved, so compact next's navigation is refused; exploratory
    // ls continues with a project-head movement notice without claiming proven
    // filtered-membership changes.
    assert_catalog_changed(verbs.ls(&navigation, at(103)));
    let next_page = verbs.ls(&continued, at(103)).unwrap();
    assert_eq!(next_page.value["project_moved"], true);
    assert_eq!(next_page.value["total_basis"], "first_page_historical");
    assert!(
        next_page
            .reminders
            .iter()
            .any(|line| line.contains("project head moved")
                && line.contains("pages may differ")
                && line.contains("fresh listing")),
        "{:?}",
        next_page.reminders
    );
    assert!(
        verbs
            .ls(&ready_next(&peek(&verbs, at(104))), at(104))
            .is_ok()
    );
}

#[test]
fn next_minted_ready_continuation_is_refused_inside_a_sub_millisecond_expiry() {
    let (_directory, verbs, _path, _project) = fixture();
    candidates(&verbs);
    let held = add_ready(&verbs, "Held until the boundary", 0, 20);
    verbs
        .claim(
            ClaimInput {
                work_ref: held,
                ttl_seconds: Some(10),
                recover: None,
            },
            at(30) + chrono::Duration::microseconds(123_900),
        )
        .unwrap();
    // The claim column truncates to .123 while the holder lives until .123900:
    // a cut minted inside that millisecond cannot be continued in it.
    let minted = at(40) + chrono::Duration::microseconds(123_100);
    let receipt = peek(&verbs, minted);
    let navigation = ready_next(&receipt);
    let token = listing_token_value(navigation.after.as_deref().unwrap());
    assert_eq!(
        token["basis"]["cut"]["valid_until_ms"],
        (at(40) + chrono::Duration::milliseconds(123)).timestamp_millis()
    );
    assert_catalog_changed(verbs.ls(
        &navigation,
        at(40) + chrono::Duration::microseconds(123_200),
    ));
    let after = at(40) + chrono::Duration::milliseconds(124);
    let fresh = ready_next(&peek(&verbs, after));
    assert!(
        listing_token_value(fresh.after.as_deref().unwrap())["basis"]["cut"]["valid_until_ms"]
            .is_null()
    );
    assert!(verbs.ls(&fresh, after).is_ok());
}

#[test]
fn ls_continuations_run_zero_count_queries_and_never_the_expiry_query() {
    let (_directory, verbs, _path, _project) = fixture();
    candidates(&verbs);
    let held = add_ready(&verbs, "Held", 0, 20);
    verbs
        .claim(
            ClaimInput {
                work_ref: held,
                ttl_seconds: Some(600),
                recover: None,
            },
            at(30),
        )
        .unwrap();
    for ready in [false, true] {
        let input = LsInput {
            ready,
            limit: Some(2),
            ..LsInput::default()
        };
        crate::storage::reset_work_catalog_count_queries();
        let first = verbs.ls(&input, at(40)).unwrap();
        assert_eq!(first.value["total_basis"], "first_page_historical");
        assert_eq!(crate::storage::work_catalog_classified_queries(), 2);
        assert_eq!(crate::storage::work_catalog_count_queries(), 1);
        assert_eq!(crate::storage::work_catalog_expiry_queries(), 0);
        let continued = LsInput {
            after: Some(first.value["after"].as_str().unwrap().into()),
            ..input
        };
        crate::storage::reset_work_catalog_count_queries();
        let second = verbs.ls(&continued, at(41)).unwrap();
        assert_eq!(second.value["total_basis"], "first_page_historical");
        assert!(second.reminders.is_empty(), "{:?}", second.reminders);
        assert_eq!(crate::storage::work_catalog_classified_queries(), 1);
        assert_eq!(crate::storage::work_catalog_count_queries(), 0);
        assert_eq!(crate::storage::work_catalog_expiry_queries(), 0);
    }
    // Only compact next mints a project cut, and reads its expiry once.
    crate::storage::reset_work_catalog_count_queries();
    let navigation = ready_next(&peek(&verbs, at(42)));
    assert_eq!(crate::storage::work_catalog_expiry_queries(), 1);
    crate::storage::reset_work_catalog_count_queries();
    let from_next = verbs.ls(&navigation, at(42)).unwrap();
    // 1 count/prefix query + 1 same-priority bounded window query (no higher
    // priority exists, so next_non_terminal_priority stops without a tail scan).
    assert_eq!(crate::storage::work_catalog_count_queries(), 1);
    assert_eq!(crate::storage::work_catalog_classified_queries(), 2);
    assert_eq!(crate::storage::work_catalog_expiry_queries(), 0);
    if let Some(after) = from_next.value["after"].as_str() {
        assert_eq!(listing_token_value(after)["basis"]["kind"], "live");
    }
}

#[test]
fn live_token_carries_observed_time_project_position_and_first_page_total() {
    let (_directory, verbs, _path, _project) = fixture();
    for (index, (title, priority)) in [("Tie one", 1), ("Tie two", 1), ("Urgent", 0), ("Later", 2)]
        .into_iter()
        .enumerate()
    {
        add_ready(&verbs, title, priority, i64::try_from(index).unwrap());
    }
    for ready in [true, false] {
        let page = verbs
            .ls(
                &LsInput {
                    ready,
                    limit: Some(1),
                    ..LsInput::default()
                },
                at(10),
            )
            .unwrap();
        let token = listing_token_value(page.value["after"].as_str().unwrap());
        assert_eq!(token["basis"]["kind"], "live");
        assert_eq!(token["basis"]["first_page_total"], 4);
        assert_eq!(token["basis"]["shown_before"], 1);
        assert!(token["basis"]["project_position"].is_i64());
        assert_eq!(
            token["basis"]["observed_at"],
            serde_json::to_value(at(10)).unwrap()
        );
        assert!(token["basis"].get("fingerprint").is_none());
    }
}
