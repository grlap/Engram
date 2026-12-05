//! Actual Git transport against a private bare remote. Only the process/HTTPS
//! adapter is replaced; canonical progress, retention and driver decisions run
//! through their ordinary implementation. No installed store or remote is used.

use super::*;
use std::{path::PathBuf, process::Output};

const BRANCH: &str = "refs/heads/engram-data";

struct GitFixture {
    left: PathBuf,
    right: PathBuf,
    config: PathBuf,
    race: bool,
    unknown: bool,
    pushes: usize,
}

fn git(root: &Path, config: &Path, args: &[&str]) -> Output {
    super::super::super::command::local(root, &[])
        .env("GIT_CONFIG_GLOBAL", config)
        .env("GIT_CONFIG_SYSTEM", config)
        .env("GIT_ALLOW_PROTOCOL", "file")
        .env("LC_ALL", "C")
        .args([
            "-c",
            "protocol.file.allow=always",
            "-c",
            "user.name=Publication fixture",
            "-c",
            "user.email=publication@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap()
}

fn ok(root: &Path, config: &Path, args: &[&str]) -> String {
    let output = git(root, config, args);
    assert!(
        output.status.success(),
        "fixture Git failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

impl GitFixture {
    fn advance_right(&self) {
        ok(&self.right, &self.config, &["fetch", "origin", BRANCH]);
        ok(
            &self.right,
            &self.config,
            &["reset", "--hard", "FETCH_HEAD"],
        );
        ok(
            &self.right,
            &self.config,
            &[
                "commit",
                "--allow-empty",
                "-m",
                "Advance concurrent data history",
            ],
        );
        ok(
            &self.right,
            &self.config,
            &["push", "--porcelain", "origin", BRANCH],
        );
    }

    fn retain(&self, input: &mut InspectedExchange, commit: &str) {
        let output = git(&self.left, &self.config, &["cat-file", "commit", commit]);
        assert!(output.status.success());
        let observed = crate::task_sync::git::observe_commit(commit, &output.stdout).unwrap();
        input.intent.commit.oid = observed.oid;
        input.intent.commit.tree = observed.tree;
        input.intent.commit.parents = observed.parents;
        input.intent.commit.raw_bytes_fingerprint = observed.raw_bytes_fingerprint;
        save_commit(input);
        ok(
            &self.left,
            &self.config,
            &["update-ref", &input.intent.commit.retention_ref, commit],
        );
    }
}

impl AttemptIo for GitFixture {
    fn revalidate(&mut self, input: &InspectedExchange) -> impl Future<Output = Result<()>> {
        ready_on_poll(move || {
            input.recheck_files()?;
            ensure!(
                ok(&self.left, &self.config, &["symbolic-ref", "HEAD"]) == BRANCH,
                "fixture data branch changed"
            );
            ensure!(
                ok(&self.left, &self.config, &["rev-parse", "HEAD"]) == input.intent.commit.oid,
                "fixture selected head changed"
            );
            ensure!(
                ok(
                    &self.left,
                    &self.config,
                    &["rev-parse", &input.intent.commit.retention_ref]
                ) == input.intent.commit.oid,
                "fixture retained pin changed"
            );
            Ok(())
        })
    }

    fn tip(&mut self) -> impl Future<Output = Result<Option<String>>> {
        ready_on_poll(move || {
            let output = git(
                &self.left,
                &self.config,
                &["ls-remote", "--refs", "origin", BRANCH],
            );
            ensure!(output.status.success(), "fixture remote observation failed");
            selected_tip(&output.stdout, BRANCH)
        })
    }

    fn fetch(&mut self, tip: &str) -> impl Future<Output = Result<String>> {
        ready_on_poll(move || {
            let reference = format!("refs/engram-exchange/fixture/publication/{tip}");
            ok(
                &self.left,
                &self.config,
                &[
                    "fetch",
                    "--no-tags",
                    "--no-write-fetch-head",
                    "origin",
                    &format!("{tip}:{reference}"),
                ],
            );
            ensure!(
                ok(&self.left, &self.config, &["rev-parse", &reference]) == tip,
                "fixture fetched pin differs"
            );
            Ok(reference)
        })
    }

    fn ancestor(&mut self, tip: &str, commit: &str) -> impl Future<Output = Result<bool>> {
        ready_on_poll(move || {
            Ok(ok(
                &self.left,
                &self.config,
                &["rev-list", "--max-count=1", tip, "--not", commit, "--"],
            )
            .is_empty())
        })
    }

    fn push(&mut self, commit: &str) -> impl Future<Output = std::result::Result<(), RunError>> {
        ready_on_poll(move || {
            self.pushes += 1;
            if std::mem::take(&mut self.unknown) {
                return Err(RunError::Process);
            }
            if std::mem::take(&mut self.race) {
                self.advance_right();
            }
            let output = git(
                &self.left,
                &self.config,
                &[
                    "push",
                    "--porcelain",
                    "origin",
                    &format!("{commit}:{BRANCH}"),
                ],
            );
            if output.status.success() {
                return Ok(());
            }
            Err(super::super::super::push::classify_failure(
                RunError::Git,
                output.status.code(),
                &output.stdout,
                commit,
                BRANCH,
            ))
        })
    }
}

fn copy_dir_recursive(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let file_type = entry.file_type().unwrap();
        let target = destination.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

struct SeededRepos {
    _home: crate::test_support::TempHome,
    bare: PathBuf,
    left: PathBuf,
    right: PathBuf,
    seed: String,
    local: String,
}

impl SeededRepos {
    fn build() -> Self {
        let home = crate::test_support::temp_home().unwrap();
        let config = home.path().join("empty-config");
        fs::write(&config, b"").unwrap();
        let bare = home.path().join("data.git");
        let left = home.path().join("left");
        let right = home.path().join("right");
        let seed_binding = binding(home.path());
        fs::create_dir_all(&seed_binding.repository.git_directory).unwrap();
        let mut seed_store = SqliteStore::open(&seed_binding.store.database).unwrap();
        let id = seed_store
            .activate_task_sync_binding(&seed_binding)
            .unwrap();
        let original = input(&seed_store, &id, &seed_binding);
        drop(seed_store);
        fs::create_dir_all(&left).unwrap();
        ok(
            home.path(),
            &config,
            &["init", "--bare", bare.to_str().unwrap()],
        );
        ok(&left, &config, &["init", "--initial-branch=engram-data"]);
        // A valid shared TaskTree is carried unchanged while concurrent empty
        // data commits exercise ancestry and publication races.
        let folder = left.join(".engram");
        fs::create_dir(&folder).unwrap();
        fs::write(
            folder.join("project.json"),
            original.tree.documents().unwrap()["project.json"].clone(),
        )
        .unwrap();
        ok(&left, &config, &["add", ".engram/project.json"]);
        ok(&left, &config, &["commit", "-m", "Seed shared data"]);
        let seed = ok(&left, &config, &["rev-parse", "HEAD"]);
        ok(
            &left,
            &config,
            &["remote", "add", "origin", bare.to_str().unwrap()],
        );
        ok(&left, &config, &["push", "origin", BRANCH]);
        ok(
            home.path(),
            &config,
            &[
                "clone",
                "--branch",
                "engram-data",
                bare.to_str().unwrap(),
                right.to_str().unwrap(),
            ],
        );
        ok(
            &left,
            &config,
            &["commit", "--allow-empty", "-m", "Retain local data history"],
        );
        let local = ok(&left, &config, &["rev-parse", "HEAD"]);
        Self {
            _home: home,
            bare,
            left,
            right,
            seed,
            local,
        }
    }

    async fn run_case(&self, push_race: bool, finish: &str) {
        let home = crate::test_support::temp_home().unwrap();
        let mut binding = binding(home.path());
        let config = home.path().join("empty-config");
        fs::write(&config, b"").unwrap();
        let bare = home.path().join("data.git");
        let right = home.path().join("right");
        copy_dir_recursive(&self.bare, &bare);
        copy_dir_recursive(&self.left, &binding.repository.main_checkout);
        copy_dir_recursive(&self.right, &right);
        ok(
            &binding.repository.main_checkout,
            &config,
            &["remote", "set-url", "origin", bare.to_str().unwrap()],
        );
        ok(
            &right,
            &config,
            &["remote", "set-url", "origin", bare.to_str().unwrap()],
        );
        binding.repository.git_directory = binding.repository.main_checkout.join(".git");
        let mut store = SqliteStore::open(&binding.store.database).unwrap();
        let id = store.activate_task_sync_binding(&binding).unwrap();
        let mut original = input(&store, &id, &binding);
        let mut io = GitFixture {
            left: binding.repository.main_checkout.clone(),
            right,
            config,
            race: push_race,
            unknown: false,
            pushes: 0,
        };
        original.intent.expected_head = Some(self.seed.clone());
        io.retain(&mut original, &self.local);
        let prepared = prepare(&mut store, &original);
        let request = CompletedExchangeRequest {
            binding: id.clone(),
            intent: original.intent.clone(),
        };
        if !push_race {
            io.advance_right();
        }
        let PublicationAttempt::ReconciliationRequired { failure, .. } =
            publish_with(&mut store, &original, &request, &mut io)
                .await
                .unwrap()
        else {
            panic!("actual data divergence must request reconciliation");
        };
        assert_eq!(
            matches!(failure, OutgoingFailure::NonFastForward { .. }),
            push_race
        );
        assert_eq!(io.pushes, usize::from(push_race));
        let tip = failure.fetched_tip().to_owned();
        let mut resolved = input(&store, &id, &binding);
        resolved.intent.expected_head = Some(self.local.clone());
        let selected = ok(
            &io.left,
            &io.config,
            &[
                "commit-tree",
                &original.intent.commit.tree,
                "-p",
                &self.local,
                "-p",
                &tip,
                "-m",
                "Retain agent-resolved data parents",
            ],
        );
        io.retain(&mut resolved, &selected);
        ok(
            &io.left,
            &io.config,
            &["update-ref", BRANCH, &selected, &self.local],
        );
        store
            .record_task_sync_exchange_progress(
                &resolved,
                OutgoingProgress::Reconciled {
                    prepared,
                    reconciliation: Box::new(OutgoingReconciliation::Resolved {
                        failure,
                        resolved: Box::new(resolved.intent.clone()),
                    }),
                },
                chrono::Utc::now(),
            )
            .unwrap();
        match finish {
            "ancestry_stop" => io.advance_right(),
            "push_stop" => io.race = true,
            "unknown" => io.unknown = true,
            _ => {}
        }
        let result = publish_with(&mut store, &resolved, &request, &mut io)
            .await
            .unwrap();
        assert_eq!(
            matches!(result, PublicationAttempt::Confirmed { .. }),
            finish == "confirmed"
        );
        assert_eq!(
            matches!(result, PublicationAttempt::Stopped { .. }),
            finish.ends_with("stop")
        );
        assert_eq!(
            matches!(result, PublicationAttempt::Unknown { .. }),
            finish == "unknown"
        );
        assert_eq!(
            io.pushes,
            usize::from(push_race) + usize::from(finish != "ancestry_stop")
        );
        let pushes = io.pushes;
        drop(store);
        let mut store = SqliteStore::open(&binding.store.database).unwrap();
        assert_eq!(
            publish_with(&mut store, &resolved, &request, &mut io)
                .await
                .unwrap(),
            result
        );
        assert_eq!(io.pushes, pushes);
        assert_eq!(
            store
                .completed_task_sync_exchange(&request)
                .unwrap()
                .is_some(),
            finish == "confirmed"
        );
        if finish == "confirmed" {
            assert_eq!(io.tip().await.unwrap().as_deref(), Some(selected.as_str()));
        }
        assert_eq!(
            ok(
                &io.left,
                &io.config,
                &["rev-list", "--parents", "-n", "1", &selected]
            ),
            format!("{selected} {} {tip}", self.local)
        );
        assert!(store.verify_all().unwrap().is_healthy());
    }
}

async fn run_both_refusals(finish: &str) {
    let seeded = SeededRepos::build();
    for push_race in [false, true] {
        seeded.run_case(push_race, finish).await;
    }
}

#[tokio::test]
async fn two_clones_reconcile_both_refusals_once_and_confirm() {
    run_both_refusals("confirmed").await;
}

#[tokio::test]
async fn two_clones_reconcile_both_refusals_once_and_preserve_ancestry_stop() {
    run_both_refusals("ancestry_stop").await;
}

#[tokio::test]
async fn two_clones_reconcile_both_refusals_once_and_preserve_push_stop() {
    run_both_refusals("push_stop").await;
}

#[tokio::test]
async fn two_clones_reconcile_both_refusals_once_and_preserve_unknown_outcome() {
    run_both_refusals("unknown").await;
}
