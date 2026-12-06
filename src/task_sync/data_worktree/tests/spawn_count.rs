use super::*;
use std::{cell::RefCell, rc::Rc};

fn with_before_query<T>(on_query: impl Fn(&str) + 'static, action: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            git::BEFORE_QUERY.with(|hook| {
                hook.borrow_mut().take();
            });
        }
    }

    git::BEFORE_QUERY.with(|hook| {
        assert!(hook.borrow().is_none());
        *hook.borrow_mut() = Some(Box::new(on_query));
    });
    let reset = Reset;
    let result = action();
    drop(reset);
    result
}

fn with_after_packed_lookup<T>(on_lookup: impl FnMut() + 'static, action: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            packed_lookup_probe::clear();
        }
    }

    packed_lookup_probe::install(on_lookup);
    let reset = Reset;
    let result = action();
    drop(reset);
    result
}

fn with_after_status<T>(on_status: impl FnMut() + 'static, action: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            status_probe::clear();
        }
    }

    status_probe::install(on_status);
    let reset = Reset;
    let result = action();
    drop(reset);
    result
}

fn record_queries<T>(action: impl FnOnce() -> T) -> (T, Vec<String>) {
    let commands = Rc::new(RefCell::new(Vec::new()));
    let observed = Rc::clone(&commands);
    let result = with_before_query(
        move |command| observed.borrow_mut().push(command.to_owned()),
        action,
    );
    let recorded = commands.borrow().clone();
    (result, recorded)
}

fn count_queries<T>(action: impl FnOnce() -> T) -> (T, usize) {
    let (result, commands) = record_queries(action);
    (result, commands.len())
}

fn observed_with_query_count(fixture: &Fixture) -> (DataWorktree, usize) {
    let (result, count) =
        count_queries(|| DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"));
    (result.unwrap(), count)
}

fn assert_refusal_contains(result: Result<impl std::fmt::Debug>, expected: &str) {
    let error = result.unwrap_err();
    let chain = format!("{error:#}");
    assert!(
        chain.contains(expected),
        "expected refusal containing {expected:?}, got: {chain}"
    );
}

fn assert_refusal_contains_any(result: Result<impl std::fmt::Debug>, expected: &[&str]) {
    let error = result.unwrap_err();
    let chain = format!("{error:#}");
    assert!(
        expected.iter().any(|needle| chain.contains(needle)),
        "expected refusal containing one of {expected:?}, got: {chain}"
    );
}

#[test]
fn admission_git_spawns_stay_bounded_with_unborn_and_populated_data() {
    let fixture = Fixture::new();
    let (unborn, unborn_count) = observed_with_query_count(&fixture);
    assert!(unborn.head.is_none());

    // Packing unrelated refs (such as the code branch after `git clone` or
    // `git pack-refs --all`) must not add a wasted populated probe to an
    // unborn data branch.
    run(&fixture.code, &["pack-refs", "--all"]);
    let (unborn_packed, unborn_packed_count) = observed_with_query_count(&fixture);
    assert!(unborn_packed.head.is_none());
    assert_eq!(
        unborn_packed_count, unborn_count,
        "unborn data admission with packed-refs must stay at {unborn_count} Git starts"
    );

    // A tag literally named `refs/heads/engram-data` must not fool the unborn
    // absence check via DWIM ref lookup.
    run(&fixture.code, &["tag", "refs/heads/engram-data"]);
    let (unborn_with_dwim_tag, _) = observed_with_query_count(&fixture);
    assert!(unborn_with_dwim_tag.head.is_none());
    run(&fixture.code, &["tag", "-d", "refs/heads/engram-data"]);

    fs::create_dir_all(fixture.data.join(".engram/tasks")).unwrap();
    fs::create_dir(fixture.code.join("unrelated")).unwrap();
    fs::write(fixture.data.join(".engram/tasks/task-seed.json"), b"{}\n").unwrap();
    run(&fixture.data, &["add", ".engram"]);
    run(&fixture.data, &["commit", "-m", "Seed orphan data"]);
    let (populated_small, populated_small_count) = observed_with_query_count(&fixture);
    assert!(populated_small.head.is_some());

    for index in 0..100 {
        fs::write(
            fixture
                .data
                .join(format!(".engram/tasks/task-{index}.json")),
            b"{}\n",
        )
        .unwrap();
        fs::write(
            fixture.code.join(format!("unrelated/source-{index}.rs")),
            b"// unrelated code\n",
        )
        .unwrap();
    }
    run(&fixture.data, &["add", ".engram"]);
    run(&fixture.data, &["commit", "-m", "Populate orphan data"]);
    run(&fixture.code, &["add", "unrelated"]);
    run(
        &fixture.code,
        &["commit", "-m", "Advance unrelated code history"],
    );
    let expected_head = oid_line(&run(&fixture.data, &["rev-parse", "HEAD"])).unwrap();
    let before = fixture.code_snapshot();
    let (populated, populated_count) = observed_with_query_count(&fixture);
    assert_eq!(populated.head.as_deref(), Some(expected_head.as_str()));
    assert_eq!(populated.git_directory, unborn.git_directory);
    assert_eq!(fixture.code_snapshot(), before);
    assert_eq!(
        populated_count, populated_small_count,
        "populated data admission Git starts must stay constant regardless of unrelated files"
    );

    let (revalidated, revalidate_count) = count_queries(|| populated.revalidate());
    revalidated.unwrap();
    assert!(
        revalidate_count <= 1,
        "unexpected populated revalidation Git starts: {revalidate_count}"
    );

    // Packed-only files-backend branches (after `git pack-refs --all` / `git gc`)
    // must preserve the exact same bounded admission and 1-start revalidation
    // fast paths as loose refs.
    run(&fixture.code, &["pack-refs", "--all"]);
    let (packed_admit, packed_admit_commands) =
        record_queries(|| DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"));
    let packed_admitted = packed_admit.unwrap();
    assert_eq!(
        packed_admitted.head.as_deref(),
        Some(expected_head.as_str())
    );
    assert_eq!(
        packed_admit_commands.len(),
        populated_count,
        "packed-only data admission must keep loose fast-path bound: {packed_admit_commands:?}"
    );
    assert!(
        !packed_admit_commands
            .iter()
            .any(|cmd| cmd == "for-each-ref"),
        "packed-only data admission must not fall back to for-each-ref: {packed_admit_commands:?}"
    );
    let (packed_revalidate, packed_revalidate_commands) =
        record_queries(|| packed_admitted.revalidate());
    packed_revalidate.unwrap();
    assert_eq!(
        packed_revalidate_commands.len(),
        1,
        "packed-only populated revalidation must stay at 1 Git start: {packed_revalidate_commands:?}"
    );
    fs::write(
        fixture.code.join(".git/refs/heads/engram-data"),
        format!("{expected_head}\n"),
    )
    .unwrap();

    // Growing the live status inventory with many modified and untracked
    // `.engram/` paths must keep Git starts constant (single inventory read),
    // while a foreign path in the same dirty inventory must be refused.
    for index in 0..10 {
        fs::write(
            fixture
                .data
                .join(format!(".engram/tasks/task-{index}.json")),
            b"{\"modified\":true}\n",
        )
        .unwrap();
    }
    for index in 0..30 {
        fs::write(
            fixture
                .data
                .join(format!(".engram/tasks/untracked-{index}.json")),
            b"{\"untracked\":true}\n",
        )
        .unwrap();
    }
    let (dirty_populated, dirty_populated_count) = observed_with_query_count(&fixture);
    assert_eq!(
        dirty_populated.head.as_deref(),
        Some(expected_head.as_str())
    );
    assert_eq!(
        dirty_populated_count, populated_count,
        "dirty/untracked .engram status records must not increase Git starts"
    );
    let foreign_path = fixture.data.join("foreign-untracked.txt");
    fs::write(&foreign_path, b"not engram data\n").unwrap();
    assert_refusal_contains(
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
        "data worktree contains a path outside .engram/",
    );
    fs::remove_file(&foreign_path).unwrap();
    run(&fixture.data, &["checkout", "--", ".engram"]);
    for index in 0..30 {
        fs::remove_file(
            fixture
                .data
                .join(format!(".engram/tasks/untracked-{index}.json")),
        )
        .unwrap();
    }

    // Broken refs outside the selected branch — including a broken byte-prefix
    // sibling (`engram-data-backup`) visited by `for-each-ref`'s prefix walk —
    // must not break healthy branch admission or revalidation.
    for broken_name in ["unrelated-broken", "engram-data-backup"] {
        let broken_path = fixture.code.join(format!(".git/refs/heads/{broken_name}"));
        fs::write(&broken_path, "not-an-oid\n").unwrap();
        let (admitted_with_broken_sibling, _) = observed_with_query_count(&fixture);
        assert_eq!(
            admitted_with_broken_sibling.head.as_deref(),
            Some(expected_head.as_str())
        );
        admitted_with_broken_sibling.revalidate().unwrap();
        fs::remove_file(&broken_path).unwrap();
    }

    // Explicit false spellings (`false`, `""`, `0`, `no`, `off`) must be
    // resolved from the single config scan without adding a second config query.
    for false_value in ["false", "", "0", "no", "off"] {
        run(
            &fixture.data,
            &["config", "--local", "core.sparseCheckout", false_value],
        );
        let (result, commands) =
            record_queries(|| DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"));
        let admitted = result.unwrap();
        assert_eq!(admitted.head.as_deref(), Some(expected_head.as_str()));
        let config_queries = commands
            .iter()
            .filter(|cmd| cmd.as_str() == "config")
            .count();
        assert_eq!(
            config_queries, 1,
            "sparseCheckout={false_value:?} should not add a second config query"
        );
        assert_eq!(commands.len(), populated_count);
    }

    // Fast-path truthy spellings (`true`, `yes`, `on`, `2`, `-1`) must refuse
    // directly from the single config scan without a second config query.
    for true_value in ["true", "yes", "on", "2", "-1"] {
        run(
            &fixture.data,
            &["config", "--local", "core.sparseCheckout", true_value],
        );
        let (result, commands) =
            record_queries(|| DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"));
        assert_refusal_contains(result, "sparse checkout is not supported");
        let config_queries = commands
            .iter()
            .filter(|cmd| cmd.as_str() == "config")
            .count();
        assert_eq!(
            config_queries, 1,
            "sparseCheckout={true_value:?} should refuse on the single config scan"
        );
    }

    // Values outside the integer/literal fast path (`1k`, `0k`, `08`,
    // `2147483648`) return `None` from `parse_sparse_bool` so the config scan
    // never misclassifies them. Valid Git suffixed booleans (`1k` = true,
    // `0k` = false) reach the fallback `git config --bool` query directly
    // (`config_queries == 2`); malformed values (`08`, `2147483648`) are
    // rejected by Git's own config parser on the first Git command.
    for deferred in [b"1k".as_slice(), b"0k", b"08", b"2147483648"] {
        assert_eq!(parse_sparse_bool(deferred), None);
    }

    run(
        &fixture.data,
        &["config", "--local", "core.sparseCheckout", "0k"],
    );
    let (zero_k_result, zero_k_commands) =
        record_queries(|| DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"));
    assert_eq!(
        zero_k_result.unwrap().head.as_deref(),
        Some(expected_head.as_str())
    );
    assert_eq!(
        zero_k_commands
            .iter()
            .filter(|cmd| cmd.as_str() == "config")
            .count(),
        2,
        "sparseCheckout=\"0k\" must delegate to `git config --bool`"
    );

    run(
        &fixture.data,
        &["config", "--local", "core.sparseCheckout", "1k"],
    );
    let (one_k_result, one_k_commands) =
        record_queries(|| DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"));
    assert_refusal_contains(one_k_result, "sparse checkout is not supported");
    assert_eq!(
        one_k_commands
            .iter()
            .filter(|cmd| cmd.as_str() == "config")
            .count(),
        2,
        "sparseCheckout=\"1k\" must delegate to `git config --bool`"
    );

    for invalid_value in ["08", "2147483648"] {
        run(
            &fixture.data,
            &["config", "--local", "core.sparseCheckout", invalid_value],
        );
        assert_refusal_contains(
            DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
            "bad boolean config value",
        );
    }

    // Implicit-true key without `=` (`[core]\n\tsparseCheckout`) must refuse
    // directly from the single config scan.
    run(
        &fixture.data,
        &["config", "--local", "--unset", "core.sparseCheckout"],
    );
    let config_path = fixture.code.join(".git/config");
    let mut config_text = fs::read_to_string(&config_path).unwrap();
    config_text.push_str("\n[core]\n\tsparseCheckout\n");
    fs::write(&config_path, config_text).unwrap();
    let (implicit_result, implicit_commands) =
        record_queries(|| DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"));
    assert_refusal_contains(implicit_result, "sparse checkout is not supported");
    assert_eq!(
        implicit_commands
            .iter()
            .filter(|cmd| cmd.as_str() == "config")
            .count(),
        1,
        "implicit sparseCheckout should refuse on the single config scan"
    );

    eprintln!(
        "data admission Git starts: unborn={unborn_count}, populated_small={populated_small_count}, populated={populated_count}, revalidate={revalidate_count}"
    );
    // The bound covers code/data roots, administration, direct branch/HEAD/ref
    // checks, orphan ancestry, reserved paths, and worktree path inventory. It
    // stays fixed regardless of unrelated files or commit history (down from
    // the pre-batching baseline of 15 unborn / 14 populated / 4 revalidate,
    // and saving an additional config query over the direct parent when
    // `core.sparseCheckout=false` is configured: 9 -> 8).
    assert!(
        unborn_count <= 10 && populated_count <= 8,
        "unexpected data admission Git starts: unborn={unborn_count}, populated={populated_count}"
    );
}

#[test]
fn admission_refuses_detached_symbolic_chain_non_commit_and_corrupt_data_heads() {
    let fixture = Fixture::new();
    let existing_blob = oid_line(&run(&fixture.code, &["rev-parse", "HEAD:code.rs"])).unwrap();

    // 0a. Unborn intermediate symbolic branch chain: HEAD -> alias -> engram-data.
    run(
        &fixture.data,
        &[
            "symbolic-ref",
            "refs/heads/alias-data",
            "refs/heads/engram-data",
        ],
    );
    run(
        &fixture.data,
        &["symbolic-ref", "HEAD", "refs/heads/alias-data"],
    );
    assert_refusal_contains(
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
        "not attached to the selected data branch",
    );

    // Admit unborn worktree before testing unborn revalidate refusals.
    run(
        &fixture.data,
        &["symbolic-ref", "HEAD", "refs/heads/engram-data"],
    );
    run(
        &fixture.data,
        &["update-ref", "--no-deref", "-d", "refs/heads/alias-data"],
    );
    let unborn = DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    assert!(unborn.head.is_none());

    // 0b. Selected unborn branch that becomes a dangling symbolic ref refuses both observe and revalidate.
    run(
        &fixture.data,
        &[
            "symbolic-ref",
            "refs/heads/engram-data",
            "refs/heads/dangling-target",
        ],
    );
    assert_refusal_contains(
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
        "corrupt, dangling, or unreadable",
    );
    assert_refusal_contains(unborn.revalidate(), "corrupt, dangling, or unreadable");
    run(
        &fixture.data,
        &["update-ref", "--no-deref", "-d", "refs/heads/engram-data"],
    );

    // 0c. Corrupting an admitted unborn branch ref refuses revalidate.
    let data_ref_path = fixture.code.join(".git/refs/heads/engram-data");
    fs::write(&data_ref_path, "not-an-oid\n").unwrap();
    assert_refusal_contains(unborn.revalidate(), "corrupt, dangling, or unreadable");
    fs::remove_file(&data_ref_path).unwrap();

    fs::create_dir_all(fixture.data.join(".engram/tasks")).unwrap();
    fs::write(fixture.data.join(".engram/tasks/task-1.json"), b"{}\n").unwrap();
    run(&fixture.data, &["add", ".engram"]);
    run(&fixture.data, &["commit", "-m", "Seed orphan data"]);
    let data_commit = oid_line(&run(&fixture.data, &["rev-parse", "HEAD"])).unwrap();
    let data_tree = oid_line(&run(&fixture.data, &["rev-parse", "HEAD^{tree}"])).unwrap();
    run(
        &fixture.data,
        &["tag", "-a", "annotated-data-tip", "-m", "Annotated tag"],
    );
    let data_tag = oid_line(&run(&fixture.data, &["rev-parse", "annotated-data-tip"])).unwrap();
    let admitted = DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    assert_eq!(admitted.head.as_deref(), Some(data_commit.as_str()));

    // 1. Populated intermediate symbolic branch chain: HEAD -> alias -> engram-data.
    run(
        &fixture.data,
        &[
            "symbolic-ref",
            "refs/heads/alias-data",
            "refs/heads/engram-data",
        ],
    );
    run(
        &fixture.data,
        &["symbolic-ref", "HEAD", "refs/heads/alias-data"],
    );
    assert_refusal_contains(
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
        "not attached to the selected data branch",
    );
    assert_refusal_contains(admitted.revalidate(), "HEAD changed since observation");
    run(
        &fixture.data,
        &["symbolic-ref", "HEAD", "refs/heads/engram-data"],
    );
    run(
        &fixture.data,
        &["update-ref", "--no-deref", "-d", "refs/heads/alias-data"],
    );

    // 2. Selected populated branch that is itself a symref to another branch.
    run(
        &fixture.data,
        &["update-ref", "refs/heads/other-data", &data_commit],
    );
    run(
        &fixture.data,
        &[
            "symbolic-ref",
            "refs/heads/engram-data",
            "refs/heads/other-data",
        ],
    );
    assert_refusal_contains(
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
        "not a symbolic reference",
    );
    assert_refusal_contains(admitted.revalidate(), "not a symbolic reference");
    fs::write(&data_ref_path, format!("{data_commit}\n")).unwrap();
    run(
        &fixture.data,
        &["update-ref", "-d", "refs/heads/other-data"],
    );

    // 3. Detached data HEAD must refuse both observe and revalidate.
    run(&fixture.data, &["checkout", "--detach", &data_commit]);
    assert_refusal_contains(
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
        "not attached to the selected data branch",
    );
    assert_refusal_contains(admitted.revalidate(), "HEAD changed since observation");
    run(
        &fixture.data,
        &["symbolic-ref", "HEAD", "refs/heads/engram-data"],
    );

    // 4. Annotated tag stored directly in the data branch ref must refuse
    // instead of peeling to its target commit (both observe and revalidate).
    fs::write(&data_ref_path, format!("{data_tag}\n")).unwrap();
    assert_refusal_contains(
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
        "point directly to a commit, not tag",
    );
    assert_refusal_contains(admitted.revalidate(), "point directly to a commit, not tag");

    // 5. Tree and blob OIDs stored directly in the data branch ref must refuse
    // both observe and revalidate.
    fs::write(&data_ref_path, format!("{data_tree}\n")).unwrap();
    assert_refusal_contains(
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
        "point directly to a commit, not tree",
    );
    assert_refusal_contains(
        admitted.revalidate(),
        "point directly to a commit, not tree",
    );

    fs::write(&data_ref_path, format!("{existing_blob}\n")).unwrap();
    assert_refusal_contains(
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
        "point directly to a commit, not blob",
    );
    assert_refusal_contains(
        admitted.revalidate(),
        "point directly to a commit, not blob",
    );

    // 6. Missing object OID stored in the data branch ref must refuse observe and revalidate.
    fs::write(&data_ref_path, "1111111111111111111111111111111111111111\n").unwrap();
    assert_refusal_contains_any(
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
        &["for-each-ref", "corrupt, dangling, or unreadable"],
    );
    assert_refusal_contains_any(
        admitted.revalidate(),
        &["for-each-ref", "corrupt, dangling, or unreadable"],
    );

    // 7. Corrupt and empty loose refs must refuse observe and revalidate.
    fs::write(&data_ref_path, "not-an-oid\n").unwrap();
    assert_refusal_contains(
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
        "corrupt, dangling, or unreadable",
    );
    assert_refusal_contains(admitted.revalidate(), "corrupt, dangling, or unreadable");

    fs::write(&data_ref_path, "").unwrap();
    assert_refusal_contains(
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
        "corrupt, dangling, or unreadable",
    );
    assert_refusal_contains(admitted.revalidate(), "corrupt, dangling, or unreadable");

    // Restoring the valid commit ref restores admission and revalidation.
    fs::write(&data_ref_path, format!("{data_commit}\n")).unwrap();
    let observed = DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    assert_eq!(observed.head.as_deref(), Some(data_commit.as_str()));
    observed.revalidate().unwrap();

    // 8. Redirecting the linked worktree's `commondir` file after admission
    // leaves `--git-dir` unchanged while changing `--git-common-dir`;
    // revalidation must refuse the altered administration directory.
    let other_home = crate::test_support::temp_home().unwrap();
    let other_repo = other_home.path().join("other");
    fs::create_dir_all(&other_repo).unwrap();
    run(&other_repo, &["init", "-b", "main"]);
    let objects_dir = fixture.code.join(".git/objects");
    fs::create_dir_all(other_repo.join(".git/objects/info")).unwrap();
    fs::write(
        other_repo.join(".git/objects/info/alternates"),
        format!("{}\n", objects_dir.to_str().unwrap().replace('\\', "/")),
    )
    .unwrap();
    fs::write(
        other_repo.join(".git/refs/heads/engram-data"),
        format!("{data_commit}\n"),
    )
    .unwrap();
    let commondir_path = observed.git_directory.join("commondir");
    let original_commondir = fs::read_to_string(&commondir_path).unwrap();
    let redirected_common = other_repo.join(".git").to_str().unwrap().replace('\\', "/");
    fs::write(&commondir_path, format!("{redirected_common}\n")).unwrap();
    assert_refusal_contains(
        observed.revalidate(),
        "data worktree administration changed since observation",
    );
    fs::write(&commondir_path, original_commondir).unwrap();
    observed.revalidate().unwrap();

    assert_mid_flight_data_head_and_publication_races(
        &fixture,
        &observed,
        &data_commit,
        &commondir_path,
        &redirected_common,
    );
}

fn assert_mid_flight_data_head_and_publication_races(
    fixture: &Fixture,
    observed: &DataWorktree,
    data_commit: &str,
    commondir_path: &Path,
    redirected_common: &str,
) {
    // 9. Switching, detaching, or redirecting `HEAD` to a symbolic alias of
    // `refs/heads/engram-data` right before `rev-parse` (loose fast path) or
    // `for-each-ref` (packed fallback) during populated admission or
    // revalidation (while `refs/heads/engram-data` keeps its OID) must be
    // refused.
    run(
        &fixture.data,
        &[
            "symbolic-ref",
            "refs/heads/alias-data",
            "refs/heads/engram-data",
        ],
    );
    let data_head_path = observed.git_directory.join("HEAD");
    for switched_head in [
        format!("{data_commit}\n"),
        "ref: refs/heads/other-data\n".to_owned(),
        "ref: refs/heads/alias-data\n".to_owned(),
    ] {
        let head_target = data_head_path.clone();
        let replacement = switched_head.clone();
        let result = with_before_query(
            move |command| {
                if command == "rev-parse" {
                    fs::write(&head_target, &replacement).unwrap();
                }
            },
            || observed.revalidate(),
        );
        assert_refusal_contains(result, "HEAD changed since observation");
        fs::write(&data_head_path, "ref: refs/heads/engram-data\n").unwrap();

        let head_target = data_head_path.clone();
        let replacement = switched_head;
        let result = with_before_query(
            move |command| {
                if command == "rev-parse" {
                    fs::write(&head_target, &replacement).unwrap();
                }
            },
            || DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
        );
        assert_refusal_contains(result, "not attached to the selected data branch");
        fs::write(&data_head_path, "ref: refs/heads/engram-data\n").unwrap();
    }
    // Also exercise packed-only `revalidate()` with mid-flight alias switch at
    // `rev-parse` (fast path) and after `lookup_packed_ref` (fallback to
    // `for-each-ref`).
    run(&fixture.code, &["pack-refs", "--all"]);
    let head_target = data_head_path.clone();
    let packed_alias_revalidate = with_before_query(
        move |command| {
            if command == "rev-parse" {
                fs::write(&head_target, "ref: refs/heads/alias-data\n").unwrap();
            }
        },
        || observed.revalidate(),
    );
    assert_refusal_contains(packed_alias_revalidate, "HEAD changed since observation");
    fs::write(&data_head_path, "ref: refs/heads/engram-data\n").unwrap();
    let head_target = data_head_path.clone();
    let packed_post_lookup_alias = with_after_packed_lookup(
        move || {
            fs::write(&head_target, "ref: refs/heads/alias-data\n").unwrap();
        },
        || observed.revalidate(),
    );
    assert_refusal_contains(packed_post_lookup_alias, "HEAD changed since observation");
    fs::write(&data_head_path, "ref: refs/heads/engram-data\n").unwrap();
    // Restore loose ref for subsequent loose-ref tests.
    fs::write(
        fixture.code.join(".git/refs/heads/engram-data"),
        format!("{data_commit}\n"),
    )
    .unwrap();
    run(
        &fixture.data,
        &["symbolic-ref", "-d", "refs/heads/alias-data"],
    );
    observed.revalidate().unwrap();

    // 10. Post-publication tip verification (`publication_tip_matches`) must
    // also enforce immediate non-recursive attachment in a single `for-each-ref`
    // query: matching populated tip returns `true`, while switching `HEAD` to a
    // symbolic alias (before or right before `for-each-ref`) returns `false`.
    run(
        &fixture.data,
        &[
            "symbolic-ref",
            "refs/heads/alias-data",
            "refs/heads/engram-data",
        ],
    );
    let (matches_ok, pub_commands) = record_queries(|| observed.publication_tip_matches());
    assert!(matches_ok.unwrap());
    assert_eq!(
        pub_commands,
        vec!["for-each-ref"],
        "publication_tip_matches must run only for-each-ref on populated files backend"
    );
    // Relative `commondir` with a nonexistent component before `..` must fail
    // on-disk traversal rather than lexically collapsing to `../..`.
    let saved_nonexistent_test = fs::read_to_string(commondir_path).unwrap();
    fs::write(commondir_path, "missing-dir/../../..\n").unwrap();
    assert_refusal_contains(
        verify_linked_administration_files(
            &observed.checkout,
            &observed.git_directory,
            &observed.common_directory,
            Budget::PerQuery,
        ),
        "data worktree administration changed since observation",
    );
    fs::write(commondir_path, saved_nonexistent_test).unwrap();
    // Leading whitespace after the literal `gitdir: ` prefix is part of the
    // path in Git and must be refused rather than trimmed to match.
    let gitfile_path = observed.checkout.join(".git");
    let saved_gitfile = fs::read_to_string(&gitfile_path).unwrap();
    let trimmed_target = saved_gitfile
        .strip_prefix("gitdir: ")
        .unwrap()
        .trim_end_matches(['\r', '\n']);
    let relative_target = trimmed_target.find(".git/worktrees/").map_or_else(
        || trimmed_target.to_owned(),
        |idx| format!("../{}", &trimmed_target[idx..]),
    );
    fs::write(&gitfile_path, format!("gitdir:  {relative_target}\n")).unwrap();
    assert_refusal_contains(
        verify_linked_administration_files(
            &observed.checkout,
            &observed.git_directory,
            &observed.common_directory,
            Budget::PerQuery,
        ),
        "data worktree administration changed since observation",
    );
    fs::write(&gitfile_path, saved_gitfile).unwrap();
    fs::write(&data_head_path, "ref: refs/heads/alias-data\n").unwrap();
    assert!(!observed.publication_tip_matches().unwrap());
    fs::write(&data_head_path, "ref: refs/heads/engram-data\n").unwrap();
    let head_target = data_head_path.clone();
    let matches = with_before_query(
        move |command| {
            if command == "for-each-ref" {
                fs::write(&head_target, "ref: refs/heads/alias-data\n").unwrap();
            }
        },
        || observed.publication_tip_matches().unwrap(),
    );
    assert!(!matches);
    fs::write(&data_head_path, "ref: refs/heads/engram-data\n").unwrap();
    run(
        &fixture.data,
        &["symbolic-ref", "-d", "refs/heads/alias-data"],
    );
    // Administration drift before or during `publication_tip_matches` must refuse.
    let saved_commondir = fs::read_to_string(commondir_path).unwrap();
    fs::write(commondir_path, format!("{redirected_common}\n")).unwrap();
    assert_refusal_contains(
        observed.publication_tip_matches(),
        "data worktree administration changed since observation",
    );
    fs::write(commondir_path, &saved_commondir).unwrap();
    let commondir_target = commondir_path.to_path_buf();
    let redirected = format!("{redirected_common}\n");
    let drift_result = with_before_query(
        move |command| {
            if command == "for-each-ref" {
                fs::write(&commondir_target, &redirected).unwrap();
            }
        },
        || observed.publication_tip_matches(),
    );
    assert_refusal_contains(
        drift_result,
        "data worktree administration changed since observation",
    );
    fs::write(commondir_path, &saved_commondir).unwrap();

    // Administration drift at the query boundary during pre-write revalidation
    // (`revalidate`) and fresh admission (`observe`) must also refuse even when
    // the alternate common directory holds the same commit.
    let commondir_target = commondir_path.to_path_buf();
    let redirected = format!("{redirected_common}\n");
    let revalidate_drift = with_before_query(
        move |command| {
            if command == "rev-parse" {
                fs::write(&commondir_target, &redirected).unwrap();
            }
        },
        || observed.revalidate(),
    );
    assert_refusal_contains(
        revalidate_drift,
        "data worktree administration changed since observation",
    );
    fs::write(commondir_path, &saved_commondir).unwrap();

    let commondir_target = commondir_path.to_path_buf();
    let redirected = format!("{redirected_common}\n");
    let observe_drift = with_before_query(
        move |command| {
            if command == "config" {
                fs::write(&commondir_target, &redirected).unwrap();
            }
        },
        || DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
    );
    assert_refusal_contains(
        observe_drift,
        "data worktree administration changed since observation",
    );
    fs::write(commondir_path, saved_commondir).unwrap();

    // Switching `HEAD` at the `status` query boundary to another branch at the
    // same commit must refuse admission so the status inventory stays bound to
    // the admitted branch and tip.
    let same_tip_branch = fixture.code.join(".git/refs/heads/same-tip-other");
    fs::write(&same_tip_branch, format!("{data_commit}\n")).unwrap();
    let head_target = data_head_path.clone();
    let status_switch = with_before_query(
        move |command| {
            if command == "status" {
                fs::write(&head_target, "ref: refs/heads/same-tip-other\n").unwrap();
            }
        },
        || DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
    );
    assert_refusal_contains(status_switch, "not attached to the selected data branch");
    fs::write(&data_head_path, "ref: refs/heads/engram-data\n").unwrap();
    fs::remove_file(&same_tip_branch).unwrap();

    // Deleting the selected ref at the `status` boundary (both loose-to-absent
    // and packed-only deletion) must refuse admission rather than certifying a
    // stale populated tip.
    let loose_data_ref = fixture.code.join(".git/refs/heads/engram-data");
    run(
        &fixture.code,
        &["update-ref", "-d", "refs/heads/engram-data"],
    );
    fs::write(&loose_data_ref, format!("{data_commit}\n")).unwrap();
    let loose_target = loose_data_ref.clone();
    let loose_delete_at_status = with_before_query(
        move |command| {
            if command == "status" {
                fs::remove_file(&loose_target).unwrap();
            }
        },
        || DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
    );
    assert_refusal_contains(loose_delete_at_status, "HEAD changed during observation");
    fs::write(&loose_data_ref, format!("{data_commit}\n")).unwrap();

    run(&fixture.code, &["pack-refs", "--all"]);
    let code_for_hook = fixture.code.clone();
    let packed_delete_at_status = with_before_query(
        move |command| {
            if command == "status" {
                let mut cmd = git::command(
                    &code_for_hook,
                    &["update-ref", "-d", "refs/heads/engram-data"],
                );
                assert!(cmd.status().unwrap().success());
            }
        },
        || DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
    );
    assert_refusal_contains(packed_delete_at_status, "HEAD changed during observation");
    fs::write(&loose_data_ref, format!("{data_commit}\n")).unwrap();
    observed.revalidate().unwrap();
    assert_packed_refs_status_races(fixture, observed, data_commit);

    // 11. Materializing a commit on an unborn data branch right before its
    // `symbolic-ref` check, creating a dangling symref right before `show-ref`,
    // OR switching `HEAD` to a populated branch/detached commit right before
    // its final `show-ref` check must refuse unborn revalidation rather than
    // returning stale unborn.
    run(
        &fixture.data,
        &["symbolic-ref", "HEAD", "refs/heads/unborn-race"],
    );
    let unborn_race = DataWorktree::observe(&fixture.code, &fixture.data, "unborn-race").unwrap();
    assert!(unborn_race.head.is_none());
    let unborn_race_ref = fixture.code.join(".git/refs/heads/unborn-race");
    let target_ref_path = unborn_race_ref.clone();
    let commit_text = format!("{data_commit}\n");
    let result = with_before_query(
        move |command| {
            if command == "symbolic-ref" {
                fs::write(&target_ref_path, &commit_text).unwrap();
            }
        },
        || unborn_race.revalidate(),
    );
    assert_refusal_contains(result, "HEAD changed since observation");
    fs::remove_file(&unborn_race_ref).unwrap();

    let target_ref_path = unborn_race_ref.clone();
    let dangling_result = with_before_query(
        move |command| {
            if command == "show-ref" {
                fs::write(&target_ref_path, "ref: refs/heads/dangling-target\n").unwrap();
            }
        },
        || unborn_race.revalidate(),
    );
    assert_refusal_contains(dangling_result, "corrupt, dangling, or unreadable");
    fs::remove_file(&unborn_race_ref).unwrap();

    for switched_head in [
        format!("{data_commit}\n"),
        "ref: refs/heads/engram-data\n".to_owned(),
    ] {
        let head_target = data_head_path.clone();
        let replacement = switched_head;
        let result = with_before_query(
            move |command| {
                if command == "show-ref" {
                    fs::write(&head_target, &replacement).unwrap();
                }
            },
            || unborn_race.revalidate(),
        );
        assert_refusal_contains(result, "HEAD changed since observation");
        fs::write(&data_head_path, "ref: refs/heads/unborn-race\n").unwrap();
    }

    fs::write(&data_head_path, "ref: refs/heads/engram-data\n").unwrap();
    observed.revalidate().unwrap();
    assert_status_aba_refuses_staged_foreign_path(fixture, observed, data_commit);
}

fn assert_status_aba_refuses_staged_foreign_path(
    fixture: &Fixture,
    observed: &DataWorktree,
    data_commit: &str,
) {
    // Status ABA race (`A -> B -> A`): stage a foreign path outside `.engram/`
    // while `refs/heads/engram-data` starts at `A` (no foreign path). Right
    // before `git status`, swap the ref to commit `B` whose tree matches the
    // staged index (so `git status` reports zero path differences), then
    // restore the ref back to `A` right after `git status` completes. Admission
    // must still refuse because `status --porcelain=v2 --branch` binds the
    // inventory to the commit `HEAD` actually pointed at during `status`.
    let loose_data_ref = fixture.code.join(".git/refs/heads/engram-data");
    let foreign_path = fixture.data.join("aba-foreign.txt");
    fs::write(&foreign_path, b"staged foreign path\n").unwrap();
    run(&fixture.data, &["add", "aba-foreign.txt"]);
    let foreign_tree = oid_line(&run(&fixture.data, &["write-tree"])).unwrap();
    let foreign_commit = oid_line(&run(
        &fixture.data,
        &[
            "commit-tree",
            &foreign_tree,
            "-p",
            data_commit,
            "-m",
            "temporary ABA commit with foreign path",
        ],
    ))
    .unwrap();
    assert_ne!(foreign_commit, data_commit);
    let swap_ref = loose_data_ref.clone();
    let restore_ref = loose_data_ref.clone();
    let swap_to_b = format!("{foreign_commit}\n");
    let restore_to_a = format!("{data_commit}\n");
    let aba_result = with_before_query(
        move |command| {
            if command == "status" {
                fs::write(&swap_ref, &swap_to_b).unwrap();
            }
        },
        move || {
            with_after_status(
                move || {
                    fs::write(&restore_ref, &restore_to_a).unwrap();
                },
                || DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
            )
        },
    );
    assert_refusal_contains(aba_result, "HEAD changed during observation");
    run(&fixture.data, &["rm", "--cached", "aba-foreign.txt"]);
    fs::remove_file(&foreign_path).unwrap();
    observed.revalidate().unwrap();
}

fn assert_packed_refs_status_races(fixture: &Fixture, observed: &DataWorktree, data_commit: &str) {
    let loose_data_ref = fixture.code.join(".git/refs/heads/engram-data");
    let packed_refs_path = fixture.code.join(".git/packed-refs");
    let data_head_path = observed.git_directory.join("HEAD");

    // 1. Packed-only data branch with an unrelated non-UTF-8 ref line in
    // `packed-refs` must still admit cleanly (byte-level ref matching).
    run(&fixture.code, &["pack-refs", "--all"]);
    let original_packed = fs::read(&packed_refs_path).unwrap();
    let mut with_non_utf8 = original_packed.clone();
    with_non_utf8.extend_from_slice(data_commit.as_bytes());
    with_non_utf8.extend_from_slice(b" refs/heads/\xff\xfe-nonutf8-unrelated\n");
    fs::write(&packed_refs_path, &with_non_utf8).unwrap();
    let non_utf8_ok = DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    assert_eq!(non_utf8_ok.head.as_deref(), Some(data_commit));
    fs::write(&packed_refs_path, &original_packed).unwrap();

    // 2. Packed-only data branch whose OID changes in `packed-refs` at the
    // `status` boundary OR is overridden by a new loose ref at `status` must
    // refuse admission. Use a real same-tree commit so `git status` succeeds
    // cleanly and `verify_observed_head_unchanged` enforces the tip binding.
    let alt_commit = String::from_utf8(run(
        &fixture.data,
        &[
            "commit-tree",
            &format!("{data_commit}^{{tree}}"),
            "-p",
            data_commit,
            "-m",
            "alt data tip",
        ],
    ))
    .unwrap();
    let alt_commit = alt_commit.trim();
    assert_ne!(alt_commit, data_commit);
    let packed_target = packed_refs_path.clone();
    let rewritten_packed = String::from_utf8(original_packed.clone()).unwrap().replace(
        &format!("{data_commit} refs/heads/engram-data"),
        &format!("{alt_commit} refs/heads/engram-data"),
    );
    let packed_change_at_status = with_before_query(
        move |command| {
            if command == "status" {
                fs::write(&packed_target, &rewritten_packed).unwrap();
            }
        },
        || DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
    );
    assert_refusal_contains(packed_change_at_status, "HEAD changed during observation");
    fs::write(&packed_refs_path, &original_packed).unwrap();

    let loose_target = loose_data_ref.clone();
    let loose_override = format!("{alt_commit}\n");
    let loose_override_at_status = with_before_query(
        move |command| {
            if command == "status" {
                fs::write(&loose_target, &loose_override).unwrap();
            }
        },
        || DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
    );
    assert_refusal_contains(loose_override_at_status, "HEAD changed during observation");
    fs::remove_file(&loose_data_ref).unwrap();

    // Deterministically create a loose ref BETWEEN `lookup_packed_ref` and the
    // post-lookup loose-ref recheck in `verify_observed_head_unchanged` (after
    // `status`) for a populated packed-only branch.
    let saw_status = Rc::new(RefCell::new(false));
    let saw_status_query = Rc::clone(&saw_status);
    let saw_status_lookup = Rc::clone(&saw_status);
    let loose_target = loose_data_ref.clone();
    let loose_override = format!("{alt_commit}\n");
    let post_lookup_populated_race = with_before_query(
        move |command| {
            if command == "status" {
                *saw_status_query.borrow_mut() = true;
            }
        },
        move || {
            with_after_packed_lookup(
                move || {
                    if *saw_status_lookup.borrow() && !loose_target.exists() {
                        fs::write(&loose_target, &loose_override).unwrap();
                    }
                },
                || DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
            )
        },
    );
    assert_refusal_contains(
        post_lookup_populated_race,
        "HEAD changed during observation",
    );
    fs::remove_file(&loose_data_ref).unwrap();

    // Fallback (`publication_tip_matches`): a concurrent update + `pack-refs
    // --prune` (no loose ref left behind) finishing between `for-each-ref` and
    // the follow-up packed recheck must report `false`.
    let packed_target = packed_refs_path.clone();
    let rewritten_for_pub = String::from_utf8(original_packed.clone()).unwrap().replace(
        &format!("{data_commit} refs/heads/engram-data"),
        &format!("{alt_commit} refs/heads/engram-data"),
    );
    let pub_packed_pruned = with_after_packed_lookup(
        move || {
            fs::write(&packed_target, &rewritten_for_pub).unwrap();
        },
        || observed.publication_tip_matches().unwrap(),
    );
    assert!(!pub_packed_pruned);
    fs::write(&packed_refs_path, &original_packed).unwrap();

    // 3. Unborn admission where a packed entry for the selected branch appears
    // in `packed-refs` at the `status` boundary, OR a loose ref is created
    // between `lookup_packed_ref` and the post-lookup loose recheck, must refuse.
    run(
        &fixture.data,
        &["symbolic-ref", "HEAD", "refs/heads/unborn-packed-race"],
    );
    let packed_target = packed_refs_path.clone();
    let mut with_unborn_packed = original_packed.clone();
    with_unborn_packed
        .extend_from_slice(format!("{data_commit} refs/heads/unborn-packed-race\n").as_bytes());
    let unborn_packed_at_status = with_before_query(
        move |command| {
            if command == "status" {
                fs::write(&packed_target, &with_unborn_packed).unwrap();
            }
        },
        || DataWorktree::observe(&fixture.code, &fixture.data, "unborn-packed-race"),
    );
    assert_refusal_contains(unborn_packed_at_status, "HEAD changed during observation");
    fs::write(&packed_refs_path, &original_packed).unwrap();

    let unborn_loose_ref = fixture.code.join(".git/refs/heads/unborn-packed-race");
    let saw_status = Rc::new(RefCell::new(false));
    let saw_status_query = Rc::clone(&saw_status);
    let saw_status_lookup = Rc::clone(&saw_status);
    let loose_target = unborn_loose_ref.clone();
    let loose_materialize = format!("{data_commit}\n");
    let post_lookup_unborn_race = with_before_query(
        move |command| {
            if command == "status" {
                *saw_status_query.borrow_mut() = true;
            }
        },
        move || {
            with_after_packed_lookup(
                move || {
                    if *saw_status_lookup.borrow() && !loose_target.exists() {
                        fs::write(&loose_target, &loose_materialize).unwrap();
                    }
                },
                || DataWorktree::observe(&fixture.code, &fixture.data, "unborn-packed-race"),
            )
        },
    );
    assert_refusal_contains(post_lookup_unborn_race, "HEAD changed during observation");
    fs::remove_file(&unborn_loose_ref).unwrap();

    // Fallback (unborn `revalidate`): a concurrent branch creation +
    // `pack-refs --prune` (no loose ref left behind) finishing between
    // `show-ref` and the follow-up packed recheck must refuse.
    let unborn_packed_obs =
        DataWorktree::observe(&fixture.code, &fixture.data, "unborn-packed-race").unwrap();
    let packed_target = packed_refs_path.clone();
    let mut with_unborn_packed_reval = original_packed.clone();
    with_unborn_packed_reval
        .extend_from_slice(format!("{data_commit} refs/heads/unborn-packed-race\n").as_bytes());
    let unborn_fallback_pruned = with_after_packed_lookup(
        move || {
            fs::write(&packed_target, &with_unborn_packed_reval).unwrap();
        },
        || unborn_packed_obs.revalidate(),
    );
    assert_refusal_contains(unborn_fallback_pruned, "HEAD changed since observation");

    fs::write(&packed_refs_path, original_packed).unwrap();
    fs::write(&data_head_path, "ref: refs/heads/engram-data\n").unwrap();
    fs::write(&loose_data_ref, format!("{data_commit}\n")).unwrap();
    observed.revalidate().unwrap();
}

fn dir_is_case_insensitive(dir: &Path, lower: &str, upper: &str) -> bool {
    let probe_lower = dir.join(lower);
    let probe_upper = dir.join(upper);
    fs::write(&probe_lower, b"probe\n").unwrap();
    let insensitive = fs::symlink_metadata(&probe_upper).is_ok();
    let _ = fs::remove_file(&probe_lower);
    insensitive
}

fn add_unborn_data_worktree(code: &Path, data: &Path, branch: &str) {
    run(
        code,
        &[
            "worktree",
            "add",
            "--detach",
            "--no-checkout",
            data.to_str().unwrap(),
            "HEAD",
        ],
    );
    run(
        data,
        &["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")],
    );
    run(data, &["read-tree", "--empty"]);
}

fn assert_separate_git_dir_ls_files_swap() {
    let root = crate::test_support::temp_home().unwrap();
    let separate_code = root.path().join("separate-code");
    let separate_git = root.path().join("separate-git");
    let separate_data = separate_code.join(DIRECTORY_NAME);
    let evil_repo = root.path().join("evil-repo");
    fs::create_dir_all(&separate_code).unwrap();
    fs::create_dir_all(&evil_repo).unwrap();

    run(
        root.path(),
        &[
            "init",
            "--separate-git-dir",
            &separate_git.to_string_lossy(),
            &separate_code.to_string_lossy(),
        ],
    );
    run(&separate_code, &["config", "user.name", "Test"]);
    run(
        &separate_code,
        &["config", "user.email", "test@example.com"],
    );
    fs::write(
        separate_code.join(".gitignore"),
        format!("{DIRECTORY_NAME}/\n"),
    )
    .unwrap();
    run(&separate_code, &["add", ".gitignore"]);
    run(&separate_code, &["commit", "-m", "init separate code"]);
    add_unborn_data_worktree(&separate_code, &separate_data, "engram-data");
    run(
        &separate_code,
        &["symbolic-ref", "HEAD", "refs/heads/unborn-separate-code"],
    );
    let baseline = DataWorktree::observe(&separate_code, &separate_data, "engram-data").unwrap();
    assert!(baseline.head.is_none());

    // Build a second repository whose HEAD tracks `.engram-data/evil.txt` but
    // whose index omits it so `ls-files -- .engram-data` returns empty.
    run(&evil_repo, &["init"]);
    run(&evil_repo, &["config", "user.name", "Test"]);
    run(&evil_repo, &["config", "user.email", "test@example.com"]);
    fs::create_dir_all(evil_repo.join(DIRECTORY_NAME)).unwrap();
    fs::write(
        evil_repo.join(DIRECTORY_NAME).join("evil.txt"),
        b"tracked\n",
    )
    .unwrap();
    run(&evil_repo, &["add", "-f", ".engram-data/evil.txt"]);
    run(&evil_repo, &["commit", "-m", "track reserved path"]);
    run(&evil_repo, &["rm", "--cached", ".engram-data/evil.txt"]);

    let dot_git = separate_code.join(".git");
    let evil_git_dir = evil_repo.join(".git").to_string_lossy().replace('\\', "/");
    let swapped_gitfile = format!("gitdir: {evil_git_dir}\n");
    let swap_race = with_before_query(
        move |command| {
            if command == "ls-files" {
                fs::write(&dot_git, &swapped_gitfile).unwrap();
            }
        },
        || DataWorktree::observe(&separate_code, &separate_data, "engram-data"),
    );
    assert_refusal_contains(swap_race, "code worktree HEAD changed during observation");
}

fn assert_populated_code_head_mid_flight_races() {
    let root = crate::test_support::temp_home().unwrap();
    let code = root.path().join("code");
    let data = code.join(DIRECTORY_NAME);
    fs::create_dir_all(&code).unwrap();

    run(&code, &["init"]);
    run(&code, &["config", "user.name", "Test"]);
    run(&code, &["config", "user.email", "test@example.com"]);
    fs::write(code.join(".gitignore"), format!("{DIRECTORY_NAME}/\n")).unwrap();
    run(&code, &["add", ".gitignore"]);
    run(&code, &["commit", "-m", "initial code commit"]);
    let code_branch = String::from_utf8(run(&code, &["symbolic-ref", "HEAD"]))
        .unwrap()
        .trim()
        .to_owned();
    let orig_code_commit = String::from_utf8(run(&code, &["rev-parse", "HEAD"]))
        .unwrap()
        .trim()
        .to_owned();
    let alt_code_commit = String::from_utf8(run(
        &code,
        &[
            "commit-tree",
            &format!("{orig_code_commit}^{{tree}}"),
            "-p",
            &orig_code_commit,
            "-m",
            "moved code commit",
        ],
    ))
    .unwrap()
    .trim()
    .to_owned();
    assert_ne!(alt_code_commit, orig_code_commit);

    add_unborn_data_worktree(&code, &data, "engram-data");
    fs::create_dir_all(data.join(".engram/tasks")).unwrap();
    fs::write(data.join(".engram/tasks/t1.json"), b"{}\n").unwrap();
    run(&data, &["add", ".engram"]);
    run(&data, &["commit", "-m", "initial data commit"]);

    let baseline = DataWorktree::observe(&code, &data, "engram-data").unwrap();
    assert!(baseline.head.is_some());

    let code_ref_path = code.join(".git").join(&code_branch);
    for boundary in ["ls-files", "merge-base"] {
        let ref_target = code_ref_path.clone();
        let moved = format!("{alt_code_commit}\n");
        let race = with_before_query(
            move |command| {
                if command == boundary {
                    fs::write(&ref_target, &moved).unwrap();
                }
            },
            || DataWorktree::observe(&code, &data, "engram-data"),
        );
        assert_refusal_contains(race, "code worktree HEAD changed during observation");
        fs::write(&code_ref_path, format!("{orig_code_commit}\n")).unwrap();
    }
}

#[test]
fn case_mismatched_loose_ref_refuses_admission_and_revalidation() {
    let fixture = Fixture::new();
    let heads_dir = fixture.code.join(".git/refs/heads");
    if !dir_is_case_insensitive(&heads_dir, ".engram-case-probe", ".ENGRAM-CASE-PROBE") {
        eprintln!(
            "SKIP case_mismatched_loose_ref_refuses_admission_and_revalidation: filesystem is case-sensitive"
        );
        return;
    }
    // Seed two distinct orphan data commits (A and B) for loose and packed+loose tests.
    fs::create_dir_all(fixture.data.join(".engram/tasks")).unwrap();
    fs::write(fixture.data.join(".engram/tasks/task-1.json"), b"{}\n").unwrap();
    run(&fixture.data, &["add", ".engram"]);
    run(&fixture.data, &["commit", "-m", "Seed orphan data A"]);
    let orphan_commit_a = oid_line(&run(&fixture.data, &["rev-parse", "HEAD"])).unwrap();
    fs::write(fixture.data.join(".engram/tasks/task-2.json"), b"{}\n").unwrap();
    run(&fixture.data, &["add", ".engram"]);
    run(&fixture.data, &["commit", "-m", "Seed orphan data B"]);
    let orphan_commit_b = oid_line(&run(&fixture.data, &["rev-parse", "HEAD"])).unwrap();

    // 1. Admit an unborn mixed-case branch, then materialize a lowercase loose
    // ref; both unborn revalidation and fresh admission must refuse.
    run(
        &fixture.data,
        &["symbolic-ref", "HEAD", "refs/heads/Engram-CaseTest"],
    );
    let unborn = DataWorktree::observe(&fixture.code, &fixture.data, "Engram-CaseTest").unwrap();
    assert!(unborn.head.is_none());

    let lower_ref = fixture.code.join(".git/refs/heads/engram-casetest");
    let mixed_ref = fixture.code.join(".git/refs/heads/Engram-CaseTest");
    fs::write(&lower_ref, format!("{orphan_commit_a}\n")).unwrap();
    assert_refusal_contains(
        unborn.revalidate(),
        "resolved differently from its exact canonical ref name",
    );
    assert_refusal_contains(
        DataWorktree::observe(&fixture.code, &fixture.data, "Engram-CaseTest"),
        "resolved differently from its exact canonical ref name",
    );

    // 2. Materialize the exact mixed-case loose ref, admit it populated, then
    // rename the loose ref file to lowercase while retaining the same OID;
    // populated revalidation must refuse the case-only drift.
    fs::remove_file(&lower_ref).unwrap();
    fs::write(&mixed_ref, format!("{orphan_commit_a}\n")).unwrap();
    let populated = DataWorktree::observe(&fixture.code, &fixture.data, "Engram-CaseTest").unwrap();
    assert_eq!(populated.head.as_deref(), Some(orphan_commit_a.as_str()));
    populated.revalidate().unwrap();

    let temp_ref = fixture.code.join(".git/refs/heads/engram-casetest-tmp");
    fs::rename(&mixed_ref, &temp_ref).unwrap();
    fs::rename(&temp_ref, &lower_ref).unwrap();
    assert_refusal_contains(
        populated.revalidate(),
        "resolved differently from its exact canonical ref name",
    );

    // 3. ASCII packed exact-case ref at A alongside a differently cased loose
    // ref at B: both fresh admission and populated revalidation must refuse.
    fs::remove_file(&lower_ref).unwrap();
    fs::write(&mixed_ref, format!("{orphan_commit_a}\n")).unwrap();
    run(&fixture.code, &["pack-refs", "--all", "--prune"]);
    assert!(!mixed_ref.exists());
    let packed_admitted =
        DataWorktree::observe(&fixture.code, &fixture.data, "Engram-CaseTest").unwrap();
    assert_eq!(
        packed_admitted.head.as_deref(),
        Some(orphan_commit_a.as_str())
    );
    packed_admitted.revalidate().unwrap();

    fs::write(&lower_ref, format!("{orphan_commit_b}\n")).unwrap();
    assert_refusal_contains(
        DataWorktree::observe(&fixture.code, &fixture.data, "Engram-CaseTest"),
        "resolved differently from its exact canonical ref name",
    );
    assert_refusal_contains(
        packed_admitted.revalidate(),
        "resolved differently from its exact canonical ref name",
    );
    fs::remove_file(&lower_ref).unwrap();

    // 4. Non-ASCII Unicode packed exact-case ref (`Ängram` at A) alongside a
    // differently cased loose ref (`ängram` at B): NTFS/APFS/casefolded ext4
    // fold non-ASCII case, and stored directory-entry verification must refuse
    // both admission and revalidation rather than certifying packed A while
    // Git resolves loose B.
    if !dir_is_case_insensitive(&heads_dir, ".engram-ä-probe", ".engram-Ä-probe") {
        return;
    }
    let upper_unicode = "Ängram";
    let lower_unicode = "ängram";
    run(
        &fixture.data,
        &[
            "symbolic-ref",
            "HEAD",
            &format!("refs/heads/{upper_unicode}"),
        ],
    );
    let upper_unicode_ref = fixture
        .code
        .join(format!(".git/refs/heads/{upper_unicode}"));
    let lower_unicode_ref = fixture
        .code
        .join(format!(".git/refs/heads/{lower_unicode}"));
    fs::write(&upper_unicode_ref, format!("{orphan_commit_a}\n")).unwrap();
    run(&fixture.code, &["pack-refs", "--all", "--prune"]);
    assert!(!upper_unicode_ref.exists());
    let unicode_admitted =
        DataWorktree::observe(&fixture.code, &fixture.data, upper_unicode).unwrap();
    assert_eq!(
        unicode_admitted.head.as_deref(),
        Some(orphan_commit_a.as_str())
    );
    unicode_admitted.revalidate().unwrap();

    fs::write(&lower_unicode_ref, format!("{orphan_commit_b}\n")).unwrap();
    assert_refusal_contains(
        DataWorktree::observe(&fixture.code, &fixture.data, upper_unicode),
        "resolved differently from its exact canonical ref name",
    );
    assert_refusal_contains(
        unicode_admitted.revalidate(),
        "resolved differently from its exact canonical ref name",
    );
}

fn assert_symlink_code_head_admission_and_refusals(
    fixture: &Fixture,
    code_branch: &str,
    code_commit_tip: &str,
    data_commit: &str,
) {
    assert_eq!(
        parse_symlink_head_target(Path::new("refs/heads/main")).unwrap(),
        "refs/heads/main"
    );
    assert_eq!(
        parse_symlink_head_target(Path::new("refs/heads/feature/sub")).unwrap(),
        "refs/heads/feature/sub"
    );
    assert_eq!(
        parse_symlink_head_target(Path::new("refs/heads/topic./child")).unwrap(),
        "refs/heads/topic./child"
    );
    assert_eq!(
        parse_symlink_head_target(Path::new("refs/heads/topic.LOCK")).unwrap(),
        "refs/heads/topic.LOCK"
    );
    for invalid_target in [
        "/etc/passwd",
        "../outside",
        "refs/heads/../other",
        "refs/heads/.invalid",
        "refs/heads/.hidden",
        "refs/heads/trailing.",
        "refs/heads/a..b",
        "refs/heads/name.lock",
        "refs/heads/a@{b}",
        "refs/heads/a~b",
        "refs/heads/a^b",
        "refs/heads/a:b",
        "refs/heads/a?b",
        "refs/heads/a*b",
        "refs/heads/a[b",
        "refs/heads/",
        "refs/heads/a//b",
        r"refs\heads\main",
        "HEAD",
        "refs/heads/with space",
    ] {
        assert!(
            parse_symlink_head_target(Path::new(invalid_target)).is_err(),
            "symlink HEAD target {invalid_target:?} must be refused"
        );
    }
    let oversized_target = format!("refs/heads/{}", "a".repeat(4096));
    assert!(parse_symlink_head_target(Path::new(&oversized_target)).is_err());
    #[cfg(not(unix))]
    let _ = (fixture, code_branch, code_commit_tip, data_commit);
    #[cfg(unix)]
    {
        let code_git_dir = fixture.code.join(".git");
        let code_head_path = code_git_dir.join("HEAD");
        fs::remove_file(&code_head_path).unwrap();
        std::os::unix::fs::symlink(code_branch, &code_head_path).unwrap();
        let (_, symlink_code_head) =
            git_code_paths_and_head_within(&fixture.code, Budget::PerQuery).unwrap();
        assert_eq!(symlink_code_head.as_deref(), Some(code_commit_tip));
        let symlink_head_ok =
            DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
        assert_eq!(symlink_head_ok.head.as_deref(), Some(data_commit));

        // Symlink-backed indirect code HEAD chain (`HEAD -> code-symlink-alias -> code_branch`).
        let symlink_alias_path = code_git_dir.join("refs/heads/code-symlink-alias");
        std::os::unix::fs::symlink(code_branch, &symlink_alias_path).unwrap();
        fs::remove_file(&code_head_path).unwrap();
        std::os::unix::fs::symlink("refs/heads/code-symlink-alias", &code_head_path).unwrap();
        let (_, symlink_chain_code_head) =
            git_code_paths_and_head_within(&fixture.code, Budget::PerQuery).unwrap();
        assert_eq!(symlink_chain_code_head.as_deref(), Some(code_commit_tip));
        let symlink_chain_ok =
            DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
        assert_eq!(symlink_chain_ok.head.as_deref(), Some(data_commit));
        fs::remove_file(&symlink_alias_path).unwrap();

        // Direct reader refuses non-`refs/` symlink targets without dereferencing.
        fs::remove_file(&code_head_path).unwrap();
        std::os::unix::fs::symlink("../outside", &code_head_path).unwrap();
        assert_refusal_contains(
            read_immediate_head_within(&fixture.code, &code_git_dir, Budget::PerQuery).map(|_| ()),
            "relative refs/ reference",
        );

        // A `refs/`-prefixed escaping symlink passes Git's `validate_headref`
        // discovery check and must be refused by Engram's own symlink parser.
        fs::remove_file(&code_head_path).unwrap();
        std::os::unix::fs::symlink("refs/heads/../../../outside", &code_head_path).unwrap();
        assert_refusal_contains(
            DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
            "relative refs/ reference",
        );
        fs::remove_file(&code_head_path).unwrap();
        fs::write(&code_head_path, format!("ref: {code_branch}\n")).unwrap();
    }
}

#[test]
fn admission_accepts_unborn_and_detached_code_and_refuses_non_commit_code_heads() {
    let fixture = Fixture::new();
    // Reuse an existing blob already committed in the fixture without hashing files on disk.
    let existing_blob = oid_line(&run(&fixture.code, &["rev-parse", "HEAD:code.rs"])).unwrap();
    let code_commit = oid_line(&run(&fixture.code, &["rev-parse", "HEAD"])).unwrap();
    let code_tree = oid_line(&run(&fixture.code, &["rev-parse", "HEAD^{tree}"])).unwrap();
    run(
        &fixture.code,
        &["tag", "-a", "annotated-code-tip", "-m", "Annotated tag"],
    );
    let code_tag = oid_line(&run(&fixture.code, &["rev-parse", "annotated-code-tip"])).unwrap();

    // Seed a populated orphan data commit so `git status` in the data worktree
    // compares against `refs/heads/engram-data` while we exercise a stray
    // `refs/tags/HEAD` across attached, detached, and unborn code HEAD states.
    fs::create_dir_all(fixture.data.join(".engram/tasks")).unwrap();
    fs::write(fixture.data.join(".engram/tasks/task-1.json"), b"{}\n").unwrap();
    run(&fixture.data, &["add", ".engram"]);
    run(&fixture.data, &["commit", "-m", "Seed orphan data"]);
    let data_commit = oid_line(&run(&fixture.data, &["rev-parse", "HEAD"])).unwrap();

    // Advance code history by one commit so `refs/tags/HEAD` points at an
    // earlier commit (`code_commit`) distinct from the live code tip
    // (`code_commit_tip`), proving the exact HEAD is resolved rather than the tag.
    fs::write(fixture.code.join("code.rs"), "fn main() { /* v2 */ }\n").unwrap();
    run(&fixture.code, &["add", "code.rs"]);
    run(&fixture.code, &["commit", "-m", "Advance code tip"]);
    let code_commit_tip = oid_line(&run(&fixture.code, &["rev-parse", "HEAD"])).unwrap();
    assert_ne!(code_commit_tip, code_commit);

    // Populated attached and detached code HEAD must still resolve the live
    // tip cleanly when a stray `refs/tags/HEAD` points at a different commit.
    let code_branch = String::from_utf8(run(&fixture.code, &["symbolic-ref", "HEAD"]))
        .unwrap()
        .trim()
        .to_owned();
    run(
        &fixture.code,
        &["update-ref", "refs/tags/HEAD", &code_commit],
    );
    let (_, attached_ambiguous_head) =
        git_code_paths_and_head_within(&fixture.code, Budget::PerQuery).unwrap();
    assert_eq!(
        attached_ambiguous_head.as_deref(),
        Some(code_commit_tip.as_str())
    );
    let attached_ambiguous_ok =
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    assert_eq!(
        attached_ambiguous_ok.head.as_deref(),
        Some(data_commit.as_str())
    );
    assert_symlink_code_head_admission_and_refusals(
        &fixture,
        &code_branch,
        &code_commit_tip,
        &data_commit,
    );

    run(&fixture.code, &["checkout", "--detach", &code_commit_tip]);
    let (_, detached_ambiguous_head) =
        git_code_paths_and_head_within(&fixture.code, Budget::PerQuery).unwrap();
    assert_eq!(
        detached_ambiguous_head.as_deref(),
        Some(code_commit_tip.as_str())
    );
    // Switching detached code HEAD at the `cat-file` boundary on the ambiguous
    // fallback must refuse rather than certifying the stale pre-switch OID.
    let code_head_file = fixture.code.join(".git/HEAD");
    let swapped_oid = format!("{code_commit}\n");
    let detached_cat_file_race = with_before_query(
        move |command| {
            if command == "cat-file" {
                fs::write(&code_head_file, &swapped_oid).unwrap();
            }
        },
        || git_code_paths_and_head_within(&fixture.code, Budget::PerQuery),
    );
    assert_refusal_contains(
        detached_cat_file_race,
        "code worktree HEAD changed during observation",
    );
    fs::write(
        fixture.code.join(".git/HEAD"),
        format!("{code_commit_tip}\n"),
    )
    .unwrap();
    let detached_ambiguous_ok =
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    assert_eq!(
        detached_ambiguous_ok.head.as_deref(),
        Some(data_commit.as_str())
    );

    // Unborn code branch with `refs/tags/HEAD` must still report unborn (`None`)
    // and populated-data admission must refuse with `code HEAD is absent`
    // without running `ls-tree` or `merge-base` against `refs/tags/HEAD`.
    run(
        &fixture.code,
        &["symbolic-ref", "HEAD", "refs/heads/unborn-code"],
    );
    let (_, observed_code_head) =
        git_code_paths_and_head_within(&fixture.code, Budget::PerQuery).unwrap();
    assert_eq!(
        observed_code_head, None,
        "tag named HEAD must not be mistaken for a committed code HEAD"
    );
    let (populated_result, populated_commands) =
        record_queries(|| DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"));
    assert_refusal_contains(populated_result, "code HEAD is absent");
    assert!(
        !populated_commands
            .iter()
            .any(|cmd| matches!(cmd.as_str(), "ls-tree" | "merge-base")),
        "tag named HEAD must not trigger ls-tree or merge-base: {populated_commands:?}"
    );

    // Reset `refs/tags/HEAD`, code branch, and verify packed-only code branch
    // resolves cleanly through the packed-only fast path before resetting to
    // an unborn data worktree for the remaining refusal cases.
    run(&fixture.code, &["update-ref", "-d", "refs/tags/HEAD"]);
    run(&fixture.code, &["symbolic-ref", "HEAD", &code_branch]);
    run(&fixture.code, &["pack-refs", "--all"]);
    let (_, packed_code_head) =
        git_code_paths_and_head_within(&fixture.code, Budget::PerQuery).unwrap();
    assert_eq!(packed_code_head.as_deref(), Some(code_commit_tip.as_str()));
    let packed_code_ok =
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    assert_eq!(packed_code_ok.head.as_deref(), Some(data_commit.as_str()));

    assert_case_folded_code_branch_admission(
        &fixture,
        &code_branch,
        &code_commit,
        &code_commit_tip,
        &data_commit,
    );
    run(
        &fixture.data,
        &["update-ref", "-d", "refs/heads/engram-data"],
    );
    run(&fixture.data, &["read-tree", "--empty"]);
    fs::remove_dir_all(fixture.data.join(".engram")).unwrap();

    // Detached code HEAD at a direct commit is admitted; detached at an
    // annotated tag or tree OID refuses directly.
    run(&fixture.code, &["checkout", "--detach", &code_commit]);
    let detached_ok = DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    assert!(detached_ok.head.is_none());
    fs::write(fixture.code.join(".git/HEAD"), format!("{code_tag}\n")).unwrap();
    assert_refusal_contains(
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
        "code HEAD must point directly to a commit",
    );
    fs::write(fixture.code.join(".git/HEAD"), format!("{code_tree}\n")).unwrap();
    assert_refusal_contains(
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
        "code HEAD must point directly to a commit",
    );

    // Unborn code checkout with unborn data worktree is admitted, and switching
    // code HEAD to a detached commit right before `show-ref` must refuse rather
    // than returning stale unborn `None`.
    run(
        &fixture.code,
        &["symbolic-ref", "HEAD", "refs/heads/unborn-code"],
    );
    let observed = DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    assert!(observed.head.is_none());

    // Switching an unborn code checkout's HEAD to a populated commit at the
    // `ls-files` boundary must refuse admission rather than skipping `ls-tree`.
    let code_head_path = fixture.code.join(".git/HEAD");
    let detached_at_ls_files = format!("{code_commit}\n");
    let ls_files_race = with_before_query(
        move |command| {
            if command == "ls-files" {
                fs::write(&code_head_path, &detached_at_ls_files).unwrap();
            }
        },
        || DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
    );
    assert_refusal_contains(
        ls_files_race,
        "code worktree HEAD changed during observation",
    );
    assert_separate_git_dir_ls_files_swap();
    assert_populated_code_head_mid_flight_races();
    run(
        &fixture.code,
        &["symbolic-ref", "HEAD", "refs/heads/unborn-code"],
    );
    let code_head_path = fixture.code.join(".git/HEAD");
    let detached_commit = format!("{code_commit}\n");
    let result = with_before_query(
        move |command| {
            if command == "show-ref" {
                fs::write(&code_head_path, &detached_commit).unwrap();
            }
        },
        || git_code_paths_and_head_within(&fixture.code, Budget::PerQuery),
    );
    assert_refusal_contains(result, "code worktree HEAD changed during observation");
    // Redirecting an intermediate code symref (`HEAD -> code-alias -> unborn-code`)
    // to a populated branch right before `show-ref` must also refuse rather
    // than returning stale unborn `None`.
    run(
        &fixture.code,
        &[
            "symbolic-ref",
            "refs/heads/code-alias",
            "refs/heads/unborn-code",
        ],
    );
    run(
        &fixture.code,
        &["symbolic-ref", "HEAD", "refs/heads/code-alias"],
    );
    let (_, alias_unborn) =
        git_code_paths_and_head_within(&fixture.code, Budget::PerQuery).unwrap();
    assert_eq!(alias_unborn, None);
    let alias_unborn_observe =
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    assert!(alias_unborn_observe.head.is_none());
    let alias_path = fixture.code.join(".git/refs/heads/code-alias");
    let populated_target = format!("ref: {code_branch}\n");
    let alias_race = with_before_query(
        move |command| {
            if command == "show-ref" {
                fs::write(&alias_path, &populated_target).unwrap();
            }
        },
        || git_code_paths_and_head_within(&fixture.code, Budget::PerQuery),
    );
    assert_refusal_contains(alias_race, "code worktree HEAD changed during observation");
    run(
        &fixture.code,
        &["symbolic-ref", "-d", "refs/heads/code-alias"],
    );
    run(
        &fixture.code,
        &["symbolic-ref", "HEAD", "refs/heads/unborn-code"],
    );

    // Tree, blob, annotated tag, missing-object, and corrupt loose refs in code
    // HEAD must refuse even when the data branch is unborn.
    let bad_code_ref = fixture.code.join(".git/refs/heads/unborn-code");
    fs::write(&bad_code_ref, format!("{code_tree}\n")).unwrap();
    assert_refusal_contains(
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
        "point directly to a commit, not tree",
    );

    fs::write(&bad_code_ref, format!("{existing_blob}\n")).unwrap();
    assert_refusal_contains(
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
        "point directly to a commit, not blob",
    );

    fs::write(&bad_code_ref, format!("{code_tag}\n")).unwrap();
    assert_refusal_contains(
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
        "point directly to a commit",
    );

    fs::write(&bad_code_ref, "1111111111111111111111111111111111111111\n").unwrap();
    assert_refusal_contains_any(
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
        &["for-each-ref", "corrupt, dangling, or unreadable"],
    );

    fs::write(&bad_code_ref, "not-an-oid\n").unwrap();
    assert_refusal_contains(
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
        "symbolic-ref",
    );

    // Removing the bad ref explicitly restores unborn code admission before
    // staging a reserved .engram-data entry in the code index.
    fs::remove_file(&bad_code_ref).unwrap();
    let restored = DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    assert!(restored.head.is_none());

    run(
        &fixture.code,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{existing_blob},{DIRECTORY_NAME}/staged.txt"),
        ],
    );
    assert_refusal_contains(
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data"),
        "code index tracks the reserved",
    );
}

fn assert_case_folded_code_branch_admission(
    fixture: &Fixture,
    code_branch: &str,
    code_commit: &str,
    code_commit_tip: &str,
    data_commit: &str,
) {
    // On case-insensitive filesystems, both packed and loose user code branches
    // under a differently-cased loose directory (e.g. `refs/heads/feature/b`
    // packed beside `Feature/other`, and loose `refs/heads/Feature/loose-case`
    // referenced as `refs/heads/feature/loose-case`) must still admit cleanly.
    run(
        &fixture.code,
        &["update-ref", "refs/heads/feature/b", code_commit_tip],
    );
    run(&fixture.code, &["pack-refs", "--all"]);
    run(
        &fixture.code,
        &["update-ref", "refs/heads/Feature/other", code_commit],
    );
    run(
        &fixture.code,
        &["symbolic-ref", "HEAD", "refs/heads/feature/b"],
    );
    let case_dir_code_ok =
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    assert_eq!(case_dir_code_ok.head.as_deref(), Some(data_commit));
    run(
        &fixture.code,
        &[
            "update-ref",
            "refs/heads/Feature/loose-case",
            code_commit_tip,
        ],
    );
    if fixture
        .code
        .join(".git/refs/heads/feature/loose-case")
        .exists()
    {
        run(
            &fixture.code,
            &["symbolic-ref", "HEAD", "refs/heads/feature/loose-case"],
        );
        let loose_case_code_ok =
            DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
        assert_eq!(loose_case_code_ok.head.as_deref(), Some(data_commit));

        // When an exact packed user code branch coexists with a differently
        // cased loose ref at a newer commit (`Feature/case-shadow` shadowing
        // packed `feature/case-shadow`), code HEAD resolution must return the
        // live Git tip (`code_commit_tip`) rather than the stale packed commit.
        run(
            &fixture.code,
            &["update-ref", "refs/heads/feature/case-shadow", code_commit],
        );
        run(&fixture.code, &["pack-refs", "--all"]);
        run(
            &fixture.code,
            &[
                "update-ref",
                "refs/heads/Feature/case-shadow",
                code_commit_tip,
            ],
        );
        run(
            &fixture.code,
            &["symbolic-ref", "HEAD", "refs/heads/feature/case-shadow"],
        );
        let (_, shadowed_code_head) =
            git_code_paths_and_head_within(&fixture.code, Budget::PerQuery).unwrap();
        assert_eq!(
            shadowed_code_head.as_deref(),
            Some(code_commit_tip),
            "case-folded loose code ref must shadow stale packed entry just like Git"
        );
        let shadowed_code_ok =
            DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
        assert_eq!(shadowed_code_ok.head.as_deref(), Some(data_commit));
        run(&fixture.code, &["symbolic-ref", "HEAD", code_branch]);
        run(
            &fixture.code,
            &["update-ref", "-d", "refs/heads/Feature/case-shadow"],
        );
        run(
            &fixture.code,
            &["update-ref", "-d", "refs/heads/feature/case-shadow"],
        );
    }
    run(&fixture.code, &["symbolic-ref", "HEAD", code_branch]);
    run(
        &fixture.code,
        &["update-ref", "-d", "refs/heads/Feature/loose-case"],
    );
    run(
        &fixture.code,
        &["update-ref", "-d", "refs/heads/Feature/other"],
    );
    run(&fixture.code, &["update-ref", "-d", "refs/heads/feature/b"]);
}

#[test]
fn reftable_data_worktree_admits_and_revalidates_unborn_and_populated() {
    let home = crate::test_support::temp_home().unwrap();
    let code = home.path().join("code");
    fs::create_dir_all(&code).unwrap();

    // Probe whether the installed Git supports `--ref-format=reftable` (Git 2.45+).
    let mut init = git::command(&code, &["init", "--ref-format=reftable", "-b", "main"]);
    init.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", code.join("absent-global-config"));
    if let Err(error) = git::run_query_command(
        init,
        "init",
        false,
        None,
        Duration::from_secs(30),
        git::QueryStderrPolicy::ErrorOnly,
    ) {
        let chain = format!("{error:#}").to_ascii_lowercase();
        let unsupported_reftable = chain.contains("unknown option `ref-format=reftable'")
            || chain.contains("unknown option 'ref-format=reftable'")
            || chain.contains("unknown option `ref-format'")
            || chain.contains("unknown option 'ref-format'")
            || chain.contains("unknown ref storage format")
            || chain.contains("invalid value for --ref-format")
            || chain.contains("unknown value for 'ref-format'")
            || chain.contains("unknown ref format");
        assert!(
            unsupported_reftable,
            "unexpected failure running `git init --ref-format=reftable`: {error:#}"
        );
        eprintln!(
            "SKIP reftable_data_worktree_admits_and_revalidates_unborn_and_populated: installed Git lacks reftable support ({error:#})"
        );
        return;
    }

    fs::write(code.join(".gitignore"), format!("/{DIRECTORY_NAME}/\n")).unwrap();
    fs::write(code.join("code.rs"), "fn main() {}\n").unwrap();
    fs::write(
        code.join(".engram-project"),
        "github.com/example/reftable\n",
    )
    .unwrap();
    run(&code, &["add", ".gitignore", "code.rs", ".engram-project"]);
    run(&code, &["commit", "-m", "Initial code"]);

    let data = code.join(DIRECTORY_NAME);
    run(
        &code,
        &[
            "worktree",
            "add",
            "--detach",
            "--no-checkout",
            data.to_str().unwrap(),
            "HEAD",
        ],
    );
    run(&data, &["symbolic-ref", "HEAD", "refs/heads/engram-data"]);
    run(&data, &["read-tree", "--empty"]);

    // In a reftable repository, `.git/refs/heads` is a regular compatibility
    // stub file; unborn admission and revalidation must succeed.
    assert!(code.join(".git/refs/heads").is_file());
    let unborn = DataWorktree::observe(&code, &data, "engram-data").unwrap();
    assert!(unborn.head.is_none());
    unborn.revalidate().unwrap();

    // Populating the orphan data branch must also admit and revalidate cleanly.
    fs::create_dir_all(data.join(".engram/tasks")).unwrap();
    fs::write(data.join(".engram/tasks/task-1.json"), b"{}\n").unwrap();
    run(&data, &["add", ".engram"]);
    run(&data, &["commit", "-m", "Seed reftable orphan data"]);
    let expected_head = oid_line(&run(&data, &["rev-parse", "HEAD"])).unwrap();

    let (populated_result, reftable_admit_cmds) =
        record_queries(|| DataWorktree::observe(&code, &data, "engram-data"));
    let populated = populated_result.unwrap();
    assert_eq!(populated.head.as_deref(), Some(expected_head.as_str()));
    assert!(
        reftable_admit_cmds.len() <= 10,
        "populated reftable admission must stay batched (<= 10 Git starts): {reftable_admit_cmds:?}"
    );
    let (reftable_reval_result, reftable_reval_cmds) = record_queries(|| populated.revalidate());
    reftable_reval_result.unwrap();
    assert!(
        reftable_reval_cmds.len() <= 1,
        "populated reftable revalidation must stay at <= 1 Git start: {reftable_reval_cmds:?}"
    );
    // Mutating `head` or `reference` on a retained reftable `DataWorktree`
    // must bypass the unchanged-manifest fast path and refuse revalidation.
    let mut mutated_head = populated.clone();
    mutated_head.head = Some("1111111111111111111111111111111111111111".to_owned());
    assert_refusal_contains(mutated_head.revalidate(), "HEAD changed since observation");
    let mut mutated_ref = populated.clone();
    mutated_ref.reference = "refs/heads/other-data".to_owned();
    assert_refusal_contains(mutated_ref.revalidate(), "HEAD changed since observation");

    // Reftable `publication_tip_matches` must not run a trailing `symbolic-ref`
    // after `for-each-ref`; concurrent branch advance or unborn materialization
    // is caught by comparing `reftable/tables.list` snapshots.
    let (reftable_pub_ok, reftable_pub_cmds) =
        record_queries(|| populated.publication_tip_matches());
    assert!(reftable_pub_ok.unwrap());
    assert_eq!(
        reftable_pub_cmds,
        vec!["symbolic-ref", "for-each-ref"],
        "reftable publication_tip_matches must not run a trailing symbolic-ref after for-each-ref"
    );

    // Prepare a second orphan commit OID to test late reftable ref updates.
    fs::write(data.join(".engram/tasks/task-2.json"), b"{}\n").unwrap();
    run(&data, &["add", ".engram"]);
    run(&data, &["commit", "-m", "Second reftable orphan data"]);
    let advanced_head = oid_line(&run(&data, &["rev-parse", "HEAD"])).unwrap();
    run(
        &data,
        &["update-ref", "refs/heads/engram-data", &expected_head],
    );

    let data_for_hook = data.clone();
    let advanced_for_hook = advanced_head.clone();
    let reftable_pub_race = with_before_query(
        move |command| {
            if command == "for-each-ref" {
                let mut cmd = git::command(
                    &data_for_hook,
                    &["update-ref", "refs/heads/engram-data", &advanced_for_hook],
                );
                assert!(cmd.status().unwrap().success());
            }
        },
        || populated.publication_tip_matches().unwrap(),
    );
    assert!(!reftable_pub_race);
    run(
        &data,
        &["update-ref", "refs/heads/engram-data", &expected_head],
    );

    // Manifest-only populated reftable race: switching `HEAD` to a symbolic
    // alias of `refs/heads/engram-data` right before `for-each-ref` keeps both
    // `%(HEAD) == "*"` and `expected_head` unchanged, so only the `tables.list`
    // comparison catches it in `publication_tip_matches` and `revalidate`.
    run(
        &data,
        &[
            "symbolic-ref",
            "refs/heads/reftable-alias",
            "refs/heads/engram-data",
        ],
    );
    let data_for_hook = data.clone();
    let reftable_alias_pub = with_before_query(
        move |command| {
            if command == "for-each-ref" {
                let mut cmd = git::command(
                    &data_for_hook,
                    &["symbolic-ref", "HEAD", "refs/heads/reftable-alias"],
                );
                assert!(cmd.status().unwrap().success());
            }
        },
        || populated.publication_tip_matches().unwrap(),
    );
    assert!(!reftable_alias_pub);
    run(&data, &["symbolic-ref", "HEAD", "refs/heads/engram-data"]);

    let data_for_hook = data.clone();
    let reftable_alias_revalidate = with_before_query(
        move |command| {
            if command == "for-each-ref" {
                let mut cmd = git::command(
                    &data_for_hook,
                    &["symbolic-ref", "HEAD", "refs/heads/reftable-alias"],
                );
                assert!(cmd.status().unwrap().success());
            }
        },
        || populated.revalidate(),
    );
    assert_refusal_contains(reftable_alias_revalidate, "HEAD changed since observation");
    run(&data, &["symbolic-ref", "HEAD", "refs/heads/engram-data"]);
    run(&data, &["symbolic-ref", "-d", "refs/heads/reftable-alias"]);

    // Late unborn reftable materialization AND manifest-only HEAD switch right
    // before `show-ref` (where `show-ref --exists` still exits 2 because the
    // unborn branch remains absent) must both refuse.
    run(
        &data,
        &["symbolic-ref", "HEAD", "refs/heads/reftable-unborn-race"],
    );
    let reftable_unborn_race = DataWorktree::observe(&code, &data, "reftable-unborn-race").unwrap();
    assert!(reftable_unborn_race.head.is_none());
    let data_for_hook = data.clone();
    let seed_for_hook = expected_head.clone();
    let reftable_unborn_fast_race = with_before_query(
        move |command| {
            if command == "rev-parse" {
                let mut cmd = git::command(
                    &data_for_hook,
                    &[
                        "update-ref",
                        "refs/heads/reftable-unborn-race",
                        &seed_for_hook,
                    ],
                );
                assert!(cmd.status().unwrap().success());
            }
        },
        || reftable_unborn_race.revalidate(),
    );
    assert_refusal_contains(reftable_unborn_fast_race, "HEAD changed since observation");
    run(
        &data,
        &["update-ref", "-d", "refs/heads/reftable-unborn-race"],
    );
    let data_for_hook = data.clone();
    let seed_for_hook = expected_head.clone();
    let reftable_unborn_result = with_before_query(
        move |command| {
            if command == "show-ref" {
                let mut cmd = git::command(
                    &data_for_hook,
                    &[
                        "update-ref",
                        "refs/heads/reftable-unborn-race",
                        &seed_for_hook,
                    ],
                );
                assert!(cmd.status().unwrap().success());
            }
        },
        || reftable_unborn_race.revalidate(),
    );
    assert_refusal_contains(reftable_unborn_result, "HEAD changed since observation");
    run(
        &data,
        &["update-ref", "-d", "refs/heads/reftable-unborn-race"],
    );

    let data_for_hook = data.clone();
    let reftable_unborn_switch = with_before_query(
        move |command| {
            if command == "show-ref" {
                let mut cmd = git::command(
                    &data_for_hook,
                    &["symbolic-ref", "HEAD", "refs/heads/engram-data"],
                );
                assert!(cmd.status().unwrap().success());
            }
        },
        || reftable_unborn_race.revalidate(),
    );
    assert_refusal_contains(reftable_unborn_switch, "HEAD changed since observation");
    run(&data, &["symbolic-ref", "HEAD", "refs/heads/engram-data"]);

    // Switching HEAD at the `status` boundary on reftable must also be caught
    // by `verify_observed_head_unchanged`'s post-status manifest comparison.
    let data_for_hook = data.clone();
    let reftable_status_switch = with_before_query(
        move |command| {
            if command == "status" {
                let mut cmd = git::command(
                    &data_for_hook,
                    &["symbolic-ref", "HEAD", "refs/heads/reftable-unborn-race"],
                );
                assert!(cmd.status().unwrap().success());
            }
        },
        || DataWorktree::observe(&code, &data, "engram-data"),
    );
    assert_refusal_contains(reftable_status_switch, "HEAD changed during observation");
    run(&data, &["symbolic-ref", "HEAD", "refs/heads/engram-data"]);
    populated.revalidate().unwrap();

    assert_reftable_code_head_edge_cases(&code, &data, &populated, &expected_head);
}

fn assert_reftable_code_head_edge_cases(
    code: &Path,
    data: &Path,
    populated: &DataWorktree,
    expected_head: &str,
) {
    // Exercise reftable detached-HEAD fast path (`ImmediateHead::Detached(None)`),
    // ambiguous detached fallback (`for-each-ref --include-root-refs -- HEAD`
    // with `refs/tags/HEAD` at an earlier commit), unborn code HEAD with both
    // direct and symbolic `refs/tags/HEAD -> refs/heads/main`, and detached
    // data-worktree refusal on reftable.
    let initial_code_commit = oid_line(&run(code, &["rev-parse", "HEAD"])).unwrap();
    fs::write(code.join("code.rs"), "fn main() { /* v2 */ }\n").unwrap();
    run(code, &["add", "code.rs"]);
    run(code, &["commit", "-m", "Advance reftable code"]);
    let newer_code_commit = oid_line(&run(code, &["rev-parse", "HEAD"])).unwrap();
    assert_ne!(newer_code_commit, initial_code_commit);

    run(code, &["checkout", "--detach", &newer_code_commit]);
    let (_, reftable_detached_fast_head) =
        git_code_paths_and_head_within(code, Budget::PerQuery).unwrap();
    assert_eq!(
        reftable_detached_fast_head.as_deref(),
        Some(newer_code_commit.as_str())
    );
    let reftable_detached_fast = DataWorktree::observe(code, data, "engram-data").unwrap();
    assert_eq!(reftable_detached_fast.head.as_deref(), Some(expected_head));

    run(
        code,
        &["update-ref", "refs/tags/HEAD", &initial_code_commit],
    );
    let (_, reftable_detached_fallback_head) =
        git_code_paths_and_head_within(code, Budget::PerQuery).unwrap();
    assert_eq!(
        reftable_detached_fallback_head.as_deref(),
        Some(newer_code_commit.as_str())
    );
    let reftable_detached_admitted = DataWorktree::observe(code, data, "engram-data").unwrap();
    assert_eq!(
        reftable_detached_admitted.head.as_deref(),
        Some(expected_head)
    );

    run(
        code,
        &["symbolic-ref", "HEAD", "refs/heads/unborn-reftable-code"],
    );
    let (_, reftable_unborn_head) = git_code_paths_and_head_within(code, Budget::PerQuery).unwrap();
    assert_eq!(reftable_unborn_head, None);
    assert_refusal_contains(
        DataWorktree::observe(code, data, "engram-data"),
        "code HEAD is absent",
    );

    // Symbolic DWIM ref `refs/tags/HEAD -> refs/heads/main` while real `HEAD`
    // targets an unborn branch must still report unborn (`None`) and refuse
    // populated data admission rather than certifying `refs/heads/main`.
    run(code, &["symbolic-ref", "refs/tags/HEAD", "refs/heads/main"]);
    let (_, reftable_unborn_symtag_head) =
        git_code_paths_and_head_within(code, Budget::PerQuery).unwrap();
    assert_eq!(reftable_unborn_symtag_head, None);
    assert_refusal_contains(
        DataWorktree::observe(code, data, "engram-data"),
        "code HEAD is absent",
    );

    run(code, &["update-ref", "--no-deref", "-d", "refs/tags/HEAD"]);
    run(code, &["symbolic-ref", "HEAD", "refs/heads/main"]);

    // Updating an unrelated ref (e.g., background fetch advancing a
    // remote-tracking ref in the shared reftable stack) during
    // `publication_tip_matches`, `observe`, unborn `revalidate`, or detached
    // code HEAD resolution must retry under a fresh manifest bracket instead
    // of reporting false HEAD movement.
    let code_for_pub_hook = code.to_path_buf();
    let tip_for_pub_hook = initial_code_commit.clone();
    let pub_fired = std::sync::atomic::AtomicBool::new(false);
    let unrelated_pub_ok = with_before_query(
        move |command| {
            if command == "for-each-ref"
                && !pub_fired.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                let mut cmd = git::command(
                    &code_for_pub_hook,
                    &[
                        "update-ref",
                        "refs/remotes/origin/unrelated-pub",
                        &tip_for_pub_hook,
                    ],
                );
                assert!(cmd.status().unwrap().success());
            }
        },
        || populated.publication_tip_matches().unwrap(),
    );
    assert!(
        unrelated_pub_ok,
        "unrelated reftable ref update during publication_tip_matches must not report HEAD moved"
    );

    // If the selected data branch itself advances during the drift-retry
    // window, `publication_tip_matches` must return `false` rather than
    // certifying the stale pre-advance tip.
    let code_for_adv_hook = code.to_path_buf();
    let initial_for_adv_hook = initial_code_commit.clone();
    let second_for_adv_hook = newer_code_commit.clone();
    let adv_calls = std::sync::atomic::AtomicUsize::new(0);
    let advanced_on_retry_matches = with_before_query(
        move |command| {
            if command == "for-each-ref" {
                let call = adv_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if call == 0 {
                    let mut cmd = git::command(
                        &code_for_adv_hook,
                        &[
                            "update-ref",
                            "refs/remotes/origin/unrelated-pub-retry",
                            &initial_for_adv_hook,
                        ],
                    );
                    assert!(cmd.status().unwrap().success());
                } else if call == 1 {
                    let mut cmd = git::command(
                        &code_for_adv_hook,
                        &["update-ref", "refs/heads/engram-data", &second_for_adv_hook],
                    );
                    assert!(cmd.status().unwrap().success());
                }
            }
        },
        || populated.publication_tip_matches().unwrap(),
    );
    assert!(
        !advanced_on_retry_matches,
        "reftable drift retry must re-read the live data tip instead of certifying a stale OID"
    );
    run(
        code,
        &["update-ref", "refs/heads/engram-data", expected_head],
    );
    run(
        code,
        &[
            "update-ref",
            "-d",
            "refs/remotes/origin/unrelated-pub-retry",
        ],
    );

    let code_for_status_hook = code.to_path_buf();
    let tip_for_status_hook = newer_code_commit.clone();
    let status_fired = std::sync::atomic::AtomicBool::new(false);
    let unrelated_observe = with_before_query(
        move |command| {
            if command == "status" && !status_fired.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                let mut cmd = git::command(
                    &code_for_status_hook,
                    &[
                        "update-ref",
                        "refs/remotes/origin/unrelated-status",
                        &tip_for_status_hook,
                    ],
                );
                assert!(cmd.status().unwrap().success());
            }
        },
        || DataWorktree::observe(code, data, "engram-data"),
    )
    .unwrap();
    assert_eq!(unrelated_observe.head.as_deref(), Some(expected_head));

    // Unborn data revalidation with an unrelated reftable ref update at the
    // `show-ref` boundary must succeed via the fresh manifest-bracketed retry.
    run(
        data,
        &["symbolic-ref", "HEAD", "refs/heads/reftable-unborn-drift"],
    );
    let unborn_drift = DataWorktree::observe(code, data, "reftable-unborn-drift").unwrap();
    assert!(unborn_drift.head.is_none());
    run(
        code,
        &[
            "update-ref",
            "refs/remotes/origin/unrelated-pre-unborn",
            &initial_code_commit,
        ],
    );
    let code_for_unborn_hook = code.to_path_buf();
    let tip_for_unborn_hook = newer_code_commit.clone();
    let unborn_fired = std::sync::atomic::AtomicBool::new(false);
    with_before_query(
        move |command| {
            if command == "show-ref"
                && !unborn_fired.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                let mut cmd = git::command(
                    &code_for_unborn_hook,
                    &[
                        "update-ref",
                        "refs/remotes/origin/unrelated-unborn",
                        &tip_for_unborn_hook,
                    ],
                );
                assert!(cmd.status().unwrap().success());
            }
        },
        || unborn_drift.revalidate(),
    )
    .unwrap();
    run(data, &["symbolic-ref", "HEAD", "refs/heads/engram-data"]);

    // Detached reftable code HEAD resolution with an unrelated ref update at
    // the `for-each-ref` boundary must succeed with the live detached commit.
    run(code, &["checkout", "--detach", &newer_code_commit]);
    let code_for_detached_hook = code.to_path_buf();
    let tip_for_detached_hook = initial_code_commit.clone();
    let detached_fired = std::sync::atomic::AtomicBool::new(false);
    let (_, unrelated_detached_head) = with_before_query(
        move |command| {
            if command == "for-each-ref"
                && !detached_fired.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                let mut cmd = git::command(
                    &code_for_detached_hook,
                    &[
                        "update-ref",
                        "refs/remotes/origin/unrelated-detached",
                        &tip_for_detached_hook,
                    ],
                );
                assert!(cmd.status().unwrap().success());
            }
        },
        || git_code_paths_and_head_within(code, Budget::PerQuery),
    )
    .unwrap();
    assert_eq!(
        unrelated_detached_head.as_deref(),
        Some(newer_code_commit.as_str())
    );
    // Exercise the reftable bracket + single drift retry in
    // `resolve_non_utf8_code_head_within` directly.
    run(code, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    let reftable_git_dir = code.join(".git");
    let code_for_nonutf8_hook = code.to_path_buf();
    let tip_for_nonutf8_hook = initial_code_commit.clone();
    let nonutf8_fired = std::sync::atomic::AtomicBool::new(false);
    let (reftable_nonutf8_head, reftable_nonutf8_manifest) = with_before_query(
        move |command| {
            if command == "show-ref"
                && !nonutf8_fired.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                let mut cmd = git::command(
                    &code_for_nonutf8_hook,
                    &[
                        "update-ref",
                        "refs/remotes/origin/unrelated-nonutf8",
                        &tip_for_nonutf8_hook,
                    ],
                );
                assert!(cmd.status().unwrap().success());
            }
        },
        || {
            resolve_non_utf8_code_head_within(
                code,
                &reftable_git_dir,
                &reftable_git_dir,
                Budget::PerQuery,
            )
        },
    )
    .unwrap();
    assert_eq!(
        reftable_nonutf8_head.as_deref(),
        Some(newer_code_commit.as_str())
    );
    assert!(
        reftable_nonutf8_manifest.is_some(),
        "reftable non-UTF-8 fallback must return the confirming tables.list manifest"
    );
    run(code, &["checkout", "--detach", &newer_code_commit]);
    for stale_ref in [
        "refs/remotes/origin/unrelated-pub",
        "refs/remotes/origin/unrelated-status",
        "refs/remotes/origin/unrelated-pre-unborn",
        "refs/remotes/origin/unrelated-unborn",
        "refs/remotes/origin/unrelated-detached",
        "refs/remotes/origin/unrelated-nonutf8",
    ] {
        run(code, &["update-ref", "-d", stale_ref]);
    }
    run(data, &["checkout", "--detach", expected_head]);
    assert_refusal_contains(
        DataWorktree::observe(code, data, "engram-data"),
        "not attached to the selected data branch",
    );
    assert_refusal_contains(populated.revalidate(), "HEAD changed since observation");
}

#[test]
fn non_utf8_code_head_fallback_handles_ambiguous_unborn_and_non_commit_heads() {
    let fixture = Fixture::new();
    let initial_commit = oid_line(&run(&fixture.code, &["rev-parse", "HEAD"])).unwrap();
    let existing_blob = oid_line(&run(&fixture.code, &["rev-parse", "HEAD:code.rs"])).unwrap();
    fs::write(fixture.code.join("code.rs"), "fn main() { /* v2 */ }\n").unwrap();
    run(&fixture.code, &["add", "code.rs"]);
    run(&fixture.code, &["commit", "-m", "Advance code"]);
    let tip_commit = oid_line(&run(&fixture.code, &["rev-parse", "HEAD"])).unwrap();
    assert_ne!(tip_commit, initial_commit);
    let code_branch = String::from_utf8(run(&fixture.code, &["symbolic-ref", "HEAD"]))
        .unwrap()
        .trim()
        .to_owned();

    let git_dir = fixture.code.join(".git");
    // Populated branch with stray `refs/tags/HEAD` must still return live root HEAD.
    run(
        &fixture.code,
        &["update-ref", "refs/tags/HEAD", &initial_commit],
    );
    assert_eq!(
        resolve_non_utf8_code_head_within(&fixture.code, &git_dir, &git_dir, Budget::PerQuery)
            .unwrap()
            .0
            .as_deref(),
        Some(tip_commit.as_str())
    );
    // Moving the same code branch to another commit at the `cat-file` boundary
    // on the files backend must be caught by the trailing root-HEAD re-read.
    let code_for_advance = fixture.code.clone();
    let branch_for_advance = code_branch.clone();
    let older_commit = initial_commit.clone();
    let files_tip_race = with_before_query(
        move |command| {
            if command == "cat-file" {
                let mut cmd = git::command(
                    &code_for_advance,
                    &["update-ref", &branch_for_advance, &older_commit],
                );
                assert!(cmd.status().unwrap().success());
            }
        },
        || resolve_non_utf8_code_head_within(&fixture.code, &git_dir, &git_dir, Budget::PerQuery),
    );
    assert_refusal_contains(
        files_tip_race,
        "code worktree HEAD changed during observation",
    );
    run(&fixture.code, &["update-ref", &code_branch, &tip_commit]);

    // Unborn branch with direct or symbolic `refs/tags/HEAD` must return unborn (`None`).
    run(
        &fixture.code,
        &["symbolic-ref", "HEAD", "refs/heads/unborn-fallback"],
    );
    assert_eq!(
        resolve_non_utf8_code_head_within(&fixture.code, &git_dir, &git_dir, Budget::PerQuery)
            .unwrap()
            .0,
        None
    );
    run(
        &fixture.code,
        &["symbolic-ref", "refs/tags/HEAD", &code_branch],
    );
    assert_eq!(
        resolve_non_utf8_code_head_within(&fixture.code, &git_dir, &git_dir, Budget::PerQuery)
            .unwrap()
            .0,
        None
    );
    run(
        &fixture.code,
        &["update-ref", "--no-deref", "-d", "refs/tags/HEAD"],
    );

    // A non-UTF-8 descendant ref in `packed-refs` under an unborn branch prefix
    // must not fail UTF-8 decoding during `for-each-ref` fallback filtering.
    let packed_path = fixture.code.join(".git/packed-refs");
    let mut packed_bytes = b"# pack-refs with: peeled fully-peeled sorted \n".to_vec();
    packed_bytes.extend_from_slice(tip_commit.as_bytes());
    packed_bytes.extend_from_slice(b" refs/heads/engram-data/child-\xff\n");
    fs::write(&packed_path, &packed_bytes).unwrap();
    let unborn_with_nonutf8_child =
        DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    assert!(unborn_with_nonutf8_child.head.is_none());
    unborn_with_nonutf8_child.revalidate().unwrap();
    fs::remove_file(&packed_path).unwrap();

    // Annotated tag, blob, missing OID, and corrupt loose ref must refuse.
    run(
        &fixture.code,
        &["tag", "-a", "annotated-fallback", "-m", "Tag", &tip_commit],
    );
    let tag_oid = oid_line(&run(&fixture.code, &["rev-parse", "annotated-fallback"])).unwrap();
    let fallback_ref = fixture.code.join(".git/refs/heads/unborn-fallback");
    fs::write(&fallback_ref, format!("{tag_oid}\n")).unwrap();
    assert_refusal_contains(
        resolve_non_utf8_code_head_within(&fixture.code, &git_dir, &git_dir, Budget::PerQuery),
        "code HEAD must point directly to a commit",
    );
    fs::write(&fallback_ref, format!("{existing_blob}\n")).unwrap();
    assert_refusal_contains(
        resolve_non_utf8_code_head_within(&fixture.code, &git_dir, &git_dir, Budget::PerQuery),
        "code HEAD must point directly to a commit",
    );
    fs::write(&fallback_ref, "1111111111111111111111111111111111111111\n").unwrap();
    assert!(
        resolve_non_utf8_code_head_within(&fixture.code, &git_dir, &git_dir, Budget::PerQuery)
            .is_err()
    );
    fs::write(&fallback_ref, "not-an-oid\n").unwrap();
    assert!(
        resolve_non_utf8_code_head_within(&fixture.code, &git_dir, &git_dir, Budget::PerQuery)
            .is_err()
    );
    fs::remove_file(&fallback_ref).unwrap();

    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let raw_branch = b"refs/heads/non-utf8-\xff";
        let raw_branch_os = OsStr::from_bytes(raw_branch);
        let mut head_bytes = b"ref: ".to_vec();
        head_bytes.extend_from_slice(raw_branch);
        head_bytes.push(b'\n');

        // Direct non-UTF-8 unborn branch with stray `refs/tags/HEAD`.
        run(
            &fixture.code,
            &["update-ref", "refs/tags/HEAD", &initial_commit],
        );
        fs::write(fixture.code.join(".git/HEAD"), &head_bytes).unwrap();
        let (_, direct_unborn) =
            git_code_paths_and_head_within(&fixture.code, Budget::PerQuery).unwrap();
        assert_eq!(direct_unborn, None);

        // Direct non-UTF-8 populated branch with stray `refs/tags/HEAD`.
        let mut update = git::command(&fixture.code, &["update-ref"]);
        update
            .arg(raw_branch_os)
            .arg(&tip_commit)
            .stderr(std::process::Stdio::piped());
        let update_output = update.output().unwrap();
        if !update_output.status.success() {
            // Filesystems such as macOS APFS reject invalid UTF-8 filenames
            // (EILSEQ) for loose refs; verify the filesystem enforces UTF-8
            // filenames and seed the exact same non-UTF-8 branch in packed-refs.
            let probe_path = fixture
                .code
                .join(".git/refs/heads")
                .join(OsStr::from_bytes(b".non-utf8-probe-\xff"));
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&probe_path)
            {
                Ok(_) => {
                    let _ = fs::remove_file(&probe_path);
                    panic!(
                        "git update-ref failed on a filesystem allowing non-UTF-8 filenames: {}",
                        String::from_utf8_lossy(&update_output.stderr)
                    );
                }
                Err(error)
                    if error.raw_os_error() == Some(rustix::io::Errno::ILSEQ.raw_os_error()) =>
                {
                    assert!(
                        !packed_path.exists(),
                        "packed-refs should be absent before seeding non-UTF-8 ref"
                    );
                    let mut non_utf8_packed =
                        b"# pack-refs with: peeled fully-peeled sorted \n".to_vec();
                    non_utf8_packed.extend_from_slice(tip_commit.as_bytes());
                    non_utf8_packed.push(b' ');
                    non_utf8_packed.extend_from_slice(raw_branch);
                    non_utf8_packed.push(b'\n');
                    fs::write(&packed_path, &non_utf8_packed).unwrap();
                }
                Err(error) => {
                    panic!(
                        "git update-ref failed ({}) and non-UTF-8 filename probe failed unexpectedly: {error}",
                        String::from_utf8_lossy(&update_output.stderr)
                    );
                }
            }
        }
        let (_, direct_populated) =
            git_code_paths_and_head_within(&fixture.code, Budget::PerQuery).unwrap();
        assert_eq!(direct_populated.as_deref(), Some(tip_commit.as_str()));

        // Indirect ASCII alias -> non-UTF-8 branch with stray `refs/tags/HEAD`.
        fs::write(
            fixture.code.join(".git/refs/heads/alias-non-utf8"),
            &head_bytes,
        )
        .unwrap();
        run(
            &fixture.code,
            &["symbolic-ref", "HEAD", "refs/heads/alias-non-utf8"],
        );
        let (_, alias_populated) =
            git_code_paths_and_head_within(&fixture.code, Budget::PerQuery).unwrap();
        assert_eq!(alias_populated.as_deref(), Some(tip_commit.as_str()));
    }
}
