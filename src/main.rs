//! Engram CLI: host/operator administration plus the fourteen-word agent surface.

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::ExitCode,
    str::FromStr,
};

use anyhow::{Context, Result, bail};
use clap::{ArgAction, ArgMatches, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use engram::domain::AssuranceLevel;
use engram::{
    ActorContext, AddInput, AgentVerbs, BuiltinObligationRuleRef, BuiltinObligationTrigger,
    ClaimInput, ClaimUnderInput, DevelopmentNoopRedactor, DoneInput, ForgetInput, GateInput,
    HandoffAction, HandoffInput, HostPathPolicy, LocalWorkService, LsInput, McpServer,
    MemoriesInput, NextInput, NoteInput, ObjectId, ObligationRuleDefinition, ObligationRuleSet,
    ProjectId, RememberInput, SessionId, SqliteStore, StoreError, UpdateAction, UpdateInput,
    VerificationKind, VerificationRequirement, WaiveWorkObligationRequest, WorkAttributionDefaults,
    WorkAvailability, WorkCompleteInput, WorkCompleteResult, WorkHandoffInput, WorkItemKind,
    WorkLifecycle, WorkNextQuery, WorkNextSection, WorkObligationId, WorkProposeInput,
    WorkUpdateInput, looks_like_work_ref, parse_defer_date, parse_host_path_policy,
    probe_host_path_policy, store_error_value, validate_session_id_length,
};

mod bin_support;

#[cfg(test)]
mod test_support;

use bin_support::{
    attribution::resolve_shell_work_attribution,
    doctor::{ProjectionMaintenance, doctor},
    graph::run_graph_from_cli,
    project::{ResolvedProject, resolve_project},
    store_lifecycle::{backup, initialize, restore},
    task_sync::TaskSyncArgs,
    terminal_errors::{emit_anyhow_error, emit_host_path_probe_warning, emit_work_text_refusal},
};

#[derive(Debug, Parser)]
#[command(name = "engram", version, about)]
struct Cli {
    /// Stable project-id file; omitted searches ancestors for the nearest
    /// .engram-project. Explicit relative paths resolve from the current directory.
    #[arg(long)]
    project_file: Option<PathBuf>,
    /// Host-local Engram data directory (or set `ENGRAM_HOME`).
    #[arg(long)]
    home: Option<PathBuf>,
    /// Warn once on stderr when a human-facing operation exceeds ten seconds.
    /// JSON output always stays free of slow-operation warning text.
    #[arg(long, global = true)]
    warn_slow: bool,
    /// Filesystem identity of the project root for host path-bearing commands
    /// (init, doctor, control, authority, control-policy, readiness). Omit to
    /// probe the root's real filesystem; supply it when probing is impossible
    /// or the host knows better. Agent work, MCP, graph, backup, restore and import
    /// do not probe. Unresolved identity refuses path-bearing control requests instead of guessing.
    #[arg(long, env = "ENGRAM_HOST_PATH_POLICY", value_enum)]
    host_path_policy: Option<HostPathPolicyArg>,
    #[command(subcommand)]
    command: Command,
}

fn json_output(matches: &ArgMatches) -> bool {
    matches
        .try_get_one::<bool>("json")
        .ok()
        .flatten()
        .is_some_and(|json| *json)
        || matches
            .subcommand()
            .is_some_and(|(_, child)| json_output(child))
}

fn cli_warning_output(matches: &ArgMatches, warn_slow: bool) -> Option<bool> {
    // These long-lived transports keep their library warning policy.
    if matches!(matches.subcommand_name(), Some("mcp" | "control")) {
        return None;
    }
    Some(warn_slow && !json_output(matches))
}

enum Invocation {
    Run(Box<Cli>),
    Version,
}

/// Parses the command line together with the stderr warning policy for it.
/// Printing the version is a CLI command like any other: it warns only when
/// `--warn-slow` asks for it.
fn parse_invocation(
    args: Vec<std::ffi::OsString>,
) -> Result<(Invocation, Option<bool>), clap::Error> {
    let warn_slow = args
        .iter()
        .skip(1)
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--warn-slow");
    match Cli::command().try_get_matches_from(args) {
        Ok(matches) => {
            let mut cli = Cli::from_arg_matches(&matches)?;
            if let Command::Sync { identity, options } = cli.command {
                cli.command = Command::TaskSync(TaskSyncArgs::sync(identity, options));
            }
            if let Command::TaskSync(args) = &mut cli.command
                && let Some((_, command)) = matches.subcommand()
            {
                args.record_invocation(command, cli.home.as_deref(), cli.project_file.as_deref());
            }
            let warning_output = cli_warning_output(&matches, cli.warn_slow);
            Ok((Invocation::Run(Box::new(cli)), warning_output))
        }
        Err(error) if error.kind() == clap::error::ErrorKind::DisplayVersion => {
            Ok((Invocation::Version, Some(warn_slow)))
        }
        Err(error) => Err(error),
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum HostPathPolicyArg {
    #[value(name = "case_fold")]
    CaseFold,
    #[value(name = "case_sensitive")]
    CaseSensitive,
}

/// Resolved project-root filesystem identity: host-supplied, probed through
/// the project file, or unresolved (with the reason already printed to
/// stderr).
fn resolve_host_path_identity(
    project_file: &Path,
    supplied: Option<HostPathPolicyArg>,
) -> Option<HostPathPolicy> {
    if let Some(supplied) = supplied {
        return parse_host_path_policy(match supplied {
            HostPathPolicyArg::CaseFold => "case_fold",
            HostPathPolicyArg::CaseSensitive => "case_sensitive",
        });
    }
    match probe_host_path_policy(project_file) {
        Ok(policy) => Some(policy),
        Err(error) => {
            emit_host_path_probe_warning(&error);
            None
        }
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Observe a local committed input without opening a project or store.
    Source {
        #[arg(long)]
        root: PathBuf,
        #[arg(long, required = true)]
        json: bool,
        /// The source reader's budget in milliseconds, at most the maximum; a
        /// shorter request is raised to the 60-second floor, never honoured.
        #[arg(long, default_value_t = engram::source::MAX_BUDGET_MS, value_parser = clap::value_parser!(u64).range(1..=engram::source::MAX_BUDGET_MS))]
        timeout_ms: u64,
    },
    /// Move a whole store between formats as plain JSON: export, then import.
    Migration {
        #[command(subcommand)]
        operation: bin_support::migration::MigrationCommand,
    },
    /// Preview or apply explicit source snapshots; refresh never revises local work.
    Import {
        #[arg(long, env = "ENGRAM_ACTOR_ID", global = true)]
        actor_id: Option<String>,
        /// Live session identity; at most 64 UTF-8 bytes.
        #[arg(long, env = "ENGRAM_SESSION_ID", global = true)]
        session_id: Option<String>,
        #[arg(long, env = "ENGRAM_ACTOR_CONTEXT", global = true)]
        actor_context: Option<String>,
        #[command(subcommand)]
        operation: ImportCommand,
    },
    /// Create or verify the local Engram database.
    Init {},
    /// Check existing-store compatibility and policy without a full history audit.
    Readiness {
        /// Emit the versioned, scoped host-readiness receipt.
        #[arg(long)]
        json: bool,
    },
    /// Verify every immutable object in the local database.
    Doctor {
        /// Emit the machine-readable host diagnostics contract on stdout.
        #[arg(long)]
        json: bool,
        /// Inspect a refused control-policy store without opening or mutating it.
        #[arg(long, conflicts_with_all = ["repair_projections", "build_note_search_index"])]
        recover_policy: bool,
        /// Explicitly rebuild declared projections and reset disposable memory advertisements.
        #[arg(long, conflicts_with = "recover_policy")]
        repair_projections: bool,
        /// Run exhaustive full-store verification inside --repair-projections (default: off).
        #[arg(long, requires = "repair_projections")]
        verify_all: bool,
        /// Build only the missing note search index, with consumers stopped.
        #[arg(long, conflicts_with_all = ["recover_policy", "repair_projections", "check_landings"])]
        build_note_search_index: bool,
        /// Establish the verification applicability barrier after older consumers exit.
        #[arg(long, conflicts_with_all = ["recover_policy", "repair_projections", "build_note_search_index", "check_landings"])]
        build_verification_applicability_index: bool,
        /// Check every landing the seals record against a local git repository; never fetches.
        #[arg(long, conflicts_with_all = ["recover_policy", "repair_projections"])]
        check_landings: bool,
        /// Repository for --check-landings; defaults to the project file's directory.
        #[arg(long, value_name = "PATH", requires = "check_landings")]
        repo: Option<PathBuf>,
    },
    /// Write a verified copy of the store into the host-local backup directory,
    /// or manage the project's backup targets with `backup target`, push
    /// copies to them with `backup push`, and report them with `backup status`.
    ///
    /// A backup is a complete store, grants and private scratch included; keep
    /// it where the store itself may be kept.
    #[command(args_conflicts_with_subcommands = true)]
    Backup {
        /// Backup file to write; defaults to `<home>/backups/<project>/engram-<utc>.db`.
        #[arg(long)]
        out: Option<PathBuf>,
        #[command(subcommand)]
        operation: Option<bin_support::backup_target::BackupCommand>,
    },
    /// Bring a verified backup back as this project's store.
    Restore {
        /// Backup file written by `engram backup`.
        #[arg(long)]
        from: PathBuf,
        /// Replace an existing store instead of refusing.
        #[arg(long)]
        replace: bool,
        /// Abandon a pending local restore that has not installed the destination.
        #[arg(long, requires = "abandoned_by", conflicts_with = "replace")]
        abandon_pending: bool,
        /// Asserted operator name for abandoning the pending occurrence.
        #[arg(long, requires = "abandon_pending")]
        abandoned_by: Option<String>,
    },
    /// Save or load the deterministic project work graph.
    Graph {
        /// Actor identity asserted by the invoking host or operator wrapper.
        #[arg(long, env = "ENGRAM_ACTOR_ID", global = true)]
        actor_id: Option<String>,
        /// Session identity retained only as asserted audit attribution;
        /// live ids are at most 64 UTF-8 bytes.
        #[arg(long, env = "ENGRAM_SESSION_ID", global = true)]
        session_id: Option<String>,
        /// Optional free-form execution context attributed to this actor.
        #[arg(long, env = "ENGRAM_ACTOR_CONTEXT", global = true)]
        actor_context: Option<String>,
        /// Skill instruction that supplied this actor context, when available.
        #[arg(long, env = "ENGRAM_SOURCE_SKILL")]
        source_skill: Option<String>,
        #[command(subcommand)]
        operation: GraphCommand,
    },
    /// Explicit directory interchange of inert shared task planning.
    TaskSync(TaskSyncArgs),
    /// Exchange task data.
    ///
    /// Pushes to the configured remote, which may be public. Keep private
    /// information out of tasks and project memories. Use --no-push to prepare
    /// the exchange locally without publishing.
    Sync {
        #[command(flatten)]
        identity: bin_support::task_sync::SyncIdentity,
        #[command(flatten)]
        options: bin_support::task_sync::SyncOptions,
    },
    /// Serve the coding-agent local-work tools over MCP stdio.
    Mcp {
        /// Actor identity asserted by the host integration.
        #[arg(long)]
        actor_id: String,
        /// Durable runtime session identity used for task binding and privacy;
        /// live ids are at most 64 UTF-8 bytes.
        #[arg(long)]
        session_id: String,
        /// Optional free-form execution context attributed to this actor.
        #[arg(long, env = "ENGRAM_ACTOR_CONTEXT")]
        actor_context: Option<String>,
        /// Skill instruction that supplied this actor context, when available.
        #[arg(long)]
        source_skill: Option<String>,
        /// List the read words (next, ls, search, show, memories) and
        /// `task_sync_settings` status; refuse every other tool or writing form
        /// for a host child that must not write.
        #[arg(long)]
        read_only: bool,
    },
    /// Serve Execution Observability work-session requests as JSON Lines.
    Control {
        /// Select the work-session evidence and association channel.
        #[arg(long, required = true)]
        work_session: bool,
        /// Actor identity asserted by the host integration.
        #[arg(long)]
        actor_id: String,
        /// Durable runtime session identity fixed for this connection;
        /// live ids are at most 64 UTF-8 bytes.
        #[arg(long)]
        session_id: String,
        /// Optional free-form execution context attributed to this actor, as
        /// the work words and the MCP server accept it; the host passes one
        /// value to every channel of a session.
        #[arg(long, env = "ENGRAM_ACTOR_CONTEXT")]
        actor_context: Option<String>,
        /// Skill instruction that supplied this actor context, when available.
        #[arg(long)]
        source_skill: Option<String>,
    },
    /// Track work with fourteen words: next, ls, show, add, claim, update,
    /// gate, evaluate, note, done, handoff, remember, memories, forget.
    ///
    /// The host fixes actor and session through the environment
    /// so an agent types only the word and its arguments.
    Work {
        /// Actor identity asserted by the invoking host or operator wrapper;
        /// defaults from the conventional OS-user environment, with a
        /// synthetic process fallback.
        #[arg(long, env = "ENGRAM_ACTOR_ID", global = true)]
        actor_id: Option<String>,
        /// Durable session identity used for ambient focus and cursors;
        /// defaults to one stable id for this process. Live ids are at most
        /// 64 UTF-8 bytes.
        #[arg(long, env = "ENGRAM_SESSION_ID", global = true)]
        session_id: Option<String>,
        /// Optional free-form execution context attributed to this actor;
        /// this never changes assignment, claim, or handoff identity.
        #[arg(long, env = "ENGRAM_ACTOR_CONTEXT", global = true)]
        actor_context: Option<String>,
        /// Skill instruction that supplied this actor context, when available.
        #[arg(long, env = "ENGRAM_SOURCE_SKILL")]
        source_skill: Option<String>,
        /// Print the structured receipt instead of text. Successful mutations whose
        /// session was defaulted also include top-level `effective_session_id`.
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        operation: Box<WorkCommand>,
    },
    /// Host-operator audited lifecycle exceptions; never exposed through MCP.
    Authority {
        #[command(subcommand)]
        operation: AuthorityCommand,
    },
    /// Host-operator obligation and acceptance policy administration.
    ControlPolicy {
        #[command(subcommand)]
        operation: ControlPolicyCommand,
    },
}

#[derive(Debug, Subcommand)]
enum ControlPolicyCommand {
    /// Print the active obligation rule set and acceptance-evaluation policy (which
    /// evaluator modes may record verdicts). It reads the policy head only,
    /// never the whole-store audit `doctor` runs, so a host can ask it on
    /// every evaluation request.
    Show,
    /// Activate a typed immutable obligation rule set for future observations.
    SetObligationRuleSet {
        /// Strict JSON object or @path to a JSON file containing the rule set.
        #[arg(long)]
        input: String,
        /// Host/operator actor id attributed to the policy decision.
        #[arg(long)]
        authorized_by: String,
        /// Durable caller key for exact receipt replay after an uncertain response.
        #[arg(long)]
        idempotency_key: String,
        /// Optional compare-and-swap guard from `engram doctor`.
        #[arg(long)]
        expected_policy_hash: Option<String>,
    },
    /// Activate the acceptance-evaluation policy: which evaluator modes may
    /// record verdicts, what backs a mechanical pass, and whether completion
    /// must present a fresh host source fingerprint. An empty mode list
    /// restores self-asserted completion through the same audited
    /// transition.
    SetAcceptanceEvaluation {
        /// Allowed evaluator modes, comma-separated: same-session, sub-agent,
        /// independent-session. Omit for the self-asserted path.
        #[arg(long, value_name = "MODE[,MODE]", value_delimiter = ',', num_args = 0..)]
        modes: Vec<String>,
        /// What an observed or asserted mechanical pass may cite.
        #[arg(long, value_enum, default_value_t = MechanicalBasisArg::Asserted)]
        mechanical_basis: MechanicalBasisArg,
        /// Completion must present a source fingerprint equal to the evaluated one.
        #[arg(long)]
        require_source_freshness: bool,
        /// Host/operator actor id attributed to the policy decision.
        #[arg(long)]
        authorized_by: String,
        /// Durable caller key for exact receipt replay after an uncertain response.
        #[arg(long)]
        idempotency_key: String,
        /// Optional compare-and-swap guard from `engram doctor`.
        #[arg(long)]
        expected_policy_hash: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum MechanicalBasisArg {
    /// Agent gate records with no failure labels back a mechanical pass.
    Asserted,
    /// Only host-minted verification evidence with a passed result does.
    Observed,
}

const MAX_CONTROL_POLICY_CLI_INPUT_BYTES: u64 = 64 * 1024;
const MAX_CORE_WORK_JSON_INPUT_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CliObligationRuleSet {
    schema_version: u16,
    rules: Vec<CliObligationRuleDefinition>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CliObligationRuleDefinition {
    rule: CliBuiltinObligationRuleRef,
    trigger: BuiltinObligationTrigger,
    requirement: CliVerificationRequirement,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CliBuiltinObligationRuleRef {
    rule_id: String,
    rule_version: u16,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CliVerificationRequirement {
    check_kind: VerificationKind,
    #[serde(default)]
    check_fingerprint: Option<ObjectId>,
}

impl From<CliObligationRuleSet> for ObligationRuleSet {
    fn from(value: CliObligationRuleSet) -> Self {
        Self {
            schema_version: value.schema_version,
            rules: value.rules.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<CliObligationRuleDefinition> for ObligationRuleDefinition {
    fn from(value: CliObligationRuleDefinition) -> Self {
        Self {
            rule: BuiltinObligationRuleRef {
                rule_id: value.rule.rule_id,
                rule_version: value.rule.rule_version,
            },
            trigger: value.trigger,
            requirement: VerificationRequirement {
                check_kind: value.requirement.check_kind,
                check_fingerprint: value.requirement.check_fingerprint,
            },
        }
    }
}

#[derive(Debug, Subcommand)]
enum GraphCommand {
    /// Save planning state and inert history without execution authority.
    Save {
        /// Write to this file instead of the project-digest snapshot path.
        #[arg(long, conflicts_with = "stdout")]
        out: Option<PathBuf>,
        /// Write the disclosure artifact to stdout.
        #[arg(long, conflicts_with = "out")]
        stdout: bool,
        /// Include restricted memory bodies. Secret-ref bodies are always carried verbatim, never dereferenced or validated as references.
        #[arg(long, requires = "reason")]
        include_restricted: bool,
        /// Audit reason required when restricted memory bodies are included.
        #[arg(long, requires = "include_restricted")]
        reason: Option<String>,
    },
    /// Recreate planning state and inert history in an empty project store.
    Load {
        /// Snapshot file written by `engram graph save`.
        file: PathBuf,
        /// Validate and report the exact landing plan without writing.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ImportCommand {
    /// Inspect one snapshot and explicit local draft without writing.
    Preview { file: PathBuf },
    /// Commit only the inspected effect; a changed local basis refuses.
    Apply {
        file: PathBuf,
        /// Exact token returned by preview; not authority or a source revision.
        #[arg(long)]
        preview: String,
    },
    /// Find an exact project-scoped source key and its cited and proposed snapshots.
    Lookup { adapter: String, reference: String },
}

#[derive(Debug, Subcommand)]
enum WorkCommand {
    /// What is ready, what you hold, and what changed; --peek does not advance delivery.
    Next {
        /// Read orientation without staging or advancing delivery, focus or memory advertisement.
        #[arg(long)]
        peek: bool,
        /// Maximum changes (default 20); compact ready candidates are capped at five.
        #[arg(long, default_value_t = 20)]
        limit: u32,
        /// Return the full structured projection instead of compact rows.
        #[arg(long)]
        verbose: bool,
        /// Asserted host/client context generation, a plain token; until a memories listing carries it, a peek directs the session to list them.
        #[arg(long)]
        context_generation: Option<String>,
    },
    /// List open work.
    Ls {
        /// Case-insensitive literal text over refs, titles, outcomes, labels, assignees, and complete note/gate text and refs; a complete work UUID also finds that item.
        #[arg(long)]
        search: Option<String>,
        /// Only items with an active blocker or incomplete prerequisite.
        #[arg(long)]
        blocked: bool,
        /// Only ready candidates, in priority then work-id order; inspect an item before claiming it.
        #[arg(long, conflicts_with = "blocked")]
        ready: bool,
        /// Only items assigned to you or held by this session.
        #[arg(long)]
        mine: bool,
        /// Include completed, cancelled, and superseded items. --ready selects open work only, so --all adds nothing to it; --blocked excludes ended items even with --all.
        #[arg(long)]
        all: bool,
        /// Exact case-insensitive label.
        #[arg(long)]
        label: Option<String>,
        /// Only direct children of this parent.
        #[arg(long)]
        under: Option<String>,
        /// Only optional direct children.
        #[arg(long, requires = "under", conflicts_with = "required")]
        optional: bool,
        /// Only required direct children.
        #[arg(long, requires = "under", conflicts_with = "optional")]
        required: bool,
        /// Live keyset continuation encoding filters and project/session context, not confidential; mismatched filters/project, reversed clocks, and stale compact-next cuts refuse.
        #[arg(long, value_name = "CURSOR")]
        after: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: u32,
        /// Return the full structured projection instead of compact rows.
        #[arg(long)]
        verbose: bool,
        /// With --json only: fit each page to this many bytes instead of the 12288-byte agent budget, up to 1048576; cursors and continuation are unchanged.
        #[arg(long, value_name = "BYTES", value_parser = clap::value_parser!(u32).range(bin_support::work_listing::PAGE_BYTES_RANGE))]
        page_bytes: Option<u32>,
    },
    /// One item: outcome, acceptance, holder, blockers, reminders.
    Show {
        /// Short work ref or full UUID; reading changes neither focus nor claims.
        work_ref: String,
        /// Newest notes/observations, excluding gates, with exact omissions.
        #[arg(long, conflicts_with_all = ["history", "note"])]
        notes: bool,
        /// Include gate evidence in the notes window; requires --notes.
        #[arg(long, requires = "notes")]
        gates: bool,
        /// Newest history window, rendered chronologically.
        #[arg(long, conflicts_with = "note")]
        history: bool,
        /// Item-bound continuation from the same note, history, evaluations, observations or criterion-links window, or of a verification record's assessment with --note.
        #[arg(long)]
        after: Option<String>,
        /// Complete note or portable planning decision detail: record-id prefix (8+ hex), full 32- or 64-hex original id for an admitted shared note or portable planning decision, `RECORD_ID:INDEX` for an inherited note, or `RECORD_ID:shared-note-INDEX` for an admitted shared note; an inherited event or completion: `RECORD_ID:event-INDEX` or `RECORD_ID:completion`.
        #[arg(long)]
        note: Option<String>,
        /// Complete stored title, outcome, and acceptance; reading changes neither focus nor claims.
        #[arg(long, conflicts_with_all = ["notes", "gates", "history", "after", "note"])]
        full: bool,
        /// The evaluation records of the item's run in a bounded window, oldest to newest.
        #[arg(long, conflicts_with_all = ["notes", "gates", "history", "note", "full"])]
        evaluations: bool,
        /// One evaluation record complete, by its full record id.
        #[arg(long, value_name = "RECORD_ID", conflicts_with_all = ["notes", "gates", "history", "after", "note", "full", "evaluations"])]
        evaluation: Option<String>,
        /// The source observations of the item's run in a bounded window, oldest to newest.
        #[arg(long, conflicts_with_all = ["notes", "gates", "history", "note", "full", "evaluations", "evaluation"])]
        observations: bool,
        /// Recorded criterion links of one frozen seal; after retains that
        /// historical seal even after reopen.
        #[arg(long, conflicts_with_all = ["notes", "gates", "history", "note", "full", "evaluations", "evaluation", "observations"])]
        criterion_links: bool,
    },
    /// Create work from a title; outcome and acceptance criteria are welcome.
    Add {
        /// Opaque link to external planning; does not import or synchronize it.
        #[arg(long, value_name = "REF")]
        external: Option<String>,
        /// Initial attributed note; repeatable and atomic with creation.
        #[arg(long = "note", value_name = "TEXT")]
        notes: Vec<String>,
        title: String,
        /// Defaults to the title.
        #[arg(long)]
        outcome: Option<String>,
        /// Acceptance criterion `done` is checked against; repeatable, kept in
        /// the order given without repeats. Defaults to one criterion
        /// "<title> is done".
        #[arg(long = "accept", value_name = "CRITERION")]
        acceptance: Vec<String>,
        /// Bind a criterion to typed host verification: POSITION=KIND[:FINGERPRINT],
        /// kind test, build, lint, review or acceptance; repeatable. POSITION
        /// counts the --accept list as typed. FINGERPRINT pins one check by its
        /// command fingerprint (the evidence's `check_fingerprint`); a stored
        /// record's id is refused. A bound criterion passes only on
        /// host-observed verification of that kind.
        #[arg(long = "bind", value_name = "POSITION=KIND")]
        bindings: Vec<String>,
        /// Add as a child of this item instead of a root.
        #[arg(long, value_name = "REF")]
        under: Option<String>,
        /// Make the child optional for parent completion; requires --under.
        #[arg(long, requires = "under")]
        optional: bool,
        /// 0 (highest) through 4. Omitted, a root or an optional child gets
        /// the project default (1) and a required child its parent's priority.
        #[arg(long)]
        priority: Option<i32>,
        /// Label; repeatable.
        #[arg(long = "label", value_name = "LABEL")]
        labels: Vec<String>,
        #[arg(long)]
        assignee: Option<String>,
        #[arg(long, value_enum)]
        kind: Option<WorkKindArg>,
        /// Pin the acceptance-evaluation mode from creation: same-session,
        /// sub-agent, or independent-session.
        #[arg(long, value_name = "MODE")]
        evaluation_mode: Option<String>,
    },
    /// Hold an item before changing anything; later words default to it.
    Claim {
        /// Item to hold; omit it with --under.
        #[arg(required_unless_present = "under", conflicts_with = "under")]
        work_ref: Option<String>,
        /// Hold the parent's next ready child instead, chosen in the
        /// `ls --ready` order and claimed in the same transaction.
        #[arg(long, value_name = "PARENT")]
        under: Option<String>,
        /// Claim lifetime in seconds (default one hour).
        #[arg(long, value_name = "SECONDS")]
        ttl: Option<i64>,
        /// Attributed reason for taking over a different holder's lapsed claim.
        #[arg(long, value_name = "REASON")]
        recover: Option<String>,
    },
    /// Exactly one action: lifecycle change or one audited field revision.
    Update(Box<WorkUpdateArgs>),
    /// Record a gate on held open work or a late finding on completed work.
    Gate {
        /// Item to record the gate on; defaults to the focus.
        #[arg(long, value_name = "REF")]
        work_ref: Option<String>,
        /// Stable gate name, normalized case-insensitively.
        name: String,
        /// Failure label; repeatable. Omit only when the gate passed.
        #[arg(
            long = "failed",
            value_name = "FAILURE",
            action = ArgAction::Append,
            num_args = 1
        )]
        failed: Vec<String>,
        /// Opaque evidence reference; a path or URL by convention, never ingested.
        #[arg(long = "ref", value_name = "OPAQUE_REFERENCE")]
        evidence_ref: Option<String>,
    },
    /// Record one attributed acceptance evaluation on an item's active run.
    Evaluate {
        /// Item to evaluate; defaults to the focus.
        #[arg(value_name = "REF")]
        work_ref: Option<String>,
        /// same-session, sub-agent, or independent-session; the project policy lists the allowed modes.
        #[arg(long, value_name = "MODE")]
        mode: String,
        /// The start of the current acceptance contract, as printed by show.
        #[arg(long, value_name = "REVISION")]
        acceptance_basis: i64,
        /// The run-feed position the evaluator read through, as printed by show.
        /// A host check after it asks for a resubmission, unless it passed on
        /// the identity given with --source-id-file; a source change after
        /// it voids the evaluation, unless it is to that identity.
        #[arg(long, value_name = "POSITION")]
        evidence_basis: i64,
        /// POSITION=VERDICT[:BASIS]; repeatable, one per criterion. VERDICT is pass, fail,
        /// insufficient-evidence, or needs-human; BASIS is observed, asserted, judgment, or
        /// human-required (default judgment).
        #[arg(
            long = "verdict",
            value_name = "POSITION=VERDICT[:BASIS]",
            action = ArgAction::Append,
            num_args = 1,
            required = true
        )]
        verdicts: Vec<String>,
        /// POSITION=TEXT; repeatable, one per criterion.
        #[arg(
            long = "rationale",
            value_name = "POSITION=TEXT",
            action = ArgAction::Append,
            num_args = 1,
            required = true
        )]
        rationales: Vec<String>,
        /// POSITION=LOCATOR citation: a note/gate locator as `show REF --notes --gates` prints it, or the full record id of host-minted verification or environment evidence; repeatable. A pass needs at least one.
        #[arg(
            long = "evidence",
            value_name = "POSITION=LOCATOR",
            action = ArgAction::Append,
            num_args = 1
        )]
        evidence: Vec<String>,
        /// Explicit attempt key; identical resends replay, contradicting content refuses.
        #[arg(long, value_name = "KEY")]
        attempt: Option<String>,
        /// Read one complete host-captured `SourceId` from an immutable attempt file.
        #[arg(long, value_name = "PATH")]
        source_id_file: Option<std::path::PathBuf>,
        /// PROVIDER/MODEL or PROVIDER/MODEL@VERSION, recorded as asserted metadata.
        #[arg(long, value_name = "PROVIDER/MODEL")]
        model: Option<String>,
        /// Sub-agent mode only: the evaluator's distinct execution identity.
        #[arg(long, value_name = "ID", requires = "parent_session")]
        execution_identity: Option<String>,
        /// Sub-agent mode only: the host-attested parent session.
        #[arg(long, value_name = "SESSION", requires = "execution_identity")]
        parent_session: Option<String>,
        /// Record id of the carried failing evaluation this one acknowledges, as show prints it; required after the run's executor revised the criteria that evaluation failed, and then only from an evaluator that never held the run (never same-session)
        #[arg(long, value_name = "RECORD_ID")]
        supersedes: Option<String>,
    },
    /// Store one attributed project memory.
    #[command(group(clap::ArgGroup::new("memory_text").required(true).args(["text", "text_flag"])))]
    Remember {
        /// Memory body; use either positional TEXT or --text TEXT, not both.
        #[arg(value_name = "TEXT")]
        text: Option<String>,
        /// Memory body as an alternative to positional TEXT.
        #[arg(long = "text", value_name = "TEXT")]
        text_flag: Option<String>,
        /// Reported shared source metadata: `engram:project-memory-import:v1:JSON`.
        /// Bound to the project, explicit key and body; never grants authority.
        #[arg(long, requires = "key")]
        import_provenance: Option<String>,
        /// Safe permanent project-memory key.
        #[arg(long)]
        key: Option<String>,
        /// Append an attributed version to this live key, retaining its history.
        #[arg(long, requires = "key")]
        revise: bool,
        /// Refuse unless this revision is still current; omit to revise the current head.
        #[arg(long, requires = "revise")]
        expected_revision: Option<u64>,
        /// Review this memory when the named item retires: local:REF (an item in this
        /// project) or external:PROJECT#REFERENCE (asserted text of ASCII letters, digits
        /// and . _ - / : @ +). A revise without it keeps the current target.
        #[arg(long, conflicts_with = "clear_retires_with")]
        retires_with: Option<String>,
        /// With --revise, remove the retirement target, or acknowledge one a revision
        /// dropped, and record the clear; refused when there is neither.
        #[arg(long, requires = "revise")]
        clear_retires_with: bool,
        /// With --revise and --expected-revision, append TEXT to that revision
        /// as a paragraph instead of replacing the body.
        #[arg(long, requires = "expected_revision", conflicts_with = "section")]
        append: bool,
        /// With --revise and --expected-revision, replace only the interior of
        /// the section marked `<!-- engram-section NAME -->` …
        /// `<!-- /engram-section NAME -->`; NAME uses a-z, 0-9 and -.
        #[arg(long, value_name = "NAME", requires = "expected_revision")]
        section: Option<String>,
    },
    /// List/search project memories, or read one key in full.
    Memories {
        /// Query text, or the exact key when --full is present.
        query: Option<String>,
        /// Continue an unfiltered key-ordered listing.
        #[arg(long, conflicts_with = "full")]
        after: Option<String>,
        /// Return the dedicated full body for the positional key.
        #[arg(long)]
        full: bool,
        /// Read one historical version; omitted to read the current version.
        #[arg(long, requires = "full")]
        revision: Option<u64>,
        /// The host's context generation, as a peek printed it; an unfiltered
        /// listing that carries it is the compact recovery listing, and its first
        /// page records it, which records a listing, not a reading. Without it,
        /// memories records nothing.
        #[arg(long)]
        context_generation: Option<String>,
    },
    /// Permanently retire one project-memory key.
    Forget { key: String },
    /// Record a note on open work (an observation without a claim), or a late finding on completed work.
    Note {
        /// Capture your current duty/wait; peers remain observations.
        #[arg(long)]
        status: bool,
        /// Record an explicit portable planning decision on open work. This text syncs with the task even when work-note export is off and may become public; it grants no run, gate, or acceptance credit and cannot combine with --status or --ref.
        #[arg(long)]
        decision: bool,
        /// An optional item ref, then the note text.
        #[arg(required = true, num_args = 1..=2, value_name = "[REF] TEXT")]
        args: Vec<String>,
        /// Evidence pointer such as a path or URL; repeatable.
        #[arg(long = "ref", value_name = "PATH_OR_URL")]
        refs: Vec<String>,
    },
    /// Complete the item you hold; disclose criteria with no evidence linked to this criterion.
    Done {
        /// Link an existing note/gate locator to a one-based criterion; repeat up to 64 times, not verification.
        #[arg(
            long = "link",
            value_name = "CRITERION=LOCATOR",
            requires = "link_basis"
        )]
        links: Vec<String>,
        /// `acceptance_basis` from show; required with links and refuses an intervening acceptance-contract change.
        #[arg(long, requires = "links")]
        link_basis: Option<i64>,
        /// An optional item ref and what was delivered.
        #[arg(num_args = 0..=2, value_name = "[REF] [SUMMARY]")]
        args: Vec<String>,
        /// Shared acceptance note; does not link evidence to individual criteria.
        #[arg(long)]
        note: Option<String>,
        /// Read one complete host-captured `SourceId` from an immutable attempt file.
        #[arg(long, value_name = "PATH")]
        source_id_file: Option<std::path::PathBuf>,
        /// Record where the work landed: the pushed commit (with --remote, --branch and --pushed-at).
        #[arg(long, value_name = "COMMIT", requires_all = ["remote", "branch", "pushed_at"])]
        landed: Option<String>,
        /// The remote the landed commit was pushed to, such as origin.
        #[arg(long, requires = "landed")]
        remote: Option<String>,
        /// The branch on that remote, such as master.
        #[arg(long, requires = "landed")]
        branch: Option<String>,
        /// When the landed commit was pushed (RFC 3339).
        #[arg(long, value_name = "RFC3339", requires = "landed")]
        pushed_at: Option<chrono::DateTime<chrono::Utc>>,
        /// Build fingerprint of the binary installed from the landing, when one was installed: the `build_fingerprint` that `engram readiness --json` reports for it.
        #[arg(long, value_name = "FINGERPRINT", requires = "landed")]
        installed_build: Option<String>,
    },
    /// Offer the item you hold to another session, accept an offer, or cancel yours.
    Handoff {
        /// Item to hand off; defaults to the focus.
        work_ref: Option<String>,
        /// Real recipient session id supplied by the host or coordinator; peer
        /// display labels are refused. Live ids are at most 64 UTF-8 bytes.
        #[arg(long, value_name = "SESSION")]
        to: Option<String>,
        /// Checkpoint summary recorded with the offer.
        #[arg(long, requires = "to")]
        summary: Option<String>,
        /// Accept the offer made to this session.
        #[arg(long, conflicts_with_all = ["to", "cancel"])]
        accept: bool,
        /// Cancel your outstanding offer and say why.
        #[arg(long, value_name = "REASON", conflicts_with = "to")]
        cancel: Option<String>,
    },
    /// Six-operation JSON protocol for hosts and operators.
    Core {
        #[command(subcommand)]
        operation: Box<CoreWorkCommand>,
    },
}

impl WorkCommand {
    /// Only successful mutation receipts need an in-band handle for a
    /// process-defaulted session. Read receipts and every explicitly bound
    /// surface retain their existing structured shape.
    const fn returns_mutation_receipt(&self) -> bool {
        match self {
            Self::Add { .. }
            | Self::Claim { .. }
            | Self::Update { .. }
            | Self::Gate { .. }
            | Self::Evaluate { .. }
            | Self::Remember { .. }
            | Self::Forget { .. }
            | Self::Note { .. }
            | Self::Done { .. }
            | Self::Handoff { .. } => true,
            Self::Next { .. }
            | Self::Ls { .. }
            | Self::Show { .. }
            | Self::Memories { .. }
            | Self::Core { .. } => false,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum WorkKindArg {
    Task,
    Bug,
    Feature,
    Epic,
    Chore,
    Research,
}

impl From<WorkKindArg> for WorkItemKind {
    fn from(value: WorkKindArg) -> Self {
        match value {
            WorkKindArg::Task => Self::Task,
            WorkKindArg::Bug => Self::Bug,
            WorkKindArg::Feature => Self::Feature,
            WorkKindArg::Epic => Self::Epic,
            WorkKindArg::Chore => Self::Chore,
            WorkKindArg::Research => Self::Research,
        }
    }
}

#[derive(Debug, Subcommand)]
enum CoreWorkCommand {
    /// Return ambient focus, ready candidates, and new project-feed entries.
    Next {
        #[arg(long, default_value_t = 20)]
        limit: u32,
        /// Acknowledge the exact `delivered_through` cursor from the prior page.
        #[arg(long)]
        acknowledge_through: Option<i64>,
        /// Opaque `delivery_token` returned with that same prior page.
        #[arg(long)]
        acknowledge_token: Option<String>,
        /// Comma-separated response sections: focus,ready,catalog,changes,memories,assigned,participated.
        /// Omit for all sections.
        #[arg(long, value_delimiter = ',')]
        sections: Vec<String>,
        #[arg(long)]
        search: Option<String>,
        #[arg(long, value_delimiter = ',')]
        lifecycles: Vec<String>,
        #[arg(long, value_delimiter = ',')]
        availabilities: Vec<String>,
        #[arg(long)]
        blocked_only: bool,
        #[arg(long)]
        assigned_to: Option<String>,
        #[arg(long)]
        label: Option<String>,
        #[arg(long)]
        catalog_after: Option<String>,
        #[arg(long)]
        context_generation: Option<String>,
    },
    /// Select and inspect ambient work without claiming it.
    Focus {
        /// Short work ref or full UUID.
        work_ref: String,
    },
    /// Read one item's focus view, including this session's control binding,
    /// without selecting focus or touching delivery.
    Inspect {
        /// Short work ref or full UUID.
        work_ref: String,
    },
    /// List every claim this session holds in the project, each with the
    /// binding session bind would accept or null, without selecting focus or
    /// touching delivery.
    Held,
    /// Create a root, decompose ambient work, or admit a complete new plan.
    Propose {
        /// Parent to decompose; selects focus first. Omit for a new plan.
        #[arg(long)]
        work_ref: Option<String>,
        /// JSON object or @path to a JSON file; at most 2 MiB raw before decoding.
        #[arg(long)]
        input: String,
    },
    /// Apply a typed update to ambient work.
    Update {
        /// Short ref or UUID to act on; selects focus first.
        #[arg(long)]
        work_ref: Option<String>,
        /// JSON object or @path to a JSON file; at most 2 MiB raw before decoding.
        #[arg(long)]
        input: String,
    },
    /// Complete ambient work with evidence and acceptance results.
    Complete {
        /// Short ref or UUID to complete; selects focus first.
        #[arg(long)]
        work_ref: Option<String>,
        /// JSON object or @path to a JSON file; at most 2 MiB raw before decoding.
        #[arg(long)]
        input: String,
    },
    /// Offer, accept, or cancel an ambient claim handoff.
    Handoff {
        /// Short ref or UUID to hand off; selects focus first.
        #[arg(long)]
        work_ref: Option<String>,
        /// JSON object or @path to a JSON file; at most 2 MiB raw before decoding.
        #[arg(long)]
        input: String,
    },
}

#[derive(Debug, Subcommand)]
enum AuthorityCommand {
    /// Inspect or transfer an exact live claim whose holder is stopped.
    TransferClaim {
        /// Work reference in the selected project.
        work: String,
        /// Print the live claim basis without changing it.
        #[arg(long, conflicts_with_all = ["claim_id", "fence", "claim_revision", "by", "reason", "to", "idempotency_key"])]
        inspect: bool,
        #[arg(long, required_unless_present = "inspect")]
        claim_id: Option<uuid::Uuid>,
        #[arg(long, required_unless_present = "inspect")]
        fence: Option<i64>,
        #[arg(long, required_unless_present = "inspect")]
        claim_revision: Option<i64>,
        /// Successor's real session id. Omit to release the claim.
        #[arg(long)]
        to: Option<String>,
        /// Asserted operator attribution.
        #[arg(long, required_unless_present = "inspect")]
        by: Option<String>,
        /// Observed evidence that the holder is stopped or paused.
        #[arg(long, required_unless_present = "inspect")]
        reason: Option<String>,
        #[arg(long, required_unless_present = "inspect")]
        idempotency_key: Option<String>,
    },
    /// Waive one exact open execution obligation with attributed reason.
    WaiveObligation {
        #[arg(long)]
        obligation_id: String,
        #[arg(long)]
        expected_definition: String,
        #[arg(long)]
        waived_by: String,
        #[arg(long)]
        reason: String,
        #[arg(long)]
        idempotency_key: String,
    },
}

const CLI_STACK_BYTES: usize = 8 * 1024 * 1024;

fn main() -> ExitCode {
    // An opted-in control phase trace measures startup from here.
    engram::phase_trace::control::mark_process_start();
    // The combined clap command graph is parsed and driven on this named
    // thread because Windows' default main-thread stack is too small for the
    // full CLI enum. Tokio worker futures are not affected; only parse and
    // `block_on` stay on the enlarged stack.
    //
    // Generic `Err` values become `error: <Display cause>` lines. Clap
    // help/parser diagnostics call `error.exit()` before this. `--version` is
    // a custom DisplayVersion branch that prints build identity. A panic still
    // unwinds.
    let code = match std::thread::Builder::new()
        .name("engram-cli".into())
        .stack_size(CLI_STACK_BYTES)
        .spawn(run_cli)
    {
        Ok(handle) => match handle.join() {
            Ok(Ok(code)) => code,
            Ok(Err(error)) => {
                emit_anyhow_error(&error);
                bin_support::control::failure_exit_code(&error)
            }
            Err(payload) => std::panic::resume_unwind(payload),
        },
        Err(error) => {
            emit_anyhow_error(&anyhow::Error::from(error));
            ExitCode::FAILURE
        }
    };
    // A late slow-operation warning the monitor thread has not written yet
    // is written before the process ends.
    engram::operation_time::flush();
    code
}

fn command_resolves_host_path_identity(command: &Command) -> bool {
    match command {
        Command::Init { .. }
        | Command::Readiness { .. }
        | Command::Doctor { .. }
        | Command::Control { .. }
        | Command::Authority { .. }
        | Command::ControlPolicy { .. } => true,
        Command::Source { .. }
        | Command::Migration { .. }
        | Command::Import { .. }
        | Command::Work { .. }
        | Command::Mcp { .. }
        | Command::Graph { .. }
        | Command::Sync { .. }
        | Command::TaskSync(..)
        | Command::Backup { .. }
        | Command::Restore { .. } => false,
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "top-level CLI dispatch keeps every operator and agent surface exhaustive in one match"
)]
fn run_cli() -> Result<ExitCode> {
    let (invocation, warning_output) =
        parse_invocation(std::env::args_os().collect()).unwrap_or_else(|error| error.exit());
    if let Some(enabled) = warning_output {
        engram::operation_time::set_stderr_warnings(enabled);
    }
    let cli = match invocation {
        Invocation::Run(cli) => *cli,
        Invocation::Version => {
            println!("engram {}", engram::build_identity::version());
            return Ok(ExitCode::SUCCESS);
        }
    };
    if let Command::Source {
        root,
        timeout_ms,
        json,
    } = &cli.command
    {
        if !*json || !root.is_absolute() {
            eprintln!("source requires --json and an absolute --root worktree path");
            return Ok(ExitCode::from(2));
        }
        let status = engram::source::inspect_with(
            root,
            engram::source::public_budget(*timeout_ms),
            |observation| -> Result<_> {
                let (status, json) = observation.json()?;
                println!("{json}");
                Ok(status)
            },
        )?;
        return Ok(if status == engram::source::Status::Unavailable {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        });
    }
    // Migration operates on an explicit file, including stores that ordinary
    // current-build open refuses. It must not resolve or probe the active home.
    if let Command::Migration { operation } = &cli.command {
        return bin_support::migration::run(operation);
    }
    // An opted-in control process traces its startup from here on, so a
    // project or root that fails or stalls still leaves its record.
    let control_trace = matches!(cli.command, Command::Control { .. })
        .then(engram::phase_trace::control::ControlTrace::from_env)
        .flatten()
        .map(|trace| {
            trace.install();
            bin_support::control::ControlStartup(trace)
        });
    // Every word resolves its project, and some probe the root, before their
    // own guards begin; that setup can pass ten seconds on a slow worktree.
    let project_setup = engram::operation_time::Warning::start("project setup");
    if let Some(startup) = &control_trace {
        startup
            .0
            .enter(engram::phase_trace::control::ControlPhase::ProjectResolve);
    }
    let ResolvedProject {
        project_file,
        project_id,
        database,
        home,
    } = match resolve_project(cli.project_file.as_deref(), cli.home) {
        Ok(project) => project,
        Err(error) => {
            if let Command::TaskSync(args) = &cli.command
                && bin_support::task_sync::settings_resolution_error(args)?
            {
                return Ok(ExitCode::FAILURE);
            }
            if let Command::Readiness { json } = &cli.command {
                bin_support::readiness::resolution_error(&error, *json)?;
                return Ok(ExitCode::FAILURE);
            }
            if let Command::Work {
                json, operation, ..
            } = &cli.command
                && !matches!(operation.as_ref(), WorkCommand::Core { .. })
                && let Some(refusal) =
                    error.downcast_ref::<bin_support::project::ProjectFileRefusal>()
            {
                refusal.emit(*json)?;
                return Ok(ExitCode::FAILURE);
            }
            return Err(error);
        }
    };
    // Only commands that open with host-path identity may probe the project
    // root. Agent work, MCP, graph, backup, restore and import discard it.
    if let Some(startup) = &control_trace {
        startup
            .0
            .enter(engram::phase_trace::control::ControlPhase::HostPathProbe);
    }
    let identity = if command_resolves_host_path_identity(&cli.command) {
        resolve_host_path_identity(&project_file, cli.host_path_policy)
    } else {
        None
    };
    drop(project_setup);
    match cli.command {
        Command::Source { .. } => unreachable!("source dispatched before project resolution"),
        Command::Sync { .. } => unreachable!("parse_invocation normalizes sync to task-sync"),
        Command::Migration { operation } => return bin_support::migration::run(&operation),
        Command::Import {
            actor_id,
            session_id,
            actor_context,
            operation,
        } => {
            // One warning for the whole import word, its snapshot read included.
            let _warning = engram::operation_time::Warning::start("import command");
            return bin_support::import::run(
                database,
                project_id,
                actor_id,
                session_id,
                actor_context,
                operation,
            );
        }
        Command::Init {} => {
            // Creating the store directory on a slow volume can pass ten seconds.
            let _warning = engram::operation_time::Warning::start("store initialization");
            initialize(&database, identity)?;
        }
        Command::Readiness { json } => {
            // Path lookups and receipt assembly around its guarded open and check.
            let _warning = engram::operation_time::Warning::start("readiness command");
            bin_support::readiness::run(&database, identity, &project_id, json)?;
        }
        Command::Doctor {
            json,
            recover_policy,
            repair_projections,
            verify_all,
            build_note_search_index,
            build_verification_applicability_index,
            check_landings,
            repo,
        } => {
            // The project root holds the project file; it is the default repository.
            let repository = match (check_landings, repo) {
                (false, _) => None,
                (true, Some(repo)) => Some(repo),
                (true, None) => Some(
                    project_file
                        .parent()
                        .map_or_else(PathBuf::new, Path::to_path_buf),
                ),
            };
            // One warning for the whole doctor word, its lookups and report
            // assembly included; its store, check and audit steps name their own.
            let _warning = engram::operation_time::Warning::start("doctor command");
            doctor(
                &database,
                identity,
                &project_id,
                json,
                recover_policy,
                if build_verification_applicability_index {
                    Some(ProjectionMaintenance::VerificationApplicabilityIndex)
                } else {
                    ProjectionMaintenance::selected(
                        repair_projections,
                        verify_all,
                        build_note_search_index,
                    )
                },
                repository.as_deref(),
            )?;
        }
        Command::Backup {
            out,
            operation: None,
        } => backup(&database, out)?,
        Command::Backup {
            operation: Some(operation),
            ..
        } => {
            // Each backup word names itself, its receipt included.
            if !bin_support::backup_target::run(&database, &project_id, operation)? {
                return Ok(ExitCode::FAILURE);
            }
        }
        Command::Restore {
            from,
            replace,
            abandon_pending,
            abandoned_by,
        } => {
            restore(
                &home,
                &project_id,
                &database,
                &from,
                replace,
                abandon_pending,
                abandoned_by.as_deref(),
            )?;
        }
        Command::Graph {
            actor_id,
            session_id,
            actor_context,
            source_skill,
            operation,
        } => {
            // One warning for the whole graph word, its receipt included; its
            // file read, store load, save and publication name their own.
            let _warning = engram::operation_time::Warning::start("graph command");
            run_graph_from_cli(
                database,
                project_id,
                actor_id,
                session_id,
                actor_context,
                source_skill,
                operation,
            )?;
        }
        Command::TaskSync(args) => {
            return tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .context("failed to build Engram task-sync Tokio runtime")?
                .block_on(Box::pin(bin_support::task_sync::run(
                    database,
                    project_id,
                    &project_file,
                    args,
                )));
        }
        Command::Mcp {
            actor_id,
            session_id,
            actor_context,
            source_skill,
            read_only,
        } => {
            validate_session_id_length(&session_id)?;
            let server = if read_only {
                McpServer::new_read_only_with_actor_context
            } else {
                McpServer::new_with_actor_context
            };
            bin_support::mcp::run(
                server(
                    database,
                    project_id,
                    actor_id,
                    SessionId(session_id.clone()),
                    source_skill,
                    actor_context,
                ),
                &home,
                &session_id,
            )?;
        }
        Command::Control {
            work_session: _,
            actor_id,
            session_id,
            actor_context,
            source_skill,
        } => bin_support::control::serve_control(
            &home,
            database,
            identity,
            project_id,
            actor_id,
            session_id,
            actor_context,
            source_skill,
            control_trace.as_ref().map(|startup| &startup.0),
        )?,
        Command::Work {
            actor_id,
            session_id,
            actor_context,
            source_skill,
            json,
            operation,
        } => {
            let attribution = resolve_shell_work_attribution(actor_id, session_id)?;
            attribution.print_notices();
            let context = WorkContext {
                database,
                project_id,
                actor_id: attribution.actor_id,
                session_id: SessionId(attribution.session_id),
                actor_context,
                attribution_defaults: attribution.defaults,
                source_skill,
            };
            // One warning for the whole work word, reads and receipts included;
            // its write transactions name their own waits.
            let _warning = engram::operation_time::Warning::start("work command");
            return match *operation {
                WorkCommand::Core { operation } => run_core_work(context, *operation),
                operation => run_work(context, json, operation),
            };
        }
        Command::Authority { operation } => {
            let _warning = engram::operation_time::Warning::start("authority command");
            run_authority(&database, identity, &project_id, operation)?;
        }
        Command::ControlPolicy { operation } => {
            // Its input file read and receipt, around the guarded policy write.
            let _warning = engram::operation_time::Warning::start("control policy command");
            run_control_policy(&database, identity, project_id, operation)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Host-fixed project, actor, and session for one shell work invocation.
struct WorkContext {
    database: PathBuf,
    project_id: ProjectId,
    actor_id: String,
    session_id: SessionId,
    actor_context: Option<String>,
    attribution_defaults: WorkAttributionDefaults,
    source_skill: Option<String>,
}

fn run_control_policy(
    database: &Path,
    identity: Option<HostPathPolicy>,
    _project_id: ProjectId,
    operation: ControlPolicyCommand,
) -> Result<()> {
    let mut store = SqliteStore::open_with_host_path_identity(database, identity)
        .with_context(|| format!("failed to open {}", database.display()))?;
    let value = match operation {
        ControlPolicyCommand::Show => {
            bin_support::doctor::control_policy_json(&store.control_diagnostics()?)
        }
        ControlPolicyCommand::SetObligationRuleSet {
            input,
            authorized_by,
            idempotency_key,
            expected_policy_hash,
        } => {
            let input: CliObligationRuleSet = parse_bounded_json_input(
                &input,
                "obligation rule-set",
                MAX_CONTROL_POLICY_CLI_INPUT_BYTES,
            )?;
            let rule_set = ObligationRuleSet::from(input);
            let expected_policy = parse_expected_policy_id(expected_policy_hash)?;
            let receipt = store.set_obligation_rule_set(
                &rule_set,
                &control_policy_actor(authorized_by),
                &idempotency_key,
                expected_policy.as_ref(),
                chrono::Utc::now(),
                &DevelopmentNoopRedactor,
            )?;
            if receipt.changed {
                eprintln!(
                    "WARNING: policy administrator identity is asserted host context, not an authenticated identity"
                );
            }
            serde_json::to_value(receipt)?
        }
        ControlPolicyCommand::SetAcceptanceEvaluation {
            modes,
            mechanical_basis,
            require_source_freshness,
            authorized_by,
            idempotency_key,
            expected_policy_hash,
        } => {
            let allowed_modes = modes
                .iter()
                .map(|mode| mode.trim())
                .filter(|mode| !mode.is_empty())
                .map(|mode| {
                    engram::AcceptanceEvaluationMode::parse(mode).ok_or_else(|| {
                        anyhow::anyhow!(
                            "unknown evaluation mode {mode:?}; use same_session, sub_agent, or independent_session"
                        )
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let policy = engram::AcceptanceEvaluationPolicy {
                allowed_modes,
                mechanical_basis: match mechanical_basis {
                    MechanicalBasisArg::Asserted => engram::domain::MechanicalBasis::Asserted,
                    MechanicalBasisArg::Observed => engram::domain::MechanicalBasis::Observed,
                },
                require_source_freshness,
            };
            let expected_policy = parse_expected_policy_id(expected_policy_hash)?;
            let receipt = store.set_acceptance_evaluation_policy(
                &policy,
                &control_policy_actor(authorized_by),
                &idempotency_key,
                expected_policy.as_ref(),
                chrono::Utc::now(),
                &DevelopmentNoopRedactor,
            )?;
            if receipt.changed {
                eprintln!(
                    "WARNING: policy administrator identity is asserted host context, not an authenticated identity"
                );
            }
            serde_json::to_value(receipt)?
        }
    };
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

/// Assembles `--verdict`, `--rationale`, and `--evidence` flags keyed by
/// one-based criterion position into typed verdict inputs.
fn evaluate_verdicts(
    verdicts: &[String],
    rationales: &[String],
    evidence: &[String],
) -> std::result::Result<Vec<engram::WorkCriterionVerdictInput>, engram::VerbError> {
    fn invalid(reason: String) -> engram::VerbError {
        engram::VerbError::from(StoreError::InvalidWork(reason))
    }
    fn split(value: &str, flag: &str) -> std::result::Result<(usize, String), engram::VerbError> {
        let (position, rest) = value
            .split_once('=')
            .ok_or_else(|| invalid(format!("--{flag} expects POSITION=…, got {value:?}")))?;
        let position = position
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|position| *position > 0)
            .ok_or_else(|| {
                invalid(format!(
                    "--{flag} position must be a one-based criterion number, got {position:?}"
                ))
            })?;
        Ok((position, rest.to_owned()))
    }
    let mut inputs: Vec<engram::WorkCriterionVerdictInput> = Vec::new();
    for value in verdicts {
        let (position, rest) = split(value, "verdict")?;
        let (verdict, basis) = match rest.split_once(':') {
            Some((verdict, basis)) => (verdict.trim().to_owned(), basis.trim().to_owned()),
            None => (rest.trim().to_owned(), "judgment".to_owned()),
        };
        if inputs.iter().any(|input| input.criterion == position) {
            return Err(invalid(format!("--verdict repeats criterion {position}")));
        }
        inputs.push(engram::WorkCriterionVerdictInput {
            criterion: position,
            verdict,
            basis,
            rationale: String::new(),
            evidence: Vec::new(),
        });
    }
    for value in rationales {
        let (position, text) = split(value, "rationale")?;
        let input = inputs
            .iter_mut()
            .find(|input| input.criterion == position)
            .ok_or_else(|| invalid(format!("--rationale {position} has no matching --verdict")))?;
        if !input.rationale.is_empty() {
            return Err(invalid(format!("--rationale repeats criterion {position}")));
        }
        input.rationale = text;
    }
    for value in evidence {
        let (position, locator) = split(value, "evidence")?;
        let input = inputs
            .iter_mut()
            .find(|input| input.criterion == position)
            .ok_or_else(|| invalid(format!("--evidence {position} has no matching --verdict")))?;
        input.evidence.push(locator.trim().to_owned());
    }
    if let Some(missing) = inputs
        .iter()
        .find(|input| input.rationale.trim().is_empty())
    {
        return Err(invalid(format!(
            "criterion {} needs --rationale {}=TEXT",
            missing.criterion, missing.criterion
        )));
    }
    Ok(inputs)
}

fn control_policy_actor(actor_id: String) -> ActorContext {
    ActorContext {
        actor_id,
        actor_kind: "host_operator".into(),
        assurance: AssuranceLevel::Asserted,
        run_id: None,
        session_id: None,
        source_tool: Some("cli:control_policy".into()),
        source_skill: None,
        provenance_chain: Vec::new(),
        reason: "authorize a project-scoped execution policy change".into(),
    }
}

fn parse_expected_policy_id(value: Option<String>) -> Result<Option<ObjectId>> {
    value
        .map(|value| {
            ObjectId::from_str(&value)
                .map_err(|message| anyhow::anyhow!("invalid expected policy id: {message}"))
        })
        .transpose()
}

fn run_authority(
    database: &Path,
    identity: Option<HostPathPolicy>,
    project_id: &ProjectId,
    operation: AuthorityCommand,
) -> Result<()> {
    let mut store = if matches!(
        &operation,
        AuthorityCommand::TransferClaim { inspect: true, .. }
    ) {
        SqliteStore::open_read_only_with_host_path_identity(database, identity)
    } else {
        SqliteStore::open_with_host_path_identity(database, identity)
    }
    .with_context(|| format!("failed to open {}", database.display()))?;
    let value = match operation {
        AuthorityCommand::TransferClaim {
            work,
            inspect,
            claim_id,
            fence,
            claim_revision,
            to,
            by,
            reason,
            idempotency_key,
        } => {
            let work_id = store.resolve_work_ref(project_id, &work)?.work_id;
            if inspect {
                let claim = store
                    .current_work_claim(work_id)?
                    .filter(|claim| {
                        claim.state == engram::WorkClaimState::Active
                            && claim.expires_at > chrono::Utc::now()
                    })
                    .context("the work has no live claim to transfer")?;
                serde_json::to_value(claim)?
            } else {
                eprintln!(
                    "WARNING: claim transfer records asserted operator attribution; confirm the holder is stopped or paused before acting"
                );
                serde_json::to_value(store.transfer_work_claim(
                    &engram::domain::TransferWorkClaimRequest {
                        project_id: project_id.clone(),
                        work_id,
                        claim_id: engram::WorkClaimId(claim_id.context("expected --claim-id")?),
                        claim_fence: fence.context("expected --fence")?,
                        claim_revision: claim_revision.context("expected --claim-revision")?,
                        successor: to.map(SessionId),
                        by: by.context("expected --by")?,
                        reason: reason.context("expected --reason")?,
                        idempotency_key: idempotency_key.context("expected --idempotency-key")?,
                    },
                    chrono::Utc::now,
                    &DevelopmentNoopRedactor,
                )?)?
            }
        }
        AuthorityCommand::WaiveObligation {
            obligation_id,
            expected_definition,
            waived_by,
            reason,
            idempotency_key,
        } => {
            eprintln!(
                "WARNING: obligation waiver identity is asserted context; this shell path is neither authenticated nor bound to a host work session or claim"
            );
            let obligation_id = WorkObligationId(
                uuid::Uuid::parse_str(&obligation_id).context("invalid work obligation id")?,
            );
            let expected_definition = ObjectId::from_str(&expected_definition)
                .map_err(|message| anyhow::anyhow!("invalid definition id: {message}"))?;
            serde_json::to_value(store.waive_work_obligation(
                &WaiveWorkObligationRequest {
                    obligation_id,
                    expected_definition,
                    waived_by: waived_by.clone(),
                    reason,
                    actor: ActorContext {
                        actor_id: waived_by,
                        actor_kind: "host_operator".into(),
                        assurance: AssuranceLevel::Asserted,
                        run_id: None,
                        session_id: None,
                        source_tool: Some("cli:authority_waive_obligation".into()),
                        source_skill: None,
                        provenance_chain: Vec::new(),
                        reason: "waive an exact host-observed work obligation".into(),
                    },
                    idempotency_key,
                    waived_at: chrono::Utc::now(),
                },
                &DevelopmentNoopRedactor,
            )?)?
        }
    };
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

#[allow(
    clippy::too_many_lines,
    reason = "each word's flag translation stays beside the others so the fourteen-word surface is reviewable in one place"
)]
fn run_work(context: WorkContext, json: bool, operation: WorkCommand) -> Result<ExitCode> {
    let fit_effective_session =
        (json && context.attribution_defaults.session && operation.returns_mutation_receipt())
            .then(|| context.session_id.clone());
    let mut verbs = AgentVerbs::new_with_attribution(
        context.database,
        context.project_id,
        context.actor_id,
        context.session_id,
        context.source_skill,
        context.actor_context,
        context.attribution_defaults,
    );
    if let Some(session_id) = fit_effective_session {
        verbs = verbs.with_fitted_effective_session(session_id);
    }
    let now = chrono::Utc::now();
    let outcome = match operation {
        WorkCommand::Next {
            peek,
            limit,
            verbose,
            context_generation,
        } => verbs.next(
            &NextInput {
                limit: Some(limit),
                peek,
                verbose,
                context_generation,
            },
            now,
        ),
        WorkCommand::Ls {
            search,
            blocked,
            ready,
            mine,
            all,
            label,
            under,
            optional,
            required,
            after,
            limit,
            verbose,
            page_bytes,
        } => bin_support::work_listing::ls(
            &verbs,
            &LsInput {
                search,
                blocked,
                ready,
                mine,
                all,
                label,
                under,
                optional,
                required,
                after,
                limit: Some(limit),
                verbose,
            },
            now,
            json,
            page_bytes,
        )?,
        WorkCommand::Show {
            work_ref,
            notes,
            gates,
            history,
            after,
            note,
            full,
            evaluations,
            evaluation,
            observations,
            criterion_links,
        } => verbs.show_records(
            &work_ref,
            &engram::verbs::ShowInput {
                notes,
                gates,
                history,
                after,
                note,
                full,
                evaluations,
                evaluation,
                observations,
                criterion_links,
            },
            now,
        ),
        WorkCommand::Add {
            external,
            notes,
            title,
            outcome,
            acceptance,
            bindings,
            under,
            optional,
            priority,
            labels,
            assignee,
            kind,
            evaluation_mode,
        } => verbs.add(
            AddInput {
                external,
                notes,
                title,
                outcome,
                acceptance,
                bindings,
                under,
                optional,
                priority,
                labels,
                assignee,
                kind: kind.map(Into::into),
                evaluation_mode,
            },
            now,
        ),
        WorkCommand::Claim {
            work_ref,
            under,
            ttl,
            recover,
        } => match (work_ref, under) {
            (None, Some(under)) => verbs.claim_under(
                ClaimUnderInput {
                    under,
                    ttl_seconds: ttl,
                    recover,
                },
                now,
            ),
            (Some(work_ref), None) => verbs.claim(
                ClaimInput {
                    work_ref,
                    ttl_seconds: ttl,
                    recover,
                },
                now,
            ),
            (None, None) => {
                Err(StoreError::InvalidWork("claim needs REF or --under PARENT".into()).into())
            }
            (Some(_), Some(_)) => Err(StoreError::InvalidWork(
                "claim takes REF or --under PARENT, not both".into(),
            )
            .into()),
        },
        WorkCommand::Update(args) => {
            let WorkUpdateArgs {
                external,
                clear_external,
                work_ref,
                release,
                reason,
                blocked,
                unblock,
                blocker,
                assignee,
                priority,
                defer,
                title,
                outcome,
                kind,
                acceptance,
                bindings,
                labels,
                unlabels,
                cancel,
                after,
                reject,
                drop_after,
                waive,
                supersede_with,
                detach,
                evaluation_mode,
                clear_evaluation_mode,
            } = *args;
            if reason.is_some() && !release && supersede_with.is_none() && waive.is_none() {
                bail!("--reason is only valid with --release, --waive, or --supersede-with");
            }
            let revise = external.is_some()
                || clear_external
                || assignee.is_some()
                || priority.is_some()
                || defer.is_some()
                || title.is_some()
                || outcome.is_some()
                || acceptance.is_some()
                || bindings.is_some()
                || kind.is_some()
                || !labels.is_empty()
                || !unlabels.is_empty();
            let selected = usize::from(release)
                + usize::from(blocked.is_some())
                + usize::from(unblock)
                + usize::from(cancel.is_some())
                + usize::from(reject.is_some())
                + usize::from(after.is_some())
                + usize::from(drop_after.is_some())
                + usize::from(waive.is_some())
                + usize::from(supersede_with.is_some())
                + usize::from(detach.is_some())
                + usize::from(evaluation_mode.is_some() || clear_evaluation_mode)
                + usize::from(revise);
            if selected != 1 {
                bail!(
                    "update needs exactly one action: --release [--reason WHY], --blocked WHY, --unblock [--blocker SELECTOR], --cancel REASON, --reject REASON, --detach REASON, --after REF, --drop-after REF, --waive REF --reason WHY, --supersede-with REF --reason WHY, --evaluation-mode MODE, --clear-evaluation-mode, or field changes (--title, --outcome, --accept, --bind, --assignee, --external, --clear-external, --priority, --defer, --kind, --label, --unlabel)"
                );
            }
            let action = if release {
                UpdateAction::Release { reason }
            } else if let Some(detail) = blocked {
                UpdateAction::Blocked { detail }
            } else if unblock {
                UpdateAction::Unblock { blocker }
            } else if let Some(reason) = cancel {
                UpdateAction::Cancel { reason }
            } else if let Some(reason) = reject {
                UpdateAction::Reject { reason }
            } else if let Some(reason) = detach {
                UpdateAction::Detach { reason }
            } else if let Some(prerequisite) = after {
                UpdateAction::After { prerequisite }
            } else if let Some(prerequisite) = drop_after {
                UpdateAction::DropAfter { prerequisite }
            } else if let Some(child) = waive {
                let reason = reason
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| anyhow::anyhow!("--waive requires --reason WHY"))?;
                UpdateAction::WaiveRequiredChild { child, reason }
            } else if let Some(replacement) = supersede_with {
                let reason = reason
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| anyhow::anyhow!("--supersede-with requires --reason WHY"))?;
                UpdateAction::Supersede {
                    replacement,
                    reason,
                }
            } else if evaluation_mode.is_some() || clear_evaluation_mode {
                UpdateAction::EvaluationMode {
                    mode: evaluation_mode,
                }
            } else {
                let defer = defer
                    .as_deref()
                    .map(parse_defer_date)
                    .transpose()
                    .map_err(|message| anyhow::anyhow!("invalid --defer: {message}"))?;
                UpdateAction::Revise {
                    external,
                    clear_external,
                    title,
                    outcome,
                    acceptance,
                    bindings,
                    assignee,
                    priority,
                    defer,
                    kind: kind.map(Into::into),
                    labels,
                    unlabels,
                }
            };
            verbs.update(UpdateInput { work_ref, action }, now)
        }
        WorkCommand::Gate {
            work_ref,
            name,
            failed,
            evidence_ref,
        } => verbs.gate(
            GateInput {
                work_ref,
                name,
                failed,
                evidence_ref,
            },
            now,
        ),
        WorkCommand::Evaluate {
            work_ref,
            mode,
            acceptance_basis,
            evidence_basis,
            verdicts,
            rationales,
            evidence,
            attempt,
            source_id_file,
            model,
            execution_identity,
            parent_session,
            supersedes,
        } => {
            let source_id = bin_support::source_identity::read_optional(source_id_file.as_deref())?;
            evaluate_verdicts(&verdicts, &rationales, &evidence).and_then(|verdicts| {
                verbs.evaluate(
                    engram::EvaluateInput {
                        work_ref,
                        mode,
                        acceptance_basis,
                        evidence_basis,
                        verdicts,
                        attempt,
                        source_id,
                        model,
                        execution_identity,
                        parent_session,
                        supersedes,
                    },
                    now,
                )
            })
        }
        WorkCommand::Remember {
            text,
            text_flag,
            import_provenance,
            key,
            revise,
            expected_revision,
            retires_with,
            clear_retires_with,
            append,
            section,
        } => verbs.remember_with_import_provenance(
            RememberInput {
                text: text
                    .or(text_flag)
                    .context("remember requires TEXT or --text TEXT")?,
                key,
                revise,
                expected_revision,
                retires_with,
                clear_retires_with,
                append,
                section,
            },
            import_provenance.as_deref(),
            now,
        ),
        WorkCommand::Memories {
            query,
            after,
            full,
            revision,
            context_generation,
        } => verbs.memories(
            &MemoriesInput {
                query,
                after,
                full,
                revision,
                context_generation,
            },
            now,
        ),
        WorkCommand::Forget { key } => verbs.forget(ForgetInput { key }, now),
        WorkCommand::Note {
            mut args,
            refs,
            status,
            decision,
        } => {
            let (work_ref, text) = if args.len() >= 2 {
                let text = args.remove(1);
                (Some(args.remove(0)), text)
            } else {
                let text = args.pop().unwrap_or_default();
                if looks_like_work_ref(&text) {
                    bail!("note needs text after the item ref");
                }
                (None, text)
            };
            verbs.note(
                &NoteInput {
                    status,
                    decision,
                    work_ref,
                    text,
                    refs,
                },
                now,
            )
        }
        WorkCommand::Done {
            mut args,
            note,
            links,
            link_basis,
            source_id_file,
            landed,
            remote,
            branch,
            pushed_at,
            installed_build,
        } => {
            let source_id = bin_support::source_identity::read_optional(source_id_file.as_deref())?;
            // Clap requires the whole landing together, so it is one record.
            let landing = match (landed, remote, branch, pushed_at) {
                (Some(commit), Some(remote), Some(branch), Some(pushed_at)) => {
                    Some(engram::domain::CompletionLanding {
                        commit,
                        remote,
                        branch,
                        pushed_at,
                        installed_build,
                    })
                }
                _ => None,
            };
            let (work_ref, summary) = match args.len() {
                0 => (None, None),
                1 => {
                    let value = args.remove(0);
                    if looks_like_work_ref(&value) {
                        (Some(value), None)
                    } else {
                        (None, Some(value))
                    }
                }
                _ => {
                    let summary = args.remove(1);
                    (Some(args.remove(0)), Some(summary))
                }
            };
            let parsed = links.iter().map(|value| {
                        let (criterion, locator) = value.split_once('=').ok_or_else(|| {
                            engram::StoreError::WorkCriterionLinkInvalid { criterion: None, reason: "use --link CRITERION=LOCATOR with a one-based criterion position" }
                        })?;
                        let criterion = criterion.parse().map_err(|_| engram::StoreError::WorkCriterionLinkInvalid {
                            criterion: None, reason: "criterion must be a one-based integer from show",
                        })?;
                        Ok(engram::work_service::WorkCriterionLinkInput { criterion, locator: locator.to_owned() })
                    }).collect::<Result<Vec<_>, engram::StoreError>>();
            match parsed {
                Ok(links) => verbs.done(
                    DoneInput {
                        links,
                        link_basis,
                        work_ref,
                        summary,
                        note,
                        source_id,
                        landing,
                    },
                    now,
                ),
                Err(error) => {
                    let mut error: engram::verbs::VerbError = error.into();
                    error.work_ref = work_ref;
                    Err(error)
                }
            }
        }
        WorkCommand::Handoff {
            work_ref,
            to,
            summary,
            accept,
            cancel,
        } => {
            let action = match (to, accept, cancel) {
                (Some(to), false, None) => HandoffAction::Offer {
                    to,
                    summary,
                    ttl_seconds: None,
                },
                (None, true, None) => HandoffAction::Accept,
                (None, false, Some(reason)) => HandoffAction::Cancel { reason },
                _ => {
                    bail!("handoff needs exactly one of --to SESSION, --accept, or --cancel REASON")
                }
            };
            verbs.handoff(HandoffInput { work_ref, action }, now)
        }
        WorkCommand::Core { .. } => bail!("core operations are dispatched separately"),
    };
    match outcome {
        Ok(receipt) => {
            if json {
                println!("{}", serialize_agent_receipt(&receipt.value)?);
            } else {
                println!("{}", receipt.text());
            }
            Ok(if receipt.owed {
                ExitCode::from(2)
            } else {
                ExitCode::SUCCESS
            })
        }
        Err(error) => {
            let guidance = verbs.error_guidance(&error);
            if json {
                let text = serde_json::to_string_pretty(&{
                    let mut value = verbs.project_error(&error, store_error_value(&error.error));
                    value["error"]["reminders"] = serde_json::json!(guidance.reminders);
                    value["error"]["next"] = serde_json::json!(guidance.next);
                    value
                })?;
                eprintln!("{}", refusal_stderr_text(&error.error, text));
            } else {
                emit_work_text_refusal(
                    &verbs.error_message(&error),
                    error.focus_change_line(),
                    &guidance,
                );
            }
            Ok(ExitCode::FAILURE)
        }
    }
}

fn serialize_agent_receipt(value: &serde_json::Value) -> serde_json::Result<String> {
    // Agent response budgets are measured against compact JSON with the
    // locked-store phrase's spaces escaped. Emitting that exact representation
    // keeps the CLI transport inside the same hard bound. A receipt can carry
    // host-recorded text, such as the source observation named in done's
    // refusal; it never spells the phrase, and every string still decodes
    // unchanged.
    serde_json::to_string(value)
        .map(|text| engram::storage::json_without_locked_store_phrase(&text))
}

fn run_core_work(context: WorkContext, operation: CoreWorkCommand) -> Result<ExitCode> {
    let service = LocalWorkService::new_with_attribution(
        context.database,
        context.project_id,
        context.actor_id,
        context.session_id,
        context.source_skill,
        context.actor_context,
        context.attribution_defaults,
    );
    let now = chrono::Utc::now();
    let mut completion_refused = false;
    let result: Result<serde_json::Value, StoreError> = match operation {
        CoreWorkCommand::Next {
            limit,
            acknowledge_through,
            acknowledge_token,
            sections,
            search,
            lifecycles,
            availabilities,
            blocked_only,
            assigned_to,
            label,
            catalog_after,
            context_generation,
        } => service
            .work_next_with_delivery_token(
                limit,
                acknowledge_through,
                acknowledge_token.as_deref(),
                WorkNextQuery {
                    sections: parse_enum_values::<WorkNextSection>(&sections, "--sections")?,
                    search,
                    lifecycles: parse_enum_values::<WorkLifecycle>(&lifecycles, "--lifecycles")?,
                    availabilities: parse_enum_values::<WorkAvailability>(
                        &availabilities,
                        "--availabilities",
                    )?,
                    blocked_only,
                    assigned_to,
                    label,
                    after: catalog_after,
                    context_generation,
                },
                now,
            )
            .and_then(|value| serde_json::to_value(value).map_err(StoreError::from)),
        CoreWorkCommand::Focus { work_ref } => service
            .work_focus(&work_ref, now)
            .and_then(|value| serde_json::to_value(value).map_err(StoreError::from)),
        CoreWorkCommand::Inspect { work_ref } => service
            .work_inspect(&work_ref, now)
            .and_then(|value| serde_json::to_value(value).map_err(StoreError::from)),
        CoreWorkCommand::Held => service
            .work_held(now)
            .and_then(|value| serde_json::to_value(value).map_err(StoreError::from)),
        CoreWorkCommand::Propose { work_ref, input } => {
            // Bound raw files (including whitespace) before decoding the kind.
            // The plan variant also enforces its independent typed-input bound.
            let input = parse_bounded_json_input::<WorkProposeInput>(
                &input,
                "work propose",
                MAX_CORE_WORK_JSON_INPUT_BYTES,
            )?;
            service
                .work_propose_on(work_ref.as_deref(), input, now)
                .and_then(|value| serde_json::to_value(value).map_err(StoreError::from))
        }
        CoreWorkCommand::Update { work_ref, input } => {
            let input = parse_bounded_json_input::<WorkUpdateInput>(
                &input,
                "work update",
                MAX_CORE_WORK_JSON_INPUT_BYTES,
            )?;
            service
                .work_update_on(work_ref.as_deref(), input, now)
                .and_then(|value| serde_json::to_value(value).map_err(StoreError::from))
        }
        CoreWorkCommand::Complete { work_ref, input } => {
            let input = parse_bounded_json_input::<WorkCompleteInput>(
                &input,
                "work complete",
                MAX_CORE_WORK_JSON_INPUT_BYTES,
            )?;
            service
                .work_complete_on(work_ref.as_deref(), input, now)
                .and_then(|value| {
                    completion_refused = matches!(&value, WorkCompleteResult::Refused(_));
                    serde_json::to_value(value).map_err(StoreError::from)
                })
        }
        CoreWorkCommand::Handoff { work_ref, input } => {
            let input = parse_bounded_json_input::<WorkHandoffInput>(
                &input,
                "work handoff",
                MAX_CORE_WORK_JSON_INPUT_BYTES,
            )?;
            service
                .work_handoff_on(work_ref.as_deref(), input, now)
                .and_then(|value| serde_json::to_value(value).map_err(StoreError::from))
        }
    };
    match result {
        Ok(value) => {
            println!(
                "{}",
                engram::storage::json_without_locked_store_phrase(&serde_json::to_string_pretty(
                    &value
                )?)
            );
            Ok(if completion_refused {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        Err(error) => {
            let text = serde_json::to_string_pretty(&store_error_value(&error))?;
            eprintln!("{}", refusal_stderr_text(&error, text));
            Ok(ExitCode::FAILURE)
        }
    }
}

/// Evaluation admission, moved-basis and completion recovery refusals carry
/// host-recorded text in their details; written to stderr they must never
/// read as a locked store to a host that retries on that phrase. Every other
/// refusal is written as it is, so a real lock error still reads as one.
fn refusal_stderr_text(error: &StoreError, text: String) -> String {
    if matches!(
        error,
        StoreError::AcceptanceEvaluationBasisMoved { .. }
            | StoreError::WorkCompletionRecoveryRequired { .. }
            | StoreError::AcceptanceEvaluationAdmissionRefused { .. }
            | StoreError::WorkBoundVerificationRefused { .. }
    ) {
        engram::storage::json_without_locked_store_phrase(&text)
    } else {
        text
    }
}

fn parse_enum_values<T>(values: &[String], field: &str) -> Result<Vec<T>>
where
    T: serde::de::DeserializeOwned,
{
    values
        .iter()
        .map(|value| {
            serde_json::from_value(serde_json::Value::String(value.trim().to_lowercase()))
                .with_context(|| format!("invalid value {value:?} for {field}"))
        })
        .collect()
}

/// File transport marker only: remove one prefix, never inline or body content.
fn strip_json_file_bom(json: &str) -> &str {
    json.strip_prefix('\u{feff}').unwrap_or(json)
}

#[derive(Debug)]
enum BoundedReadError {
    Io(io::Error),
    Overflow { consumed: u64 },
}

fn read_bounded_bytes(
    reader: impl Read,
    max_bytes: u64,
) -> std::result::Result<Vec<u8>, BoundedReadError> {
    let mut bytes = Vec::new();
    reader
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(BoundedReadError::Io)?;
    if bytes.len() as u64 > max_bytes {
        return Err(BoundedReadError::Overflow {
            consumed: bytes.len() as u64,
        });
    }
    Ok(bytes)
}

fn parse_bounded_json_input<T: serde::de::DeserializeOwned>(
    input: &str,
    label: &str,
    max_bytes: u64,
) -> Result<T> {
    let file_json;
    let json = if let Some(path) = input.strip_prefix('@') {
        let file = fs::File::open(path)
            .with_context(|| format!("failed to open {label} JSON input {path}"))?;
        let bytes = match read_bounded_bytes(file, max_bytes) {
            Ok(bytes) => bytes,
            Err(BoundedReadError::Overflow { consumed }) => {
                debug_assert!(consumed > max_bytes);
                bail!("{label} JSON input exceeds the {max_bytes}-byte limit");
            }
            Err(BoundedReadError::Io(error)) => {
                return Err(error)
                    .with_context(|| format!("failed to read {label} JSON input {path}"));
            }
        };
        file_json = String::from_utf8(bytes)
            .with_context(|| format!("{label} JSON input {path} is not UTF-8"))?;
        strip_json_file_bom(&file_json)
    } else {
        if input.len() as u64 > max_bytes {
            bail!("{label} JSON input exceeds the {max_bytes}-byte limit");
        }
        input
    };
    serde_json::from_str(json).with_context(|| format!("invalid {label} JSON"))
}

/// Flat flags for one planning/lifecycle update, boxed in the command enum.
#[derive(clap::Args, Debug)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is one exclusive update action or clear switch of the same word"
)]
struct WorkUpdateArgs {
    /// Replace the item's opaque external planning reference.
    #[arg(long, value_name = "REF")]
    external: Option<String>,
    /// Remove the external planning reference through an audited revision.
    #[arg(long)]
    clear_external: bool,
    /// Item to act on; defaults to the focus.
    work_ref: Option<String>,
    /// Release your claim.
    #[arg(long)]
    release: bool,
    /// Reason recorded with --release, or required by --waive and
    /// --supersede-with. A release by a session with neither a contribution
    /// nor a waiver under the item's root needs it: it is recorded as the
    /// attributed waiver of that missing contribution.
    #[arg(long)]
    reason: Option<String>,
    /// Mark the item blocked and say why.
    #[arg(long, value_name = "WHY")]
    blocked: Option<String>,
    /// Clear a blocker: the one --blocker names, or the item's only active
    /// blocker.
    #[arg(long)]
    unblock: bool,
    /// With --unblock: the blocker to clear, by the selector show prints
    /// beside it.
    #[arg(long, value_name = "SELECTOR", requires = "unblock")]
    blocker: Option<String>,
    #[arg(long)]
    assignee: Option<String>,
    /// 0 (highest) through 4.
    #[arg(long)]
    priority: Option<i32>,
    /// Defer until DATE (RFC 3339, YYYY-MM-DD, or YYYY-MM-DDTHH:MM:SS UTC).
    #[arg(long, value_name = "DATE")]
    defer: Option<String>,
    #[arg(long)]
    title: Option<String>,
    #[arg(long)]
    outcome: Option<String>,
    /// Replace the work kind.
    #[arg(long, value_enum)]
    kind: Option<WorkKindArg>,
    /// Replace the whole acceptance list, kept in the order given; repeat for
    /// multiple criteria. Reordering a bound criterion owes its verification
    /// again.
    #[arg(long = "accept", value_name = "CRITERION", action = ArgAction::Append, num_args = 1)]
    acceptance: Option<Vec<String>>,
    /// Replace the criteria bound to typed host verification, as
    /// POSITION=KIND[:FINGERPRINT]; repeatable. POSITION counts the --accept
    /// list as typed when given in the same call, otherwise the stored list as
    /// show numbers it. FINGERPRINT is a check's command fingerprint; a stored
    /// record's id is refused. Omitted while --accept replaces the list, the
    /// bindings are cleared; omitted otherwise, unchanged.
    #[arg(long = "bind", value_name = "POSITION=KIND", action = ArgAction::Append, num_args = 1)]
    bindings: Option<Vec<String>>,
    /// Add a label; repeatable.
    #[arg(long = "label", value_name = "LABEL")]
    labels: Vec<String>,
    /// Remove a label; repeatable.
    #[arg(long = "unlabel", value_name = "LABEL")]
    unlabels: Vec<String>,
    /// Pin the acceptance-evaluation mode this task requires: same-session,
    /// sub-agent, or independent-session. A same-session mark set by the
    /// task's executor waives nothing.
    #[arg(long, value_name = "MODE", conflicts_with = "clear_evaluation_mode")]
    evaluation_mode: Option<String>,
    /// Return the task to the default evaluation: independent unless the
    /// policy admits only same-session.
    #[arg(long)]
    clear_evaluation_mode: bool,
    /// Cancel the item and say why.
    #[arg(long, value_name = "REASON")]
    cancel: Option<String>,
    /// Cancel a required child and atomically waive its open parent's barrier; all ancestors must be open.
    #[arg(long, value_name = "REASON")]
    reject: Option<String>,
    /// Make this item wait for another open item.
    #[arg(long, value_name = "REF")]
    after: Option<String>,
    /// Remove one prerequisite edge from this item.
    #[arg(long, value_name = "REF")]
    drop_after: Option<String>,
    /// Waive one cancelled or superseded required child under an open parent
    /// with open ancestors; requires --reason.
    #[arg(long, value_name = "REF")]
    waive: Option<String>,
    /// Supersede this item with another item; requires --reason.
    #[arg(long, value_name = "REF")]
    supersede_with: Option<String>,
    /// Supersede a stranded child with an independent root, recording this reason.
    #[arg(long)]
    detach: Option<String>,
}

#[cfg(test)]
#[path = "bin_support/input_tests.rs"]
mod input_tests;

#[cfg(test)]
#[path = "bin_support/host_path_routing_tests.rs"]
mod host_path_routing_tests;

#[cfg(test)]
#[path = "bin_support/slow_warning_tests.rs"]
mod slow_warning_tests;

#[cfg(test)]
#[path = "bin_support/cli_tests.rs"]
mod tests;
