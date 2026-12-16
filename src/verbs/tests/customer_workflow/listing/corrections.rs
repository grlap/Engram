use super::*;

/// Test-owned copies of the two listing-continuation refusals. They must stay
/// distinct so an encode-cap fixture cannot silently cover the receipt-budget
/// branch.
const LISTING_CONTINUATION_ENCODE_CAP: &str =
    "listing continuation metadata is too large; shorten search, label or parent scope";
const LISTING_CONTINUATION_RECEIPT_BUDGET: &str = "listing continuation metadata exceeds the response budget; shorten search, label or parent scope before listing again";

#[test]
fn listing_commands_use_the_same_ascii_quote_syntax_on_every_host() {
    let input = LsInput {
        search: Some("'‘’‚‛ $() `; | & > # \"“”".into()),
        limit: Some(1),
        ..LsInput::default()
    };
    assert_eq!(
        input.list_command(),
        "engram work ls --search=''\"'\"''\"‘\"''\"’\"''\"‚\"''\"‛\"' $() `; | & > # \"“”' --limit 1"
    );
}

#[cfg(unix)]
#[test]
fn listing_posix_commands_round_trip_literal_filters() {
    let text = "'‘’‚‛ $name $(printf injected) `printf injected`; | & > # \"“”";
    let input = LsInput {
        search: Some(text.into()),
        limit: Some(1),
        ..LsInput::default()
    };
    // set collects arguments instead of invoking Engram or making a store.
    let output = std::process::Command::new("sh")
        .args([
            "-c",
            &format!("set -- {}; printf '%s\\n' \"$@\"", input.list_command()),
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("engram\nwork\nls\n--search={text}\n--limit\n1\n")
    );
}

#[cfg(windows)]
#[test]
fn listing_powershell_commands_round_trip_literal_filters() {
    // Parse, never execute, the generated command. SafeGetValue accepts only
    // constant AST values, so an interpolated expression also fails the test.
    let script = r"
$ErrorActionPreference = 'Stop'
$tokens = $null
$errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseInput($env:ENGRAM_TEST_LIST_COMMAND, [ref]$tokens, [ref]$errors)
if ($errors.Count -ne 0 -or $ast.EndBlock.Statements.Count -ne 1) { throw 'not one literal command' }
$pipeline = $ast.EndBlock.Statements[0]
if ($pipeline.PipelineElements.Count -ne 1) { throw 'unexpected pipeline' }
$command = $pipeline.PipelineElements[0]
if ($command.Redirections.Count -ne 0) { throw 'unexpected redirection' }
$values = @($command.CommandElements | ForEach-Object { $_.SafeGetValue() })
ConvertTo-Json -Compress -EscapeHandling EscapeNonAscii -InputObject $values
";
    for text in [
        "user’s issue",
        "x’; Write-Output injected; #",
        "'‘’‚‛“”„‟ $name $(Write-Output injected) ` ; | & > #",
    ] {
        let input = LsInput {
            search: Some(text.into()),
            label: Some(text.into()),
            under: Some(text.into()),
            limit: Some(1),
            ..LsInput::default()
        };
        input.validate_listing().unwrap();
        let output = std::process::Command::new("pwsh")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("ENGRAM_TEST_LIST_COMMAND", input.list_command())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let values: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            values,
            json!([
                "engram",
                "work",
                "ls",
                format!("--search={text}"),
                format!("--label={text}"),
                format!("--under={text}"),
                "--limit",
                1
            ])
        );
    }
}

#[test]
fn listing_cursor_rejects_scoped_cross_project_and_seeks_past_unknown_anchor() {
    let (_directory, verbs, path, _) = fixture();
    let parent = add(&verbs, "Parent", None, false, 0);
    add(&verbs, "First", Some(&parent), true, 1);
    add(&verbs, "Second", Some(&parent), true, 2);
    let input = LsInput {
        under: Some(parent.clone()),
        optional: true,
        limit: Some(1),
        ..LsInput::default()
    };
    let receipt = verbs.ls(&input, at(3)).unwrap();
    let token = receipt.value["after"].as_str().unwrap();
    let continued = LsInput {
        after: Some(token.into()),
        ..input.clone()
    };
    let other = AgentVerbs::new(
        path.clone(),
        ProjectId("other".into()),
        "agent".into(),
        SessionId("agent".into()),
        None,
    );
    let error = other.ls(&continued, at(4)).unwrap_err();
    assert!(matches!(
        error.error,
        StoreError::WorkCatalogCursorInvalid { .. }
    ));
    assert_eq!(error.guidance().next, vec![input.list_command()]);
    // Under live keyset pagination, an anchor that no longer matches (such as
    // a removed item or an excluded ID) still seeks cleanly after its carried
    // work id without scanning membership or refusing.
    let mut cursor = super::listing_token_value(token);
    let store = crate::SqliteStore::open(&path).unwrap();
    cursor["after"] = json!(
        store
            .resolve_work_ref(&ProjectId("customer-workflow".into()), &parent)
            .unwrap()
            .work_id
    );
    let changed = super::encode_listing_token(&cursor);
    let connection = rusqlite::Connection::open(&path).unwrap();
    let before = crate::storage::test_database_shape_snapshot(&connection).unwrap();
    let sought = verbs
        .ls(
            &LsInput {
                after: Some(changed),
                ..input.clone()
            },
            at(4),
        )
        .unwrap();
    assert_eq!(sought.value["items"].as_array().unwrap().len(), 1);
    assert_eq!(sought.value["total_basis"], "first_page_historical");
    assert_eq!(
        crate::storage::test_database_shape_snapshot(&connection).unwrap(),
        before
    );
}

#[test]
fn listing_cursor_refuses_sub_millisecond_clock_reversal_and_outlives_holder_expiry() {
    let (_directory, verbs, path, _) = fixture();
    let first = add(&verbs, "First", None, false, 0);
    add(&verbs, "Second", None, false, 1);
    let fraction = chrono::Duration::microseconds(123_900);
    verbs
        .claim(
            ClaimInput {
                work_ref: first,
                ttl_seconds: Some(10),
                recover: None,
            },
            at(2) + fraction,
        )
        .unwrap();
    let input = LsInput {
        limit: Some(1),
        ..LsInput::default()
    };
    // No expiry in this millisecond: even a sub-millisecond reversal refuses.
    let observed = at(3) + fraction;
    let page = verbs.ls(&input, observed).unwrap();
    let continued = LsInput {
        after: Some(page.value["after"].as_str().unwrap().into()),
        ..input.clone()
    };
    assert!(
        verbs
            .ls(&continued, observed + chrono::Duration::microseconds(1))
            .is_ok()
    );
    let reversed = verbs.ls(&continued, observed - chrono::Duration::microseconds(1));
    assert!(matches!(
        reversed.unwrap_err().error,
        StoreError::WorkCatalogCursorInvalid { .. }
    ));
    // SQL expiry columns truncate, but the holder remains live until .123900.
    let observed = at(12) + chrono::Duration::microseconds(123_100);
    let page = verbs.ls(&input, observed).unwrap();
    assert_eq!(page.value["items"][0]["holder"], "you");
    let continued = LsInput {
        after: Some(page.value["after"].as_str().unwrap().into()),
        ..input.clone()
    };
    let connection = rusqlite::Connection::open(&path).unwrap();
    let before = crate::storage::test_database_shape_snapshot(&connection).unwrap();
    // The holder's expiry changes no member of the unfiltered listing, so the
    // continuation outlives it; each page reads holders at its own time.
    for now in [
        at(12) + fraction,
        at(12) + chrono::Duration::milliseconds(124),
    ] {
        assert!(verbs.ls(&continued, now).is_ok());
    }
    assert!(
        verbs
            .ls(&input, at(12) + chrono::Duration::milliseconds(124))
            .is_ok()
    );
    assert_eq!(
        crate::storage::test_database_shape_snapshot(&connection).unwrap(),
        before
    );
}

#[test]
fn listing_continuation_metadata_overflow_is_an_explicit_refusal() {
    let (_directory, verbs, _, _) = fixture();
    let search = "x".repeat(MAX_AGENT_WORK_RESPONSE_BYTES * 2 / 3);
    add(&verbs, &format!("{search} first"), None, false, 0);
    add(&verbs, &format!("{search} second"), None, false, 1);
    let input = LsInput {
        search: Some(search),
        limit: Some(1),
        ..LsInput::default()
    };
    // The complete two-row receipt needs no continuation, and fits easily.
    let all = verbs
        .ls(
            &LsInput {
                limit: Some(2),
                ..input.clone()
            },
            at(2),
        )
        .unwrap();
    assert_eq!(all.value["items"].as_array().unwrap().len(), 2);
    assert!(emitted_receipt_bytes(&all) < MAX_AGENT_WORK_RESPONSE_BYTES);
    let error = verbs.ls(&input, at(2)).unwrap_err();
    assert!(
        matches!(&error.error, StoreError::WorkCatalogCursorInvalid { reason }
        if reason == LISTING_CONTINUATION_ENCODE_CAP)
    );
    assert_ne!(
        LISTING_CONTINUATION_ENCODE_CAP,
        LISTING_CONTINUATION_RECEIPT_BUDGET
    );
    assert_eq!(error.guidance().next, vec![input.list_command()]);
    assert!(!error.to_string().contains("row exceeds"));
}

#[test]
fn listing_continuation_receipt_budget_overflow_is_an_explicit_refusal() {
    let (_directory, verbs, path, _) = fixture();
    let search = "x".repeat(MAX_AGENT_WORK_RESPONSE_BYTES / 3);
    add(&verbs, &format!("{search} first"), None, false, 0);
    add(&verbs, &format!("{search} second"), None, false, 1);
    let input = LsInput {
        search: Some(search),
        limit: Some(1),
        ..LsInput::default()
    };
    let all = verbs
        .ls(
            &LsInput {
                limit: Some(2),
                ..input.clone()
            },
            at(2),
        )
        .unwrap();
    assert_eq!(all.value["items"].as_array().unwrap().len(), 2);
    assert!(all.value.get("after").is_none());
    assert!(emitted_receipt_bytes(&all) < MAX_AGENT_WORK_RESPONSE_BYTES);
    let connection = rusqlite::Connection::open(&path).unwrap();
    let before = crate::storage::test_database_shape_snapshot(&connection).unwrap();
    let error = verbs.ls(&input, at(2)).unwrap_err();
    assert!(
        matches!(&error.error, StoreError::WorkCatalogCursorInvalid { reason }
        if reason == LISTING_CONTINUATION_RECEIPT_BUDGET)
    );
    assert_eq!(error.guidance().next, vec![input.list_command()]);
    assert!(!error.to_string().contains("row exceeds"));
    assert_eq!(
        crate::storage::test_database_shape_snapshot(&connection).unwrap(),
        before
    );
}

#[test]
fn listing_zero_row_hint_names_the_first_remaining_oversized_row() {
    let (_directory, verbs, _, _) = fixture();
    add(&verbs, "First", None, false, 0);
    let second = add(&verbs, "Second", None, false, 1);
    let input = LsInput {
        verbose: true,
        limit: Some(1),
        ..LsInput::default()
    };
    let page = verbs.ls(&input, at(2)).unwrap();
    let continued = LsInput {
        after: Some(page.value["after"].as_str().unwrap().into()),
        ..input
    };
    let page = verbs.ls_with_budget(&continued, at(2), 700).unwrap();
    assert_eq!(page.value["items"], json!([]));
    assert_eq!(page.value["shown_before"], 1);
    assert_eq!(page.value["omitted"], 1);
    assert!(page.value.get("after").is_none());
    assert!(page.text().contains(&format!(
        "first remaining match is {second}; its row exceeds the page budget"
    )));
    assert_eq!(
        page.value["next"],
        json!([format!("engram work show {second}")])
    );
}

#[test]
fn listing_page_bytes_outside_its_range_is_refused_by_name() {
    let (_directory, verbs, _, _) = fixture();
    add(&verbs, "Listed", None, false, 0);
    let input = LsInput::default();
    for page_bytes in [0, 12_287, 1_048_577] {
        let error = verbs
            .ls_with_page_bytes(&input, at(1), page_bytes)
            .unwrap_err();
        assert!(
            matches!(&error.error, StoreError::InvalidWork(_)),
            "{error}"
        );
        let message = error.to_string();
        assert!(
            message.contains(&format!("page bytes {page_bytes}")),
            "{message}"
        );
        assert!(message.contains("12288..=1048576"), "{message}");
    }
    for page_bytes in [12_288, 1_048_576] {
        verbs.ls_with_page_bytes(&input, at(1), page_bytes).unwrap();
    }
}

#[test]
fn listing_live_cursor_near_usize_max_shown_before_saturates_without_overflow() {
    let (_directory, verbs, _, _) = fixture();
    add(&verbs, "First", None, false, 0);
    add(&verbs, "Second", None, false, 1);
    add(&verbs, "Third", None, false, 2);
    let input = LsInput {
        limit: Some(1),
        ..LsInput::default()
    };
    let page = verbs.ls(&input, at(5)).unwrap();
    let mut cursor = super::listing_token_value(page.value["after"].as_str().unwrap());
    cursor["basis"]["shown_before"] = json!(usize::MAX);
    let crafted = super::encode_listing_token(&cursor);
    let next = verbs
        .ls(
            &LsInput {
                after: Some(crafted),
                ..input
            },
            at(6),
        )
        .unwrap();
    assert_eq!(next.value["items"].as_array().unwrap().len(), 1);
    assert_eq!(next.value["more"], true);
    assert_eq!(next.value["omitted"], 1);
    assert_eq!(next.value["shown_before"], usize::MAX);
    let next_cursor = super::listing_token_value(next.value["after"].as_str().unwrap());
    assert_eq!(next_cursor["basis"]["shown_before"], usize::MAX);
}
