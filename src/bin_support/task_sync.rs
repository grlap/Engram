//! Planning interchange commands and local receiver diagnostics.

mod basis;

use super::attribution::{ShellWorkAttribution, resolve_shell_work_attribution};
use anyhow::{Context, Result};
use engram::{
    LocalWorkService, ProjectId, SessionId,
    storage::{TaskSyncImportResult, TaskSyncTaskStatus},
    task_sync::{
        data_worktree::{CommandRead, ReadSelection},
        directory,
        folder_resolution::TaskComparisonOutput,
        memories::ImportOutcome,
        setup,
    },
    terminal_error_line,
    work_service::{
        AbortConflictMode, CommittedSyncImports, CompletionImportRefusal, CompletionImportStage,
        FolderGitConflict, FolderSyncOptions, FolderSyncReceipt, SyncApplication,
        SyncCliInvocation, SyncConflictAction, SyncPublication,
    },
};
use std::process::ExitCode;
use std::{
    collections::BTreeMap,
    io::{self, Write as _},
    path::{Path, PathBuf},
};

// A partial folder import keeps admitted changes but must not advance the
// caller's incoming-commit base as if every incoming document was consumed.
const PARTIAL_IMPORT_EXIT: u8 = 3;
const REDACTOR_NOTICE: &str = "REDACTOR: development no-op; task planning fields are shared text";

#[derive(Debug, clap::Args)]
pub(crate) struct SyncIdentity {
    #[arg(long, env = "ENGRAM_ACTOR_ID", global = true)]
    actor_id: Option<String>,
    #[arg(long, env = "ENGRAM_SESSION_ID", global = true)]
    session_id: Option<String>,
    #[arg(long, env = "ENGRAM_ACTOR_CONTEXT", global = true)]
    actor_context: Option<String>,
    #[arg(long, global = true)]
    source_skill: Option<String>,
}

#[derive(Debug, clap::Args)]
pub(crate) struct TaskSyncArgs {
    /// Explicit global selectors for a copyable conflict continuation.
    #[arg(skip)]
    invocation: Box<SyncCliInvocation>,
    #[command(flatten)]
    identity: SyncIdentity,
    #[command(subcommand)]
    operation: TaskSyncCommand,
}

#[derive(Debug, clap::Args)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "both CLI spellings share the same flat switches and clap constraints"
)]
pub(crate) struct SyncOptions {
    #[arg(long, default_value = "origin")]
    remote: String,
    #[arg(long, default_value = "engram-data")]
    branch: String,
    /// This host's export alias. Required for its first notes-enabled export.
    /// Eligible machine activity can be shared under this alias even with notes off.
    #[arg(long)]
    origin_machine: Option<String>,
    /// Opt an enrolled data branch into sharing project memories.
    /// Sync includes memories automatically once the branch carries them.
    #[arg(long)]
    include_memories: bool,
    /// Prepare the exchange locally without publishing.
    #[arg(long)]
    no_push: bool,
    /// Require complete local application before publishing, including on retry.
    #[arg(long)]
    require_full_apply: bool,
    /// Write true task-text comparison files to a new directory outside
    /// the shared data worktree instead of embedding operands in errors.
    #[arg(long)]
    comparison_dir: Option<PathBuf>,
    /// Validate and publish a text-resolved isolated conflict by its conflict id.
    #[arg(long, conflicts_with = "abort_conflict")]
    resolve_conflict: Option<String>,
    /// Cancel an open isolated conflict by its conflict id.
    #[arg(long, conflicts_with = "resolve_conflict")]
    abort_conflict: Option<String>,
    /// With --abort-conflict: keep agent-edited files on disk while closing the conflict.
    #[arg(long, requires = "abort_conflict", conflicts_with = "discard_edits")]
    keep_files: bool,
    /// With --abort-conflict: discard agent-edited files and remove the conflict worktree.
    #[arg(long, requires = "abort_conflict", conflicts_with = "keep_files")]
    discard_edits: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Debug, clap::Subcommand)]
enum TaskSyncCommand {
    /// Run a full two-way exchange, the task-data equivalent of git pull plus git push.
    ///
    /// Pushes to the configured remote, which may be public. Keep private
    /// information out of tasks and project memories. Use --no-push to prepare
    /// the exchange locally without publishing.
    Sync(SyncOptions),
    /// Execute one explicit ledger/data step; never dispatches network or merges.
    Step {
        /// Typed action as JSON or @FILE; retain it unchanged for exact retries.
        #[arg(long)]
        request: String,
    },
    /// Read selected family capture and coverage; never imports or publishes.
    Progress {
        #[arg(long)]
        binding: engram::ObjectId,
    },
    /// Create or lock the fixed .engram-data orphan worktree; no commit or network.
    DataInit {
        #[arg(long, default_value = "engram-data")]
        branch: String,
    },
    /// Retain an exact staged data commit; never advances the branch or pushes.
    DataCommit {
        #[arg(long, default_value = "engram-data")]
        branch: String,
        /// Exact commit selection as JSON or @FILE; keep it for replay.
        #[arg(long)]
        request: String,
    },
    /// Run an explicit cold custody audit; never enables ordinary managed writes.
    CustodyAudit {
        /// Exact typed audit request as JSON or @FILE; retain it for retries.
        #[arg(long)]
        request: String,
    },
    /// Read the logical producing origin; never enrolls or repairs continuity.
    Origin,
    /// Explicitly enroll this project-local store, or fork a named predecessor.
    OriginEnroll {
        #[arg(long)]
        operation: uuid::Uuid,
        #[arg(long)]
        predecessor: Option<engram::ObjectId>,
    },
    /// Create a new local successor after cloning, rewind or migration import.
    OriginRecover {
        #[arg(long)]
        operation: uuid::Uuid,
        #[arg(long)]
        predecessor: engram::ObjectId,
        #[arg(long, value_parser = ["db-only-clone", "same-origin-rewind", "migration-import"])]
        cause: String,
    },
    /// Release only an exact recovery intent proven uncommitted, keeping history.
    OriginRecoveryCancel {
        #[arg(long)]
        operation: uuid::Uuid,
        #[arg(long)]
        predecessor: engram::ObjectId,
        #[arg(long, value_parser = ["db-only-clone", "same-origin-rewind", "migration-import"])]
        cause: String,
    },
    /// Cancel an exact uncommitted enrollment intent, preserving all artifacts.
    OriginCancel {
        #[arg(long)]
        operation: uuid::Uuid,
        #[arg(long)]
        predecessor: Option<engram::ObjectId>,
    },
    /// Inspect this receiver's recorded task folder heads without running an exchange.
    Basis {
        /// Emit compact JSON.
        #[arg(long)]
        json: bool,
    },
    /// Observe this project's host-local opt-in without opening SQLite.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Explicitly opt in; this does not materialize or export shared files.
    Enable {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        user_instruction: Option<String>,
    },
    /// Opt out without removing shared files.
    Disable {
        #[arg(long)]
        json: bool,
    },
    /// Prepare a complete candidate, serializing only changed tasks, with local progress.
    Prepare {
        directory: PathBuf,
        #[arg(long)]
        progress_directory: PathBuf,
        #[arg(long, requires = "origin_machine")]
        include_notes: bool,
        /// Include native activity under this asserted alias, also when notes are off.
        #[arg(long)]
        origin_machine: Option<String>,
        /// Discard a valid completed baseline; existing output is preserved.
        #[arg(long)]
        rebaseline: bool,
    },
    /// Prepare private setup intent and proposed edits; does not enable exchange.
    SetupPrepare {
        repository: PathBuf,
        #[arg(long)]
        branch: String,
        #[arg(long, value_parser = ["public", "private"])]
        visibility: String,
        #[arg(long)]
        readership: String,
        #[arg(long, requires = "origin_machine")]
        include_notes: bool,
        #[arg(long)]
        origin_machine: Option<String>,
    },
    /// Materialize selected preparation bytes in the data worktree; no commit or network.
    SetupMaterialize {
        repository: PathBuf,
        #[arg(long)]
        setup_operation: uuid::Uuid,
        #[arg(long)]
        prepared_operation: uuid::Uuid,
        #[arg(long)]
        progress_directory: PathBuf,
        #[arg(long)]
        candidate_directory: PathBuf,
    },
    /// Publish .engram in the dedicated data worktree, or replay identical bytes.
    Export {
        directory: PathBuf,
        #[arg(long, default_value = "engram-data")]
        branch: String,
        /// Include eligible generic/status notes and report omissions.
        #[arg(long, requires = "origin_machine")]
        include_notes: bool,
        /// Include native activity under this asserted alias, also when notes are off.
        /// Imported notes and activity retain their original aliases.
        #[arg(long)]
        origin_machine: Option<String>,
        /// Include `Internal` project-memory histories under the memory profile.
        #[arg(long)]
        include_memories: bool,
        /// Explicit retained pre-export .engram folder for interrupted memory publication.
        #[arg(long, requires = "include_memories")]
        memory_recovery_basis: Option<PathBuf>,
        /// Compared inputs for an already authored common-prefix memory merge.
        #[arg(long, requires = "include_memories")]
        memory_resolution: Option<PathBuf>,
        /// Explicitly retire unseen selected revisions of this locally forgotten key.
        #[arg(long, requires = "include_memories", value_name = "KEY")]
        retire_unseen: Vec<String>,
        /// Write the complete folder and record it afresh, instead of only the
        /// tasks changed since the last recorded export or import.
        #[arg(long)]
        rebuild: bool,
        /// Print the receipt as JSON, and a refusal as a JSON error with its code on stderr.
        #[arg(long)]
        json: bool,
    },
    /// Apply the dedicated data worktree's .engram against this host's own basis.
    /// After an empty bootstrap from a commit, use ordinary import to retry.
    Import {
        directory: PathBuf,
        #[arg(long, default_value = "engram-data")]
        branch: String,
        /// This host's saved pre-merge export project.json, used with `--rebuild`.
        /// An ordinary import uses the recorded last import or confirmed export.
        #[arg(long, value_name = "PROJECT_JSON", conflicts_with = "empty_basis")]
        basis: Option<PathBuf>,
        /// Bootstrap an empty project with no prior task-sync baseline.
        #[arg(long)]
        empty_basis: bool,
        /// Import the complete folder against `--basis` and record it afresh,
        /// instead of only the paths changed since the last recorded import.
        #[arg(long)]
        rebuild: bool,
        /// Run the whole import, then roll it back.
        #[arg(long)]
        dry_run: bool,
        /// Consume the advertised memory component after task application.
        #[arg(long)]
        include_memories: bool,
        /// Apply only these task IDs from the data branch's committed HEAD.
        #[arg(long = "task", value_name = "UUID", conflicts_with_all = [
            "basis", "empty_basis", "rebuild", "include_memories", "task_resolution", "memory_resolution"
        ])]
        tasks: Vec<uuid::Uuid>,
        /// Import a committed agent resolution against its exact task-text comparisons.
        #[arg(long, value_name = "JSON", conflicts_with_all = ["basis", "empty_basis", "rebuild"])]
        task_resolution: Option<PathBuf>,
        /// Per-key compared merge inputs or seed manifests as bounded JSON.
        #[arg(long, requires = "include_memories")]
        memory_resolution: Option<PathBuf>,
        /// Explicit one-time fallback for manifest-bound untagged old seeds.
        #[arg(long, requires = "memory_resolution")]
        mark_untagged_seeds: bool,
        /// Print a refusal as a JSON error with its code on stderr.
        #[arg(long)]
        json: bool,
    },
}

impl TaskSyncArgs {
    pub(crate) fn sync(identity: SyncIdentity, options: SyncOptions) -> Self {
        Self {
            invocation: Box::default(),
            identity,
            operation: TaskSyncCommand::Sync(options),
        }
    }

    pub(crate) fn record_invocation(
        &mut self,
        command: &clap::ArgMatches,
        home: Option<&Path>,
        project_file: Option<&Path>,
    ) {
        if !matches!(self.operation, TaskSyncCommand::Sync(_)) {
            return;
        }
        // The same clap flags also accept environment defaults. Never
        // echo ambient identity or context into a recovery command.
        let explicit = |name: &str| {
            if command.value_source(name) == Some(clap::parser::ValueSource::CommandLine) {
                command.get_one::<String>(name).cloned()
            } else {
                None
            }
        };
        *self.invocation = SyncCliInvocation {
            home: home.map(Path::to_owned),
            project_file: project_file.map(Path::to_owned),
            actor_id: explicit("actor_id"),
            session_id: explicit("session_id"),
            actor_context: explicit("actor_context"),
            source_skill: explicit("source_skill"),
        };
    }

    pub(crate) fn settings_action(
        &self,
    ) -> Option<(engram::task_sync::settings::Action, bool, Option<&str>)> {
        use engram::task_sync::settings::Action;
        match &self.operation {
            TaskSyncCommand::Status { json } => Some((Action::Status, *json, None)),
            TaskSyncCommand::Enable {
                json,
                user_instruction,
            } => Some((Action::Enable, *json, user_instruction.as_deref())),
            TaskSyncCommand::Disable { json } => Some((Action::Disable, *json, None)),
            _ => None,
        }
    }
}

pub(crate) fn settings_resolution_error(args: &TaskSyncArgs) -> Result<bool> {
    if let TaskSyncCommand::Basis { json } = args.operation {
        basis::print_error("project_selection_failed", json);
        return Ok(true);
    }
    let Some((action, json, _)) = args.settings_action() else {
        return Ok(false);
    };
    let error = engram::task_sync::settings::Error::new(
        None,
        action,
        "project_selection_failed",
        "select a valid project marker and Engram home",
        None,
    );
    settings_error(&error, json)?;
    Ok(true)
}

fn settings_error(error: &engram::task_sync::settings::Error, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(error)?);
    } else {
        eprintln!("{error}");
    }
    Ok(())
}

fn run_settings(database: PathBuf, project: ProjectId, args: &TaskSyncArgs) -> Result<bool> {
    use engram::task_sync::settings::{Action, Error, Request};
    let (action, json, instruction) = args.settings_action().expect("settings command selected");
    let attribution = if action == Action::Status {
        None
    } else if let Ok(attribution) = resolve_shell_work_attribution(
        args.identity.actor_id.clone(),
        args.identity.session_id.clone(),
    ) {
        Some(attribution)
    } else {
        let error = Error::new(
            Some(&project),
            action,
            "invalid_attribution",
            "current actor or session attribution is invalid",
            Some(engram::task_sync::settings::read(&database, &project)),
        );
        settings_error(&error, json)?;
        return Ok(false);
    };
    let service = LocalWorkService::new_with_attribution(
        database,
        project,
        attribution
            .as_ref()
            .map_or_else(String::new, |value| value.actor_id.clone()),
        SessionId(
            attribution
                .as_ref()
                .map_or_else(String::new, |value| value.session_id.clone()),
        ),
        args.identity.source_skill.clone(),
        args.identity.actor_context.clone(),
        attribution
            .as_ref()
            .map_or_else(engram::WorkAttributionDefaults::default, |value| {
                value.defaults
            }),
    );
    let outcome = service.task_sync_settings(
        &Request {
            action,
            user_instruction: instruction.map(str::to_owned),
        },
        chrono::Utc::now(),
    );
    if let Some(attribution) = attribution {
        attribution.print_notices();
    }
    match outcome {
        Ok(status) => {
            if json {
                println!("{}", serde_json::to_string(&status)?);
            } else {
                println!("{}\n{}", status.reason, status.effect);
            }
            Ok(true)
        }
        Err(error) => {
            settings_error(&error, json)?;
            Ok(false)
        }
    }
}

fn recovery_request(
    operation: uuid::Uuid,
    predecessor: engram::ObjectId,
    cause: &str,
) -> Result<engram::task_sync::origin::recovery::RecoveryRequest> {
    use engram::task_sync::origin::recovery::{RecoveryCause, RecoveryRequest};
    let cause = match cause {
        "db-only-clone" => RecoveryCause::DbOnlyClone,
        "same-origin-rewind" => RecoveryCause::SameOriginRewind,
        "migration-import" => RecoveryCause::MigrationImport,
        _ => anyhow::bail!("unsupported origin recovery cause"),
    };
    Ok(RecoveryRequest {
        operation,
        predecessor,
        cause,
    })
}

pub(crate) async fn run(
    database: PathBuf,
    project: ProjectId,
    project_file: &Path,
    args: TaskSyncArgs,
) -> Result<ExitCode> {
    let basis_json = match &args.operation {
        TaskSyncCommand::Basis { json } => Some(*json),
        _ => None,
    };
    let result = Box::pin(engram::operation_time::observe(
        "task-sync command",
        run_observed(database, project, project_file, args),
    ))
    .await;
    // Basis handles all lookup failures itself. Only shell attribution can
    // fail before dispatch, and its raw error must stay out of the report.
    if let Some(json) = basis_json
        && result.is_err()
    {
        basis::print_error("invalid_attribution", json);
        return Ok(ExitCode::FAILURE);
    }
    result
}

async fn run_observed(
    database: PathBuf,
    project: ProjectId,
    project_file: &Path,
    args: TaskSyncArgs,
) -> Result<ExitCode> {
    if args.settings_action().is_some() {
        return run_settings(database, project, &args).map(|success| {
            if success {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        });
    }
    let attribution =
        resolve_shell_work_attribution(args.identity.actor_id, args.identity.session_id)?;
    let selected_project = project.clone();
    let service = LocalWorkService::new_with_attribution(
        database,
        project,
        attribution.actor_id.clone(),
        SessionId(attribution.session_id.clone()),
        args.identity.source_skill.clone(),
        args.identity.actor_context.clone(),
        attribution.defaults,
    );
    if let TaskSyncCommand::Basis { json } = args.operation {
        return Ok(basis::run(&service.into_read_only(), json));
    }
    if let TaskSyncCommand::SetupPrepare {
        repository,
        branch,
        visibility,
        readership,
        include_notes,
        origin_machine,
    } = args.operation
    {
        let receipt = service.prepare_task_sync_setup(
            project_file,
            &repository,
            &branch,
            setup::Assertions {
                visibility,
                readership,
                include_notes,
                origin_machine,
                profile: engram::task_sync::FORMAT.into(),
            },
        )?;
        attribution.print_notices();
        println!("{}", serde_json::to_string_pretty(&receipt)?);
        return Ok(ExitCode::SUCCESS);
    }
    match args.operation {
        TaskSyncCommand::Sync(options) => {
            return Box::pin(run_sync_command(
                &service,
                project_file,
                &attribution,
                &args.invocation,
                options,
            ))
            .await;
        }
        TaskSyncCommand::Step { request } => {
            let request = crate::parse_bounded_json_input::<engram::task_sync::driver::StepRequest>(
                &request,
                "task exchange step",
                2 * 1024 * 1024,
            )?;
            let receipt = Box::pin(service.task_sync_exchange_step(
                &request,
                engram::task_sync::exchange::RunLimits::default(),
                &engram::task_sync::exchange::Cancellation::default(),
            ))
            .await?;
            attribution.print_notices();
            println!("{}", serde_json::to_string_pretty(&receipt)?);
        }
        TaskSyncCommand::Progress { binding } => {
            let receipt = service.task_sync_family_frontiers(&binding, chrono::Utc::now())?;
            attribution.print_notices();
            println!("{}", serde_json::to_string_pretty(&receipt)?);
        }
        TaskSyncCommand::DataInit { branch } => {
            let receipt = service.initialize_task_sync_data_worktree(project_file, &branch)?;
            attribution.print_notices();
            println!("{}", serde_json::to_string_pretty(&receipt)?);
        }
        TaskSyncCommand::DataCommit { branch, request } => {
            service.require_task_sync_enabled()?;
            let request = crate::parse_bounded_json_input::<
                engram::task_sync::data_worktree::StagedCommitRequest,
            >(&request, "staged data commit request", 128 * 1024)?;
            let receipt = service.create_task_sync_data_commit(project_file, &branch, &request)?;
            attribution.print_notices();
            println!("{}", serde_json::to_string_pretty(&receipt)?);
        }
        TaskSyncCommand::CustodyAudit { request } => {
            // Admission precedes reading a request file, repository or SQLite.
            service.require_task_sync_enabled()?;
            let request = crate::parse_bounded_json_input::<
                engram::task_sync::delta::CustodyAuditRequest,
            >(&request, "custody audit request", 16 * 1024)?;
            attribution.print_notices();
            let receipt = if matches!(
                request.seed,
                engram::task_sync::delta::CustodySeedSelection::IncomingDataCommit { .. }
            ) {
                service
                    .audit_task_sync_incoming_data_commit(
                        &request,
                        engram::task_sync::exchange::RunLimits::default(),
                        &engram::task_sync::exchange::Cancellation::default(),
                    )
                    .await?
            } else {
                service.audit_task_sync_custody(&request, chrono::Utc::now())?
            };
            println!("{}", serde_json::to_string_pretty(&receipt)?);
        }
        TaskSyncCommand::OriginRecoveryCancel {
            operation,
            predecessor,
            cause,
        } => {
            let request = recovery_request(operation, predecessor, &cause)?;
            attribution.print_notices();
            let cancelled =
                service.cancel_task_sync_origin_recovery(&request, chrono::Utc::now())?;
            println!("{}", serde_json::json!({ "cancelled": cancelled }));
        }
        TaskSyncCommand::OriginRecover {
            operation,
            predecessor,
            cause,
        } => {
            let request = recovery_request(operation, predecessor, &cause)?;
            attribution.print_notices();
            let receipt = service.recover_task_sync_origin(&request, chrono::Utc::now())?;
            println!("{}", serde_json::to_string_pretty(&receipt)?);
        }
        TaskSyncCommand::OriginCancel {
            operation,
            predecessor,
        } => {
            attribution.print_notices();
            let cancelled = service.cancel_task_sync_origin_enrollment(
                &engram::task_sync::origin::EnrollRequest {
                    operation,
                    predecessor,
                },
                chrono::Utc::now(),
            )?;
            println!("{}", serde_json::json!({ "cancelled": cancelled }));
        }
        TaskSyncCommand::Origin => {
            println!(
                "{}",
                serde_json::to_string_pretty(&service.task_sync_origin(chrono::Utc::now())?)?
            );
        }
        TaskSyncCommand::OriginEnroll {
            operation,
            predecessor,
        } => {
            // The current command has its own attribution; an exact retry
            // returns the original immutable enrollment and its original actor.
            attribution.print_notices();
            let origin = service.enroll_task_sync_origin(
                &engram::task_sync::origin::EnrollRequest {
                    operation,
                    predecessor,
                },
                chrono::Utc::now(),
            )?;
            println!("{}", serde_json::to_string_pretty(&origin)?);
        }
        TaskSyncCommand::Basis { .. }
        | TaskSyncCommand::Status { .. }
        | TaskSyncCommand::Enable { .. }
        | TaskSyncCommand::Disable { .. } => unreachable!("handled before exchange dispatch"),
        TaskSyncCommand::Prepare {
            directory,
            progress_directory,
            include_notes,
            origin_machine,
            rebaseline,
        } => {
            let profile = engram::task_sync::progress::ExportProfile {
                include_notes,
                origin_machine,
            };
            let result = service.prepare_task_tree(
                &directory,
                &progress_directory,
                &profile,
                rebaseline,
                chrono::Utc::now(),
            )?;
            attribution.print_notices();
            eprintln!("REDACTOR: development no-op; task planning fields are shared text");
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        TaskSyncCommand::SetupPrepare { .. } => {
            unreachable!("setup preparation handled before exchange dispatch")
        }
        TaskSyncCommand::SetupMaterialize {
            repository,
            setup_operation,
            prepared_operation,
            progress_directory,
            candidate_directory,
        } => {
            let receipt = service.materialize_task_sync_setup(
                project_file,
                &setup::MaterializeSelection {
                    repository: materialization_path(repository)?,
                    setup_operation,
                    prepared_operation,
                    progress_directory: materialization_path(progress_directory)?,
                    candidate_directory: materialization_path(candidate_directory)?,
                },
            )?;
            attribution.print_notices();
            println!("{}", serde_json::to_string_pretty(&receipt)?);
        }
        operation @ (TaskSyncCommand::Export { .. } | TaskSyncCommand::Import { .. }) => {
            return run_folder_exchange(
                &service,
                project_file,
                &selected_project,
                &attribution,
                operation,
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn run_sync_command(
    service: &LocalWorkService,
    project_file: &Path,
    attribution: &ShellWorkAttribution,
    invocation: &SyncCliInvocation,
    args: SyncOptions,
) -> Result<ExitCode> {
    eprintln!("{REDACTOR_NOTICE}");
    let conflict_action = if let Some(id) = args.resolve_conflict.as_deref() {
        SyncConflictAction::Resolve(id)
    } else if let Some(id) = args.abort_conflict.as_deref() {
        SyncConflictAction::Abort {
            id,
            mode: if args.keep_files {
                AbortConflictMode::KeepFiles
            } else if args.discard_edits {
                AbortConflictMode::DiscardEdits
            } else {
                AbortConflictMode::RefuseIfEdited
            },
        }
    } else {
        SyncConflictAction::None
    };
    let mut comparisons = args.comparison_dir.clone().map(TaskComparisonOutput::new);
    let mut result = Box::pin(service.sync_task_folder_from_cli(
        project_file,
        &FolderSyncOptions {
            remote: &args.remote,
            branch: &args.branch,
            origin_machine: args.origin_machine.as_deref(),
            no_push: args.no_push,
            require_full_apply: args.require_full_apply,
            include_memories: args.include_memories,
            conflict_action,
        },
        print_memory_retirement,
        comparisons.as_mut(),
        invocation,
        args.json,
    ))
    .await;
    if let Some((directory, output)) = args.comparison_dir.as_ref().zip(comparisons.as_mut()) {
        if let Err(error) = &mut result
            && let Some(conflict) = error.downcast_mut::<FolderGitConflict>()
        {
            conflict.move_comparisons_to(output);
        }
        match output.write() {
            Ok(true) => eprintln!(
                "Task comparison files written to {}",
                engram::terminal_error_command(&directory.display().to_string())
            ),
            Ok(false) => {}
            Err(error) => eprintln!(
                "Could not write task comparison files: {}",
                terminal_error_line(&error.to_string())
            ),
        }
    }
    let receipt = match result {
        Ok(receipt) => receipt,
        Err(error) => {
            let conflict = error.downcast_ref::<FolderGitConflict>();
            let merge_refusal = if comparisons.is_none() {
                conflict
                    .filter(|c| !c.has_other_conflicts())
                    .and_then(FolderGitConflict::completion_refusal)
            } else {
                None
            };
            let refusal =
                merge_refusal.or_else(|| error.downcast_ref::<CompletionImportRefusal>().cloned());
            if let Some(status) = error.downcast_ref::<engram::work_service::PublicationStatus>() {
                if args.json {
                    let mut receipt = serde_json::to_value(status)?;
                    if status.publication != SyncPublication::Indeterminate {
                        receipt["pushed"] = (status.publication == SyncPublication::Pushed).into();
                    }
                    println!("{receipt}");
                } else if conflict.is_some() || refusal.is_some() {
                    eprintln!("{status}");
                }
            }
            if let Some(refusal) = refusal {
                write_completion_refusal(&error, conflict, &refusal, &args)?;
                return Ok(ExitCode::FAILURE);
            }
            let Some(conflict) = conflict else {
                return Err(error);
            };
            let mut output = io::BufWriter::new(io::stderr().lock());
            write!(
                output,
                "error: {conflict} conflict_id={} conflict_worktree={} local_parent={} incoming_parent={}",
                conflict.conflict_id(),
                engram::terminal_error_command(&conflict.conflict_worktree().display().to_string()),
                conflict.local_parent(),
                conflict.incoming_parent(),
            )?;
            if comparisons.is_none() {
                write!(output, " git_task_conflicts=")?;
                conflict.write_json(&mut output)?;
            }
            writeln!(output)?;
            output.flush()?;
            return Ok(ExitCode::FAILURE);
        }
    };
    if let Some(notice) = &receipt.conflict_notice {
        eprintln!("{}", terminal_error_line(notice));
    }
    if let Some(notice) = &receipt.retry_notice {
        eprintln!("{}", terminal_error_line(notice));
    }
    for withheld in &receipt.withheld_memories {
        eprintln!("Memory key {} withheld: {}", withheld.key, withheld.reason);
    }
    for task in &receipt.withheld_tasks {
        eprintln!(
            "Task {} withheld from export until pending task {} is admitted. Retry sync after that task is reconciled.",
            task.task.0, task.blocked_by.0
        );
    }
    for task in &receipt.held_tasks {
        eprint!(
            "Task {} still held: {}",
            task.task.0,
            terminal_error_line(task.reason.as_deref().unwrap_or("reason unavailable"))
        );
        if !args.json
            && let Some(detail) = &task.detail
        {
            eprint!(" {}", engram::terminal_error_command(detail));
        }
        eprintln!();
    }
    attribution.print_notices();
    print_sync_receipt(
        &receipt,
        args.no_push,
        args.json,
        args.abort_conflict.as_deref(),
    )
}

fn write_completion_refusal(
    error: &anyhow::Error,
    conflict: Option<&FolderGitConflict>,
    refusal: &CompletionImportRefusal,
    args: &SyncOptions,
) -> io::Result<()> {
    let mut output = io::stderr().lock();
    if let Some(imports) = conflict
        .map(FolderGitConflict::earlier_imports)
        .or_else(|| error.downcast_ref::<CommittedSyncImports>())
    {
        imports.write_counts(&mut output)?;
    }
    write!(
        output,
        "error: sync refused {} candidate_application=rolled_back candidate_publication=not_attempted",
        refusal.format_task_fields(),
    )?;
    if refusal.other_unapplied_tasks != 0 {
        write!(
            output,
            " other_unapplied_tasks={}",
            refusal.other_unapplied_tasks
        )?;
    }
    let conflict_id = conflict.map(FolderGitConflict::conflict_id).or({
        // Resolution admission runs only after the supplied ID is matched
        // against the saved conflict.
        match refusal.stage {
            CompletionImportStage::Resolution => args.resolve_conflict.as_deref(),
            _ => None,
        }
    });
    if let Some(id) = conflict_id {
        write!(
            output,
            " conflict_id={id} next=--resolve-conflict cancel=--abort-conflict"
        )?;
    }
    writeln!(output, ": {}", refusal.kind.summary())?;
    if let Some(advice) = CompletionImportRefusal::git_upgrade_hint(error) {
        writeln!(output, "{advice}")?;
        if args.comparison_dir.is_some() {
            writeln!(output, "Use a fresh --comparison-dir.")?;
        }
    }
    if conflict_id.is_some() {
        let multiple =
            !refusal.additional_tasks.is_empty() || !refusal.other_blocking_tasks.is_empty();
        let reported_noun = if multiple {
            "reported tasks"
        } else {
            "reported task"
        };
        let isolated_noun = if multiple {
            "isolated tasks"
        } else {
            "isolated task"
        };
        if let Some(conflict) = conflict
            && (matches!(refusal.stage, CompletionImportStage::FastForward)
                || refusal.kind.is_acceptance())
        {
            writeln!(
                output,
                "Edit the {reported_noun} under {} and resume with `{}`.",
                engram::terminal_error_command(
                    &conflict
                        .conflict_worktree()
                        .join(".engram")
                        .display()
                        .to_string()
                ),
                conflict.resolution_command(),
            )?;
        }
        writeln!(
            output,
            "Correct the {isolated_noun} and resume with --resolve-conflict, the conflict ID, and the original options. To cancel, use --abort-conflict with the conflict ID and original branch. Use --keep-files to preserve your edits or --discard-edits to discard them. To retry the comparison, use the original options and a fresh --comparison-dir."
        )?;
    }
    Ok(())
}

fn print_sync_receipt(
    receipt: &FolderSyncReceipt,
    no_push: bool,
    json: bool,
    aborted_conflict: Option<&str>,
) -> Result<ExitCode> {
    let push_skipped =
        no_push && receipt.remote_head.as_deref() != Some(receipt.local_head.as_str());
    if json {
        println!("{}", serde_json::to_string_pretty(receipt)?);
    } else if let Some(conflict_id) = aborted_conflict {
        println!("Aborted sync conflict {conflict_id}");
        if let Some(status) = &receipt.publication_status {
            println!("{status}");
        }
    } else if let Some(status) = &receipt.publication_status {
        println!("{status} local_head={}", receipt.local_head);
    } else if !receipt.held_tasks.is_empty() || !receipt.withheld_tasks.is_empty() {
        if receipt.pushed {
            println!("Published applicable changes at {}", receipt.local_head);
        } else if push_skipped {
            println!(
                "Applicable changes prepared at {}; push skipped",
                receipt.local_head
            );
        } else {
            println!("No push needed at {}", receipt.local_head);
        }
    } else if push_skipped {
        println!(
            "Project task data prepared at {}; push skipped",
            receipt.local_head
        );
    } else {
        println!("Project task data synchronized at {}", receipt.local_head);
    }
    if !json {
        for prior in &receipt.prior_imports {
            print!("{prior}");
        }
    }
    if !receipt.held_tasks.is_empty()
        || !receipt.withheld_tasks.is_empty()
        || receipt
            .publication_status
            .as_ref()
            .is_some_and(|status| status.application == SyncApplication::Partial)
    {
        return Ok(ExitCode::from(PARTIAL_IMPORT_EXIT));
    }
    Ok(ExitCode::SUCCESS)
}

fn print_memory_retirement(outcome: &ImportOutcome) {
    let key = terminal_error_line(&outcome.key);
    if outcome.retired_local_revisions.is_empty() {
        eprintln!("Retired project memory `{key}`");
    } else {
        let revisions = outcome
            .retired_local_revisions
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        eprintln!("Retired project memory `{key}` with local revisions {revisions}");
    }
}

fn run_folder_exchange(
    service: &LocalWorkService,
    project_file: &Path,
    selected_project: &ProjectId,
    attribution: &ShellWorkAttribution,
    operation: TaskSyncCommand,
) -> Result<ExitCode> {
    match operation {
        TaskSyncCommand::Export {
            directory: path,
            branch,
            include_notes,
            origin_machine,
            include_memories,
            memory_recovery_basis,
            memory_resolution,
            retire_unseen,
            rebuild,
            json,
        } => {
            let outcome = (|| -> Result<()> {
                service.require_task_sync_enabled()?;
                let profile = engram::task_sync::progress::ExportProfile {
                    include_notes,
                    origin_machine: origin_machine.clone(),
                };
                if let Some(alias) = profile.origin_machine.as_deref() {
                    engram::task_sync::notes::validate_machine_alias(alias)?;
                }
                let selection =
                    CommandRead::observe_project(project_file, selected_project, &branch)?;
                let data = selection.worktree();
                let path = selection.select_folder(&path)?;
                let memory_lock = include_memories
                    .then(|| engram::task_sync::memories::directory::publication_lock(data))
                    .transpose()?;
                let memory_basis = if include_memories {
                    let committed = engram::task_sync::memories::directory::committed_basis(
                        &selection,
                        selected_project,
                    )?;
                    anyhow::ensure!(
                        path.exists() || committed.is_empty(),
                        engram::task_sync::TaskSyncRefusal::MemoryExportComponentMissing.invalid(
                            "memory_export_component_missing: data folder is missing while committed data HEAD holds a memory component; restore the committed .engram folder from data HEAD and retry export"
                        )
                    );
                    committed
                } else {
                    engram::task_sync::memories::directory::CommittedBasis::default()
                };
                let mut resolutions = match memory_resolution {
                    Some(path) => engram::task_sync::memories::directory::read_options(&path)?,
                    None => BTreeMap::default(),
                };
                for options in resolutions.values_mut() {
                    options.retire_unseen = false;
                }
                for key in retire_unseen {
                    resolutions.entry(key).or_default().retire_unseen = true;
                }
                // The memory component is captured on the task plan's own
                // snapshot, and every memory admission check runs on it
                // before any file is written; the task export then counts
                // the component's bytes against the folder's size limit.
                let mut admitted = None;
                let memory_export = memory_lock
                    .as_ref()
                    .map(|held| {
                        engram::work_service::FolderMemoryExport::publication_with_basis(
                            &selection,
                            selected_project,
                            &memory_basis,
                            held,
                            &resolutions,
                            memory_recovery_basis.as_deref(),
                            &mut admitted,
                        )
                    })
                    .transpose()?;
                let receipt = service.export_task_sync_data_folder(
                    data,
                    &profile,
                    rebuild,
                    memory_export,
                    chrono::Utc::now(),
                )?;
                let memory_receipt = if include_memories {
                    let captured = admitted.context("memory capture missing")?;
                    for withheld in &captured.withheld {
                        eprintln!("Memory key {} withheld: {}", withheld.key, withheld.reason);
                    }
                    Some(
                        serde_json::json!({"exported_keys":captured.keys.len(),"withheld":captured.withheld,"retired_unseen":captured.retired_unseen}),
                    )
                } else {
                    None
                };
                attribution.print_notices();
                eprintln!("{REDACTOR_NOTICE}");
                report_superseded(&receipt.superseded);
                if json
                    || include_memories
                    || include_notes
                    || origin_machine.is_some()
                    || !receipt.activity_omissions.counts.is_empty()
                {
                    let mut value = serde_json::to_value(&receipt)?;
                    value["directory"] = serde_json::to_value(&path)?;
                    if let Some(memories) = memory_receipt {
                        value["memories"] = memories;
                    }
                    let memory_flag = if include_memories {
                        " --include-memories"
                    } else {
                        ""
                    };
                    let confirm = if receipt.route == "rebuild" {
                        format!(
                            "save your own exported project.json and run `engram task-sync import DIRECTORY --rebuild --basis OWN_EXPORT/project.json{memory_flag}` on the rebuild commit before merging, using the same data branch"
                        )
                    } else {
                        format!(
                            "confirm the exact export commit before merging by running `engram task-sync export DIRECTORY{memory_flag}` with the same profile and data branch"
                        )
                    };
                    value["next"] = serde_json::json!([
                        "commit any exported changes in the data worktree",
                        confirm
                    ]);
                    println!("{}", serde_json::to_string_pretty(&value)?);
                } else {
                    println!("{}", path.display());
                }
                Ok(())
            })();
            refusal_outcome(outcome, json)
        }
        TaskSyncCommand::Import {
            directory: path,
            branch,
            basis,
            empty_basis,
            rebuild,
            dry_run,
            include_memories,
            tasks,
            task_resolution,
            memory_resolution,
            mark_untagged_seeds,
            json,
        } => {
            let outcome = (|| -> Result<(
                TaskSyncImportResult,
                bool,
                Option<engram::task_sync::progress::ExportProfile>,
            )> {
                service.require_task_sync_enabled()?;
                if !tasks.is_empty() {
                    let data =
                        engram::task_sync::data_worktree::DataWorktree::observe_committed_project(
                            project_file,
                            selected_project,
                            &branch,
                        )?;
                    data.select_admitted_folder(&path)?;
                    let ids = tasks.into_iter().map(engram::WorkId).collect::<Vec<_>>();
                    let receipt = service.import_selected_task_sync_tasks(
                        &data,
                        &ids,
                        dry_run,
                        chrono::Utc::now(),
                    )?;
                    attribution.print_notices();
                    println!("{}", serde_json::to_string_pretty(&receipt)?);
                    return Ok((receipt.result, false, receipt.rebuild_profile));
                }
                let selection =
                    CommandRead::observe_project(project_file, selected_project, &branch)?;
                let data = selection.worktree();
                selection.select_folder(&path)?;
                let memory_lock = include_memories
                    .then(|| engram::task_sync::memories::directory::publication_lock(data))
                    .transpose()?;
                let mut resolutions = match memory_resolution {
                    Some(path) => engram::task_sync::memories::directory::read_options(&path)?,
                    None => std::collections::BTreeMap::new(),
                };
                for options in resolutions.values_mut() {
                    options.mark_untagged_seed = mark_untagged_seeds && options.seed.is_some();
                }
                let basis = destination_basis(basis, empty_basis)?;
                let task_resolution = task_resolution
                    .as_deref()
                    .map(engram::task_sync::folder_resolution::TaskTextResolution::read)
                    .transpose()?;
                let now = chrono::Utc::now();
                let receipt = match &memory_lock {
                    Some(fence) => service
                        .import_task_sync_data_folder_with_memory_options_and_resolution(
                            data,
                            basis.as_ref(),
                            rebuild,
                            dry_run,
                            fence,
                            &resolutions,
                            Some(&print_memory_retirement),
                            task_resolution.as_ref(),
                            now,
                        ),
                    None => service.import_task_sync_data_folder_with_resolution(
                        data,
                        basis.as_ref(),
                        rebuild,
                        dry_run,
                        None,
                        task_resolution.as_ref(),
                        now,
                    ),
                }?;
                attribution.print_notices();
                if receipt.route == "enrol-unbound" && !dry_run {
                    let memories = if include_memories {
                        " --include-memories"
                    } else {
                        ""
                    };
                    let mut output = serde_json::to_value(&receipt)?;
                    output["next"] = serde_json::json!([
                        "preserve the incoming planning in Git before replacing any files",
                        format!(
                            "run `engram task-sync export DIRECTORY --rebuild{memories}` with the same note selection and data branch, and save your exported project.json separately"
                        ),
                        format!(
                            "commit the planning you want to keep, then run `engram task-sync import DIRECTORY --rebuild --basis OWN_EXPORT/project.json{memories}` with that saved envelope and the same data branch"
                        ),
                    ]);
                    println!("{}", serde_json::to_string_pretty(&output)?);
                } else {
                    println!("{}", serde_json::to_string_pretty(&receipt)?);
                }
                Ok((receipt.result, receipt.memory_partial, receipt.rebuild_profile))
            })();
            match outcome {
                Ok((result, memory_partial, rebuild_profile)) => {
                    let task_exit = import_exit_code(
                        &result,
                        &path,
                        include_memories,
                        rebuild_profile.as_ref(),
                        &branch,
                    );
                    Ok(if memory_partial {
                        ExitCode::from(PARTIAL_IMPORT_EXIT)
                    } else {
                        task_exit
                    })
                }
                Err(error) => refusal_outcome(Err(error), json),
            }
        }
        _ => anyhow::bail!("folder exchange requires an export or import operation"),
    }
}

/// Name the held edits a rebuild replaced, so that loss is never silent.
fn report_superseded(superseded: &[engram::WorkId]) {
    if !superseded.is_empty() {
        eprintln!(
            "This rebuild wrote this host's version over another host's held edit of: {}",
            superseded
                .iter()
                .map(|id| id.0.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
}

/// The destination basis an import selected: this host's own export, an
/// empty store, or none for an import that reads its recorded folder head.
fn destination_basis(
    basis: Option<PathBuf>,
    empty_basis: bool,
) -> Result<Option<directory::DestinationBasis>> {
    Ok(match (basis, empty_basis) {
        (Some(file), false) => Some(directory::DestinationBasis::Recorded(Box::new(
            directory::read_folder_basis(&file)?,
        ))),
        (None, true) => Some(directory::DestinationBasis::Empty),
        (None, false) => None,
        (Some(_), true) => anyhow::bail!("select at most one of --basis or --empty-basis"),
    })
}

fn import_exit_code(
    result: &TaskSyncImportResult,
    folder: &Path,
    include_memories: bool,
    rebuild_profile: Option<&engram::task_sync::progress::ExportProfile>,
    branch: &str,
) -> ExitCode {
    let mut partial = false;
    for task in &result.tasks {
        let status = match task.status {
            TaskSyncTaskStatus::Applied => continue,
            TaskSyncTaskStatus::Held => "held",
            TaskSyncTaskStatus::Refused => "refused",
        };
        partial = true;
        let task_file = folder.join("tasks").join(format!("{}.json", task.task.0));
        let location = if task_file.is_file() {
            task_file.display().to_string()
        } else {
            format!("omitted task {}", task.task.0)
        };
        eprintln!(
            "{location}: {status} ({}: {})",
            task.reason.as_deref().unwrap_or("unknown"),
            task.detail.as_deref().unwrap_or("no detail")
        );
    }
    if partial {
        let rebuild_flags = engram::task_sync::data_worktree::export_command_flags(
            include_memories,
            rebuild_profile.is_some_and(|profile| profile.include_notes),
            rebuild_profile.and_then(|profile| profile.origin_machine.as_deref()),
            Some(branch),
        );
        eprintln!(
            "Partial task import: an export leaves held paths as they are. Read each hold's detail. For a pending selection, sync the branch containing the selected commit once published. For other holds, resolve the cause here, for example by releasing the claim, then import again: every import reads the held tasks again at the commit it imports. A task held as local_planning_changed was also changed here: apply its held edits to this host's planning first, because `engram task-sync export DIRECTORY --rebuild{rebuild_flags}` writes this host's version over the held one and lists it as superseded. Applied changes remain applied; --dry-run writes nothing."
        );
        ExitCode::from(PARTIAL_IMPORT_EXIT)
    } else {
        ExitCode::SUCCESS
    }
}

/// With `--json`, a store refusal is printed on stderr as the structured
/// error, carrying its stable code, and the command fails. A work-item
/// remedy never applies to these commands, so it is left out. Any other
/// error, and every error without `--json`, propagates as before.
fn refusal_outcome(outcome: Result<()>, json: bool) -> Result<ExitCode> {
    match outcome {
        Ok(()) => Ok(ExitCode::SUCCESS),
        Err(error) if json => {
            let Some(refusal) = error.downcast_ref::<engram::StoreError>() else {
                return Err(error);
            };
            let mut value = engram::store_error_value(refusal);
            if let Some(details) = value["error"]["details"].as_object_mut() {
                details.remove("remedy");
            }
            eprintln!("{}", serde_json::to_string_pretty(&value)?);
            Ok(ExitCode::FAILURE)
        }
        Err(error) => Err(error),
    }
}

fn materialization_path(path: std::path::PathBuf) -> Result<std::path::PathBuf> {
    anyhow::ensure!(
        !path
            .components()
            .any(|component| component == std::path::Component::ParentDir),
        "materialization selection paths must not contain '..'; use the original absolute paths without parent components"
    );
    Ok(std::path::absolute(path)?)
}

#[cfg(test)]
mod memory_tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn memory_sync_cli_requires_explicit_profile_for_recovery_and_seed_marking() {
        assert!(
            crate::Cli::try_parse_from([
                "engram",
                "task-sync",
                "export",
                "folder",
                "--retire-unseen",
                "rule",
            ])
            .is_err()
        );
        let retirement = crate::Cli::try_parse_from([
            "engram",
            "task-sync",
            "export",
            "folder",
            "--include-memories",
            "--retire-unseen",
            "rule",
        ])
        .unwrap();
        assert!(matches!(retirement.command, crate::Command::TaskSync(args)
            if matches!(args.operation, TaskSyncCommand::Export { ref retire_unseen, .. } if retire_unseen == &["rule"])));
        let merged = crate::Cli::try_parse_from([
            "engram",
            "task-sync",
            "export",
            "folder",
            "--include-memories",
            "--memory-resolution",
            "merge.json",
        ])
        .unwrap();
        assert!(
            matches!(merged.command, crate::Command::TaskSync(args) if matches!(args.operation, TaskSyncCommand::Export { memory_resolution:Some(_), .. }))
        );
        assert!(
            crate::Cli::try_parse_from([
                "engram",
                "task-sync",
                "export",
                "folder",
                "--memory-resolution",
                "merge.json"
            ])
            .is_err()
        );
        let parsed = crate::Cli::try_parse_from([
            "engram",
            "task-sync",
            "export",
            "folder",
            "--include-memories",
            "--memory-recovery-basis",
            "retained",
        ])
        .unwrap();
        assert!(
            matches!(parsed.command, crate::Command::TaskSync(args) if matches!(args.operation, TaskSyncCommand::Export { include_memories:true, memory_recovery_basis:Some(_), .. }))
        );
        assert!(
            crate::Cli::try_parse_from([
                "engram",
                "task-sync",
                "export",
                "folder",
                "--memory-recovery-basis",
                "retained"
            ])
            .is_err()
        );
        let parsed = crate::Cli::try_parse_from([
            "engram",
            "task-sync",
            "import",
            "folder",
            "--empty-basis",
            "--include-memories",
            "--memory-resolution",
            "options.json",
            "--mark-untagged-seeds",
        ])
        .unwrap();
        assert!(
            matches!(parsed.command, crate::Command::TaskSync(args) if matches!(args.operation, TaskSyncCommand::Import { include_memories:true, mark_untagged_seeds:true, .. }))
        );
        assert!(
            crate::Cli::try_parse_from([
                "engram",
                "task-sync",
                "import",
                "folder",
                "--empty-basis",
                "--include-memories",
                "--mark-untagged-seeds"
            ])
            .is_err()
        );
    }
}
