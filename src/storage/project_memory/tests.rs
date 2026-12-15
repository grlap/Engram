use chrono::{TimeZone, Utc};
use std::sync::{Arc, Barrier};

use super::*;
use crate::storage::test_support::{
    ascii65_session, assert_oversized_session_refusal, exact_64_ascii_session,
    exact_64_utf8_session, utf8_oversized_session,
};
use crate::storage::{
    AssuranceLevel, MAX_PROJECT_MEMORY_QUERY_BYTES, MAX_PROJECT_MEMORY_QUERY_TOKENS,
};
use crate::*;
use crate::{ProjectId, domain::ProvenanceLink};
use rusqlite::TransactionBehavior;

mod fts_terms;
mod fts_verification;
mod listing_acknowledgement;
mod partial;
pub(super) mod retiring;
mod revisions;

fn admit_project_memory_full(
    full: &ProjectMemoryFull,
    admission: crate::storage::ProjectMemoryAdmission,
) -> Result<(), StoreError> {
    crate::work_service::ensure_project_memory_full_is_admissible(full, admission)
}

fn actor(session: &str) -> ActorContext {
    ActorContext {
        actor_id: "project-memory-agent".into(),
        actor_kind: "agent".into(),
        assurance: AssuranceLevel::Asserted,
        run_id: None,
        session_id: Some(SessionId(session.into())),
        source_tool: Some("remember".into()),
        source_skill: None,
        provenance_chain: Vec::<ProvenanceLink>::new(),
        reason: "project memory test".into(),
    }
}

fn project_memory_request(
    project: &str,
    session: &str,
    key: Option<&str>,
    body: &str,
    at_ms: i64,
) -> RememberProjectMemoryRequest {
    RememberProjectMemoryRequest {
        revise: false,
        expected_revision: None,
        retiring_target: crate::domain::ProjectMemoryRetiringTargetChange::Keep,
        project_id: ProjectId(project.into()),
        session_id: SessionId(session.into()),
        key: key.map(str::to_owned),
        body: body.into(),
        actor: actor(session),
        created_at: Utc.timestamp_millis_opt(at_ms).unwrap(),
    }
}

struct RejectingRedactor;

impl Redactor for RejectingRedactor {
    fn inspect(&self, _prose: &str) -> Result<(), String> {
        Err("project-memory test refusal".into())
    }

    fn description(&self) -> &'static str {
        "project-memory rejecting test redactor"
    }
}

struct MatchingRedactor(&'static str);

impl Redactor for MatchingRedactor {
    fn inspect(&self, prose: &str) -> Result<(), String> {
        if prose == self.0 {
            Err("project-memory attribution refusal".into())
        } else {
            Ok(())
        }
    }

    fn description(&self) -> &'static str {
        "project-memory matching test redactor"
    }
}

fn assert_project_memory_advertisement_contract(
    store: &mut SqliteStore,
    project: &ProjectId,
    session: &SessionId,
) {
    let (count, changed) = store
        .project_memory_advertisement(project, session, None)
        .expect("first signal");
    assert_eq!(count, 1);
    assert!(changed);
    let changes_before_stable_signal = store.connection.total_changes();
    assert!(
        !store
            .project_memory_advertisement(project, session, None)
            .expect("stable signal")
            .1
    );
    assert_eq!(
        store.connection.total_changes(),
        changes_before_stable_signal,
        "an unchanged signal must not acquire the SQLite write lock"
    );
    let omitted = store
        .project_memory_advertisement_candidate(project, session, Some("fresh-context"))
        .expect("unacknowledged fresh context signal");
    assert!(omitted.changed);
    assert!(
        store
            .project_memory_advertisement_candidate(project, session, Some("fresh-context"))
            .expect("omitted signal reannounces")
            .changed
    );
    // An advancing next delivers the signal and never records the supplied
    // generation, so the signal repeats until a listing carries it.
    store
        .acknowledge_project_memory_advertisement(project, session, &omitted)
        .expect("acknowledge delivered signal");
    let stored_generation_digest = |store: &SqliteStore| {
        store
            .connection
            .query_row(
                "SELECT context_generation_digest FROM project_memory_advertisements
                 WHERE project_id = ?1 AND session_id = ?2",
                params![project.0, session.0],
                |row| row.get::<_, Option<String>>(0),
            )
            .expect("the session's row")
    };
    assert_eq!(stored_generation_digest(store), None);
    assert!(
        store
            .project_memory_advertisement_candidate(project, session, Some("fresh-context"))
            .expect("unlisted generation reannounces")
            .changed
    );
    let listing = store
        .project_memories_at_cut(project, session, &actor(&session.0), None, None, true, 20)
        .expect("list memories")
        .1
        .expect("the listing that records reads the position");
    store
        .acknowledge_project_memory_listing(project, session, listing, "fresh-context")
        .expect("record the listing");
    let digest = stored_generation_digest(store).expect("stored context-generation digest");
    assert_eq!(digest.len(), 64);
    assert_ne!(digest, "fresh-context");
    assert!(
        !store
            .project_memory_advertisement_candidate(project, session, Some("fresh-context"))
            .expect("listed generation stays quiet")
            .changed
    );
}

#[test]
fn project_memory_advertisement_bookkeeping_is_bounded_per_project() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let project = ProjectId("project-memory-advertisement-bound".into());
    let current_session = SessionId("current-session".into());
    let current_advertisement = ProjectMemoryAdvertisement {
        count: 0,
        changed: true,
        generation_unlisted: false,
        changes: None,
        change_position: 0,
    };
    store
        .acknowledge_project_memory_advertisement(
            &project,
            &current_session,
            &current_advertisement,
        )
        .expect("seed established session acknowledgement");
    store
        .connection
        .execute(
            "WITH RECURSIVE sessions(value) AS (
                 VALUES(0)
                 UNION ALL
                 SELECT value + 1 FROM sessions
                 WHERE value < ?2
             )
             INSERT INTO project_memory_advertisements (
                 project_id, session_id, context_generation_digest, memory_position
             )
             SELECT ?1, printf('session-%04d', value), NULL, 0 FROM sessions",
            params![project.0, MAX_PROJECT_MEMORY_ADVERTISEMENTS_PER_PROJECT + 8],
        )
        .expect("seed stale advertisement rows");
    store
        .acknowledge_project_memory_advertisement(
            &project,
            &current_session,
            &current_advertisement,
        )
        .expect("refresh established session and prune");
    let retained = store
        .connection
        .query_row(
            "SELECT COUNT(*) FROM project_memory_advertisements WHERE project_id = ?1",
            [project.0.as_str()],
            |row| row.get::<_, i64>(0),
        )
        .expect("count bounded advertisements");
    assert_eq!(retained, MAX_PROJECT_MEMORY_ADVERTISEMENTS_PER_PROJECT);
    let current_is_newest = store
        .connection
        .query_row(
            "SELECT rowid = (
                 SELECT MAX(rowid) FROM project_memory_advertisements WHERE project_id = ?1
             )
             FROM project_memory_advertisements
             WHERE project_id = ?1 AND session_id = ?2",
            params![project.0, current_session.0],
            |row| row.get::<_, bool>(0),
        )
        .expect("refreshed session receives the newest acknowledgement position");
    assert!(current_is_newest);
    assert!(
        !store
            .project_memory_advertisement_candidate(&project, &current_session, None)
            .expect("refreshed established session stays acknowledged")
            .changed
    );
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one lifecycle scenario pins create, replay, search visibility, forget, and advisory behavior"
)]
fn project_memory_create_refuse_read_forget_and_advertise_are_typed() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let project = ProjectId("project-memory-lifecycle".into());
    let session = SessionId("memory-session".into());
    let request = project_memory_request(
        &project.0,
        &session.0,
        None,
        "Alpha beta\nfull project observation",
        1_700_000_000_000,
    );
    let created = store
        .remember_project_memory(&request, &DevelopmentNoopRedactor)
        .expect("remember");
    assert_eq!(created.key, "alpha-beta-full-project-observation");
    assert!(!created.duplicate);
    assert!(
        store
            .remember_project_memory(&request, &DevelopmentNoopRedactor)
            .expect("exact replay")
            .duplicate
    );
    let mut changed_context = request.clone();
    changed_context.actor.provenance_chain.push(ProvenanceLink {
        relation: crate::domain::ProvenanceRelation::DerivedFrom,
        source: "model=changed-after-lost-response".into(),
        reference: Some(crate::domain::ACTOR_CONTEXT_PROVENANCE_REFERENCE.into()),
    });
    assert!(
        store
            .remember_project_memory(&changed_context, &DevelopmentNoopRedactor)
            .expect("attribution-only context change replays the original memory")
            .duplicate
    );

    let collision = project_memory_request(
        &project.0,
        &session.0,
        Some(&created.key),
        "different body",
        1_700_000_001_000,
    );
    assert!(matches!(
        store.remember_project_memory(&collision, &DevelopmentNoopRedactor),
        Err(StoreError::ProjectMemoryExists(key)) if key == created.key
    ));
    let full = store
        .project_memory_full(&project, &session, &actor(&session.0), &created.key, None)
        .expect("full read");
    assert_eq!(full.body, request.body);
    let list = store
        .project_memories(&project, &session, &actor(&session.0), None, None)
        .expect("list");
    assert_eq!(list.memories.len(), 1);
    assert_eq!(list.memories[0].first_line, "Alpha beta");
    let observed = store
        .inspect_historical_memory_projections(
            &project,
            None,
            None,
            &session,
            "project-memory-agent",
            Some("observation"),
            20,
        )
        .expect("generic search excludes dedicated project memories");
    assert!(observed.is_empty(), "{observed:?}");
    assert_project_memory_advertisement_contract(&mut store, &project, &session);

    assert!(matches!(
        store.forget_project_memory(
            &ForgetProjectMemoryRequest {
                project_id: project.clone(),
                session_id: session.clone(),
                key: created.key.clone(),
                actor: actor(&session.0),
                created_at: Utc.timestamp_millis_opt(1_699_999_999_999).unwrap(),
            },
            &DevelopmentNoopRedactor,
        ),
        Err(StoreError::InvalidProjectMemory(message))
            if message.contains("precedes the remembered timestamp")
    ));
    assert_eq!(
        store
            .project_memory_full(&project, &session, &actor(&session.0), &created.key, None)
            .expect("clock-skew refusal leaves memory active")
            .body,
        request.body
    );

    let forgotten = store
        .forget_project_memory(
            &ForgetProjectMemoryRequest {
                project_id: project.clone(),
                session_id: session.clone(),
                key: created.key.clone(),
                actor: actor(&session.0),
                created_at: Utc.timestamp_millis_opt(1_700_000_002_000).unwrap(),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("forget");
    assert!(!forgotten.duplicate);
    assert!(
        store
            .forget_project_memory(
                &ForgetProjectMemoryRequest {
                    project_id: project.clone(),
                    session_id: session.clone(),
                    key: created.key.clone(),
                    actor: actor(&session.0),
                    created_at: Utc.timestamp_millis_opt(1_700_000_003_000).unwrap(),
                },
                &DevelopmentNoopRedactor
            )
            .expect("forget replay")
            .duplicate
    );
    assert!(matches!(
        store.project_memory_full(&project, &session, &actor(&session.0), &created.key, None),
        Err(StoreError::ProjectMemoryRetired(_))
    ));
    assert!(matches!(
        store.remember_project_memory(&request, &DevelopmentNoopRedactor),
        Err(StoreError::ProjectMemoryRetired(_))
    ));
    let observed = store
        .inspect_historical_memory_projections(
            &project,
            None,
            None,
            &session,
            "project-memory-agent",
            Some("observation"),
            20,
        )
        .expect("forgotten project memory is excluded from generic search");
    assert!(observed.is_empty(), "{observed:?}");
    let observed = store
        .project_memories(&project, &session, &actor(&session.0), None, None)
        .expect("forgotten project memory is excluded from dedicated listing")
        .memories;
    assert!(observed.is_empty(), "{observed:?}");
    assert_eq!(
        store
            .project_memory_advertisement(&project, &session, None)
            .expect("forget signal"),
        (0, true)
    );
}

#[test]
fn project_memory_listing_continues_by_safe_key_and_search_is_bounded() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let project = ProjectId("project-memory-listing".into());
    let session = SessionId("memory-list-session".into());
    for index in 0..25 {
        let request = project_memory_request(
            &project.0,
            &session.0,
            Some(&format!("memory-{index:02}")),
            &format!("needle observation {index}"),
            1_700_000_000_000 + index,
        );
        store
            .remember_project_memory(&request, &DevelopmentNoopRedactor)
            .expect("remember fixture");
    }
    let first = store
        .project_memories(&project, &session, &actor(&session.0), None, None)
        .expect("first page");
    assert_eq!(first.memories.len(), PROJECT_MEMORY_LIST_LIMIT);
    assert_eq!(first.next_after.as_deref(), Some("memory-19"));
    let second = store
        .project_memories(
            &project,
            &session,
            &actor(&session.0),
            None,
            first.next_after.as_deref(),
        )
        .expect("second page");
    assert_eq!(second.memories.len(), 5);
    assert!(second.exhausted);
    assert!(second.next_after.is_none());

    let filtered = store
        .project_memories(&project, &session, &actor(&session.0), Some("needle"), None)
        .expect("filtered");
    assert_eq!(filtered.memories.len(), PROJECT_MEMORY_LIST_LIMIT);
    assert!(filtered.next_after.is_none());
    assert_eq!(filtered.omitted_count, 5);
    assert!(!filtered.exhausted);

    let complete = store
        .project_memories(
            &project,
            &session,
            &actor(&session.0),
            Some("observation 24"),
            None,
        )
        .expect("complete filtered result");
    assert_eq!(complete.memories.len(), 1);
    assert_eq!(complete.omitted_count, 0);
    assert!(complete.exhausted);

    store
        .remember_project_memory(
            &project_memory_request(
                &project.0,
                &session.0,
                Some("my_key"),
                "ranking exact key",
                1_700_000_000_100,
            ),
            &DevelopmentNoopRedactor,
        )
        .expect("remember exact ranking key");
    store
        .remember_project_memory(
            &project_memory_request(
                &project.0,
                &session.0,
                Some("aaa-my_key"),
                "ranking prefix key",
                1_700_000_000_101,
            ),
            &DevelopmentNoopRedactor,
        )
        .expect("remember competing ranking key");
    let ranked = store
        .project_memories(&project, &session, &actor(&session.0), Some("my_key"), None)
        .expect("rank exact underscore key");
    assert_eq!(ranked.memories[0].key, "my_key");
    assert!(matches!(
        store.project_memories(
            &project,
            &session,
            &actor(&session.0),
            Some("needle"),
            Some("memory-00"),
        ),
        Err(StoreError::InvalidProjectMemory(message)) if message.contains("does not accept --after")
    ));
}

#[test]
fn project_memory_filtered_search_ranks_relevance_before_key_order() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let project = ProjectId("project-memory-relevance".into());
    let session = SessionId("memory-relevance-session".into());
    for index in 0..PROJECT_MEMORY_LIST_LIMIT {
        store
            .remember_project_memory(
                &project_memory_request(
                    &project.0,
                    &session.0,
                    Some(&format!("aaa-{index:02}")),
                    "needle observation",
                    1_700_000_000_000 + i64::try_from(index).expect("fixture index"),
                ),
                &DevelopmentNoopRedactor,
            )
            .expect("remember alphabetical fixture");
    }
    store
        .remember_project_memory(
            &project_memory_request(
                &project.0,
                &session.0,
                Some("zzz-most-relevant"),
                "needle needle needle needle needle",
                1_700_000_000_100,
            ),
            &DevelopmentNoopRedactor,
        )
        .expect("remember relevance fixture");

    let ranked = store
        .project_memories(&project, &session, &actor(&session.0), Some("needle"), None)
        .expect("ranked filtered result");
    assert_eq!(ranked.memories.len(), PROJECT_MEMORY_LIST_LIMIT);
    assert_eq!(ranked.memories[0].key, "zzz-most-relevant");
    assert_eq!(ranked.omitted_count, 1);
}

#[test]
fn project_memory_search_uses_unicode_case_folding() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let project = ProjectId("project-memory-unicode-search".into());
    let session = SessionId("unicode-search-session".into());
    store
        .remember_project_memory(
            &project_memory_request(
                &project.0,
                &session.0,
                Some("unicode-memory"),
                "ÖSTERREICH project observation",
                1_700_000_000_000,
            ),
            &DevelopmentNoopRedactor,
        )
        .expect("remember Unicode search fixture");
    let unicode = store
        .project_memories(
            &project,
            &session,
            &actor(&session.0),
            Some("österreich"),
            None,
        )
        .expect("Unicode case-insensitive memory search");
    assert_eq!(unicode.memories.len(), 1);
    assert_eq!(unicode.memories[0].key, "unicode-memory");
    assert!(unicode.exhausted);
}

/// A lone underscore is a separator to the full-text tokenizer, so it indexes
/// nothing; a search term made of it alone must not decide whether a memory
/// verifies or is found.
#[test]
fn a_memory_holding_a_lone_underscore_verifies_and_stays_searchable() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let project = ProjectId("project-memory-lone-underscore".into());
    let session = SessionId("lone-underscore-session".into());
    store
        .remember_project_memory(
            &project_memory_request(
                &project.0,
                &session.0,
                Some("separator-rule"),
                "Keys allow letters, digits, space and `_ . - : \\ /`; engram_check names the probe",
                1_700_000_000_000,
            ),
            &DevelopmentNoopRedactor,
        )
        .expect("remember a memory holding a lone underscore");
    // A query with nothing to search for once matched this phrase instead.
    store
        .remember_project_memory(
            &project_memory_request(
                &project.0,
                &session.0,
                Some("decoy"),
                "engram no match",
                1_700_000_000_001,
            ),
            &DevelopmentNoopRedactor,
        )
        .expect("remember a decoy memory");
    let report = store.verify_all().expect("doctor");
    assert!(report.is_healthy(), "{report:?}");

    let found = |query: &str| {
        store
            .project_memories(&project, &session, &actor(&session.0), Some(query), None)
            .expect("search")
            .memories
            .into_iter()
            .map(|row| row.key)
            .collect::<Vec<_>>()
    };
    assert_eq!(found("space _ digits"), ["separator-rule"]);
    assert_eq!(found("engram_check"), ["separator-rule"]);
    // An underscore inside a fragment still keeps its words together, in order.
    let observed = found("check_engram");
    assert!(observed.is_empty(), "{observed:?}");
    for query in ["_", "___", "--", "::"] {
        assert!(
            found(query).is_empty(),
            "{query:?} has nothing to search for"
        );
    }

    let sixteen = (0..MAX_PROJECT_MEMORY_QUERY_TOKENS)
        .map(|index| format!("t{index}"))
        .collect::<Vec<_>>()
        .join(" _ ");
    assert!(
        store
            .project_memories(&project, &session, &actor(&session.0), Some(&sixteen), None)
            .is_ok(),
        "lone underscores must not count toward the search-token limit"
    );
    assert!(matches!(
        store.project_memories(
            &project,
            &session,
            &actor(&session.0),
            Some(&format!("{sixteen} _ overflow")),
            None,
        ),
        Err(StoreError::InvalidProjectMemory(message)) if message.contains("search tokens")
    ));

    let version: String = store
        .connection
        .query_row(
            "SELECT head.version_id FROM memory_heads AS head
             JOIN objects AS object ON object.object_id = head.version_id
             WHERE json_extract(object.canonical_json, '$.project_key') = 'separator-rule'",
            [],
            |row| row.get(0),
        )
        .expect("the memory's version");
    // Removes the index's structure record and segments but keeps each
    // memory's stored text, so the content binding still holds and only the
    // index's own integrity check can report the damage.
    store
        .connection
        .execute("DELETE FROM object_fts_data WHERE id > 1", [])
        .expect("corrupt the full-text index, keeping the stored text");
    let damaged = store.verify_all().expect("doctor after damage");
    assert!(
        damaged
            .invalid_objects
            .iter()
            .any(|label| label.starts_with("object_fts:fts_index:")),
        "the index check must still catch damage to the index: {damaged:?}"
    );
    assert!(
        !damaged
            .invalid_objects
            .contains(&format!("object_fts:{version}:projection_binding")),
        "the stored text still binds: {damaged:?}"
    );
}

#[test]
fn project_memory_search_query_is_bounded_before_fts() {
    let store = SqliteStore::open_in_memory().expect("store");
    let project = ProjectId("project-memory-query-bounds".into());
    let session = SessionId("memory-query-session".into());
    assert!(
        store
            .project_memories(
                &project,
                &session,
                &actor(&session.0),
                Some(&"x".repeat(MAX_PROJECT_MEMORY_QUERY_BYTES)),
                None,
            )
            .is_ok()
    );
    assert!(matches!(
        store.project_memories(
            &project,
            &session,
            &actor(&session.0),
            Some(&"x".repeat(MAX_PROJECT_MEMORY_QUERY_BYTES + 1)),
            None,
        ),
        Err(StoreError::InvalidProjectMemory(message)) if message.contains("UTF-8 bytes")
    ));
    let allowed_tokens = (0..MAX_PROJECT_MEMORY_QUERY_TOKENS)
        .map(|index| format!("t{index}"))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        store
            .project_memories(
                &project,
                &session,
                &actor(&session.0),
                Some(&allowed_tokens),
                None,
            )
            .is_ok()
    );
    let too_many_tokens = format!("{allowed_tokens} overflow");
    assert!(matches!(
        store.project_memories(
            &project,
            &session,
            &actor(&session.0),
            Some(&too_many_tokens),
            None,
        ),
        Err(StoreError::InvalidProjectMemory(message)) if message.contains("search tokens")
    ));
}

#[test]
fn terminal_project_memory_tombstone_dominates_projection_replay_order() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let project = ProjectId("project-memory-terminal-rebuild".into());
    let session = SessionId("terminal-rebuild-session".into());
    let created_at = Utc.timestamp_millis_opt(1_700_000_000_000).unwrap();
    let key = "terminal-rebuild";
    let request = project_memory_request(
        &project.0,
        &session.0,
        Some(key),
        "terminal rebuild observation",
        created_at.timestamp_millis(),
    );
    let prepared =
        prepare_project_memory(&request, key, None, None, false).expect("prepare memory");
    let tombstone = MemoryAssertionEvent {
        schema_version: SCHEMA_VERSION,
        memory_id: prepared.version.memory_id,
        version: prepared.version_object.key().clone(),
        status: MemoryStatus::Tombstoned,
        policy_reason: "explicit project-memory forget".into(),
        actor: request.actor.clone(),
        created_at,
    };
    let tombstone_object = CanonicalObject::freeze(&tombstone).expect("freeze tombstone");
    let transaction = store
        .connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .expect("begin fixture transaction");
    SqliteStore::insert_object(&transaction, "memory_version", &prepared.version_object)
        .expect("insert version");
    SqliteStore::insert_object(
        &transaction,
        "memory_assertion_event",
        &prepared.assertion_object,
    )
    .expect("insert active assertion");
    SqliteStore::insert_object(&transaction, "memory_assertion_event", &tombstone_object)
        .expect("insert tombstone assertion");
    SqliteStore::apply_memory_projection(
        &transaction,
        prepared.version_object.key(),
        tombstone_object.key(),
        &prepared.version,
        &tombstone,
        MemoryProjectionMode::Replay,
    )
    .expect("apply tombstone first");
    SqliteStore::apply_memory_projection(
        &transaction,
        prepared.version_object.key(),
        prepared.assertion_object.key(),
        &prepared.version,
        &prepared.assertion,
        MemoryProjectionMode::Replay,
    )
    .expect("later live replay cannot replace tombstone");
    transaction.commit().expect("commit fixture objects");
    let live_transaction = store
        .connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .expect("begin refused live projection");
    assert!(matches!(
        SqliteStore::apply_memory_projection(
            &live_transaction,
            prepared.version_object.key(),
            prepared.assertion_object.key(),
            &prepared.version,
            &prepared.assertion,
            MemoryProjectionMode::Live,
        ),
        Err(StoreError::InvalidMemoryProjection(message))
            if message.contains("cannot replace terminal memory head")
    ));
    drop(live_transaction);
    assert!(matches!(
        store.project_memory_full(&project, &session, &actor(&session.0), key, None),
        Err(StoreError::ProjectMemoryRetired(retired)) if retired == key
    ));
    let observed = store
        .inspect_historical_memory_projections(
            &project,
            None,
            None,
            &session,
            "project-memory-agent",
            Some("terminal rebuild"),
            20,
        )
        .expect("tombstoned memory stays hidden");
    assert!(observed.is_empty(), "{observed:?}");
}

#[test]
fn project_memory_size_and_binding_refuse_before_persistence() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let accepted = project_memory_request(
        "project-memory-bounds",
        "memory-bound-session",
        Some("plain-boundary"),
        &"x".repeat(MAX_PROJECT_MEMORY_BODY_BYTES),
        1_700_000_000_000,
    );
    store
        .remember_project_memory_with_admission(
            &accepted,
            &DevelopmentNoopRedactor,
            admit_project_memory_full,
        )
        .expect("plain 8 KiB body fits the envelope");
    let escaped = project_memory_request(
        "project-memory-bounds",
        "memory-bound-session",
        Some("escaped-boundary"),
        &"\"".repeat(MAX_PROJECT_MEMORY_BODY_BYTES),
        1_700_000_001_000,
    );
    assert!(matches!(
        store.remember_project_memory_with_admission(
            &escaped,
            &DevelopmentNoopRedactor,
            admit_project_memory_full,
        ),
        Err(StoreError::InvalidProjectMemory(message)) if message.contains("serialized full memory response")
    ));
    for key in [
        "Uppercase",
        "-leading",
        &"x".repeat(MAX_PROJECT_MEMORY_KEY_BYTES + 1),
    ] {
        let request = project_memory_request(
            "project-memory-refusals",
            "memory-refusal-session",
            Some(key),
            "body",
            1_700_000_003_000,
        );
        assert!(matches!(
            store.remember_project_memory(&request, &DevelopmentNoopRedactor),
            Err(StoreError::InvalidProjectMemory(message)) if message.contains("memory key")
        ));
    }
    let unsluggable = project_memory_request(
        "project-memory-refusals",
        "memory-refusal-session",
        None,
        "--- ...",
        1_700_000_004_000,
    );
    assert!(matches!(
        store.remember_project_memory(&unsluggable, &DevelopmentNoopRedactor),
        Err(StoreError::InvalidProjectMemory(message)) if message.contains("cannot produce a safe key")
    ));
    let rejected = project_memory_request(
        "project-memory-refusals",
        "memory-refusal-session",
        Some("redactor-refusal"),
        "body",
        1_700_000_005_000,
    );
    assert!(matches!(
        store.remember_project_memory(&rejected, &RejectingRedactor),
        Err(StoreError::RedactionRefused(message)) if message == "project-memory test refusal"
    ));
    let missing_project = ProjectId("project-memory-missing".into());
    let missing_session = SessionId("memory-missing-session".into());
    assert!(matches!(
        store.project_memory_full(
            &missing_project,
            &missing_session,
            &actor(&missing_session.0),
            "never-used",
            None,
        ),
        Err(StoreError::ProjectMemoryNotFound(key)) if key == "never-used"
    ));
}

#[test]
fn project_memory_binding_and_context_generation_refusals_are_bounded() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let mut unauthorized = project_memory_request(
        "project-memory-bounds",
        "memory-bound-session",
        Some("unauthorized"),
        "body",
        1_700_000_002_000,
    );
    unauthorized.actor.session_id = Some(SessionId("another-session".into()));
    assert!(matches!(
        store.remember_project_memory(&unauthorized, &DevelopmentNoopRedactor),
        Err(StoreError::ProjectMemoryBindingInvalid)
    ));
    let mut blank_session = project_memory_request(
        "project-memory-bounds",
        "   ",
        Some("blank-session"),
        "body",
        1_700_000_002_500,
    );
    blank_session.actor.session_id = Some(SessionId("   ".into()));
    assert!(matches!(
        store.remember_project_memory(&blank_session, &DevelopmentNoopRedactor),
        Err(StoreError::ProjectMemoryBindingInvalid)
    ));
    for invalid_generation in [
        "x".repeat(MAX_CONTEXT_GENERATION_BYTES + 1),
        "invalid\ngeneration".into(),
    ] {
        assert!(matches!(
            store.project_memory_advertisement_candidate(
                &ProjectId("project-memory-bounds".into()),
                &SessionId("memory-bound-session".into()),
                Some(&invalid_generation),
            ),
            Err(StoreError::InvalidProjectMemory(message))
                if message.contains("context_generation")
        ));
    }
    assert_eq!(
        store
            .connection
            .query_row(
                "SELECT COUNT(*) FROM objects WHERE object_kind = 'memory_version'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .expect("count versions"),
        0
    );
}

#[test]
fn project_memory_attribution_is_bounded_and_redacted_on_create_and_forget() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let project = ProjectId("project-memory-attribution".into());
    let session = SessionId("memory-attribution-session".into());

    let mut oversized = project_memory_request(
        &project.0,
        &session.0,
        Some("oversized-attribution"),
        "body",
        1_700_000_000_000,
    );
    oversized.actor.source_tool = Some("x".repeat(MAX_PROJECT_MEMORY_ATTRIBUTION_TEXT_BYTES + 1));
    assert!(matches!(
        store.remember_project_memory(&oversized, &DevelopmentNoopRedactor),
        Err(StoreError::InvalidProjectMemory(message))
            if message.contains("source tool")
    ));

    let mut too_many_links = project_memory_request(
        &project.0,
        &session.0,
        Some("too-many-links"),
        "body",
        1_700_000_000_001,
    );
    too_many_links.actor.provenance_chain = (0..=MAX_PROJECT_MEMORY_PROVENANCE_LINKS)
        .map(|index| ProvenanceLink {
            relation: crate::domain::ProvenanceRelation::AssertedBy,
            source: format!("source-{index}"),
            reference: None,
        })
        .collect();
    assert!(matches!(
        store.remember_project_memory(&too_many_links, &DevelopmentNoopRedactor),
        Err(StoreError::InvalidProjectMemory(message))
            if message.contains("provenance links")
    ));

    let mut rejected_create = project_memory_request(
        &project.0,
        &session.0,
        Some("rejected-create"),
        "safe body",
        1_700_000_000_002,
    );
    rejected_create.actor.source_skill = Some("reject-attribution".into());
    assert!(matches!(
        store.remember_project_memory(
            &rejected_create,
            &MatchingRedactor("reject-attribution"),
        ),
        Err(StoreError::RedactionRefused(message))
            if message == "project-memory attribution refusal"
    ));

    let retained = project_memory_request(
        &project.0,
        &session.0,
        Some("retained"),
        "retained body",
        1_700_000_000_004,
    );
    store
        .remember_project_memory(&retained, &DevelopmentNoopRedactor)
        .expect("remember retained fixture");
    let mut forget_actor = actor(&session.0);
    forget_actor.reason = "reject-forget-attribution".into();
    assert!(matches!(
        store.forget_project_memory(
            &ForgetProjectMemoryRequest {
                project_id: project.clone(),
                session_id: session.clone(),
                key: "retained".into(),
                actor: forget_actor,
                created_at: Utc.timestamp_millis_opt(1_700_000_000_005).unwrap(),
            },
            &MatchingRedactor("reject-forget-attribution"),
        ),
        Err(StoreError::RedactionRefused(message))
            if message == "project-memory attribution refusal"
    ));
    assert!(
        store
            .project_memory_full(&project, &session, &actor(&session.0), "retained", None)
            .is_ok(),
        "a refused forget must leave the retained memory live"
    );
}

#[test]
fn project_memory_attribution_canonical_byte_limit_is_inclusive() {
    let mut attribution = actor("attribution-size-boundary");
    attribution.provenance_chain = (0..MAX_PROJECT_MEMORY_PROVENANCE_LINKS)
        .map(|_| ProvenanceLink {
            relation: crate::domain::ProvenanceRelation::AssertedBy,
            source: "x".into(),
            reference: None,
        })
        .collect();
    let initial_size = crate::canonical::canonical_bytes(&attribution)
        .unwrap()
        .len();
    let mut remaining = MAX_PROJECT_MEMORY_ATTRIBUTION_BYTES - initial_size;
    for link in &mut attribution.provenance_chain {
        let additional = remaining.min(MAX_PROJECT_MEMORY_ATTRIBUTION_TEXT_BYTES - 1);
        link.source.push_str(&"x".repeat(additional));
        remaining -= additional;
    }
    assert_eq!(remaining, 0);
    assert_eq!(
        crate::canonical::canonical_bytes(&attribution)
            .unwrap()
            .len(),
        MAX_PROJECT_MEMORY_ATTRIBUTION_BYTES
    );
    validate_project_memory_actor_shape(&attribution).expect("exact byte limit is admitted");

    attribution.reason.push('x');
    assert!(matches!(
        validate_project_memory_actor_shape(&attribution),
        Err(StoreError::InvalidProjectMemory(message))
            if message == format!(
                "project-memory attribution exceeds the {MAX_PROJECT_MEMORY_ATTRIBUTION_BYTES}-byte canonical limit"
            )
    ));
}

#[test]
fn project_memory_context_only_retry_uses_the_stored_delivery_envelope() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let project = ProjectId("project-memory-context-replay-boundary".into());
    let session = SessionId("memory-context-boundary-session".into());
    let mut request = project_memory_request(
        &project.0,
        &session.0,
        Some("context-replay-boundary"),
        &"x".repeat(crate::domain::MAX_PROJECT_MEMORY_BODY_BYTES),
        1_700_000_000_000,
    );
    request.actor.actor_id = "a".repeat(3_850);
    let mut original = ProjectMemoryFull {
        revision: 1,
        current_revision: 1,
        key: "context-replay-boundary".into(),
        body: request.body.clone(),
        remembered_at: request.created_at,
        actor_id: request.actor.actor_id.clone(),
        actor_context: None,
        reported_source: None,
        session_id: request.actor.session_id.clone(),
        retiring_target: None,
        retiring_state: None,
        retiring_target_dropped: None,
        workaround: None,
    };
    // Fit the actual current and widest historical CLI/MCP envelopes rather
    // than assuming that the current CLI envelope is the largest one.
    while admit_project_memory_full(
        &original,
        crate::storage::ProjectMemoryAdmission::NewVersion,
    )
    .is_err()
    {
        assert!(original.actor_id.pop().is_some());
    }
    let mut oversized = original.clone();
    oversized.actor_id.push('a');
    assert!(
        admit_project_memory_full(
            &oversized,
            crate::storage::ProjectMemoryAdmission::NewVersion
        )
        .is_err()
    );
    request.actor.actor_id.clone_from(&original.actor_id);
    let created = store
        .remember_project_memory_with_admission(
            &request,
            &DevelopmentNoopRedactor,
            admit_project_memory_full,
        )
        .expect("original bounded memory");
    assert!(!created.duplicate);

    let mut retry = request.clone();
    retry.actor.provenance_chain.push(ProvenanceLink {
        relation: crate::domain::ProvenanceRelation::DerivedFrom,
        source: "c".repeat(crate::domain::MAX_ACTOR_CONTEXT_BYTES),
        reference: Some(crate::domain::ACTOR_CONTEXT_PROVENANCE_REFERENCE.into()),
    });
    let incoming = ProjectMemoryFull {
        revision: 1,
        current_revision: 1,
        key: "context-replay-boundary".into(),
        body: retry.body.clone(),
        remembered_at: retry.created_at,
        actor_id: retry.actor.actor_id.clone(),
        actor_context: retry.actor.attribution_context().map(str::to_owned),
        reported_source: None,
        session_id: retry.actor.session_id.clone(),
        retiring_target: None,
        retiring_state: None,
        retiring_target_dropped: None,
        workaround: None,
    };
    assert!(
        admit_project_memory_full(
            &incoming,
            crate::storage::ProjectMemoryAdmission::NewVersion
        )
        .is_err(),
        "the retry's larger transient attribution must cross the response boundary"
    );
    let replay = store
        .remember_project_memory_with_admission(
            &retry,
            &DevelopmentNoopRedactor,
            admit_project_memory_full,
        )
        .expect("context-only retry uses the stored original envelope");
    assert!(replay.duplicate);
    let retained = store
        .project_memory_full(&project, &session, &request.actor, &created.key, None)
        .expect("retained original memory");
    assert_eq!(retained.actor_context, None);
    assert_eq!(retained.remembered_at, request.created_at);
}

#[test]
fn project_memory_redactor_inspects_actor_context_provenance() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let mut request = project_memory_request(
        "project-memory-context-redaction",
        "memory-context-session",
        Some("rejected-context"),
        "safe body",
        1_700_000_000_003,
    );
    request.actor.provenance_chain.push(ProvenanceLink {
        relation: crate::domain::ProvenanceRelation::DerivedFrom,
        source: "model=secret-bearing-context".into(),
        reference: Some(crate::domain::ACTOR_CONTEXT_PROVENANCE_REFERENCE.into()),
    });

    assert!(matches!(
        store.remember_project_memory(
            &request,
            &MatchingRedactor("model=secret-bearing-context"),
        ),
        Err(StoreError::RedactionRefused(message))
            if message == "project-memory attribution refusal"
    ));

    let mut duplicated = request.clone();
    duplicated.actor.provenance_chain.push(ProvenanceLink {
        relation: crate::domain::ProvenanceRelation::DerivedFrom,
        source: "model=second-context".into(),
        reference: Some(crate::domain::ACTOR_CONTEXT_PROVENANCE_REFERENCE.into()),
    });
    assert!(matches!(
        store.remember_project_memory(&duplicated, &DevelopmentNoopRedactor),
        Err(StoreError::InvalidProjectMemory(detail))
            if detail.contains("at most one value")
    ));

    let mut oversized = request;
    oversized.actor.provenance_chain[0].source =
        "x".repeat(crate::domain::MAX_ACTOR_CONTEXT_BYTES + 1);
    assert!(matches!(
        store.remember_project_memory(&oversized, &DevelopmentNoopRedactor),
        Err(StoreError::InvalidProjectMemory(detail))
            if detail.contains("not normalized and bounded")
    ));
}

#[test]
fn project_memory_session_spelling_matches_the_work_actor_convention() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let project = ProjectId("project-memory-padded-session".into());
    let padded_session = SessionId(" padded-session ".into());
    let padded = project_memory_request(
        &project.0,
        &padded_session.0,
        Some("padded-session"),
        "padded session body",
        1_700_000_000_005,
    );
    store
        .remember_project_memory(&padded, &DevelopmentNoopRedactor)
        .expect("project memory follows the same nonblank session convention as work");
    let padded_full = store
        .project_memory_full(
            &project,
            &padded_session,
            &actor(&padded_session.0),
            "padded-session",
            None,
        )
        .expect("read padded-session attribution");
    assert_eq!(padded_full.session_id, Some(padded_session));
}

#[test]
fn project_memory_preview_uses_the_first_nonblank_line() {
    assert_eq!(
        project_memory_first_line("\n \t \nActual project observation\nLater detail"),
        "Actual project observation"
    );
}

#[test]
fn keyed_project_memory_shape_is_rechecked_from_canonical_bytes() {
    let request = project_memory_request(
        "project-memory-shape",
        "memory-shape-session",
        Some("valid-key"),
        "valid body",
        1_700_000_000_000,
    );
    let prepared =
        prepare_project_memory(&request, "valid-key", None, None, false).expect("prepare fixture");
    let mut invalid_versions = Vec::new();
    let mut invalid_key = prepared.version.clone();
    invalid_key.project_key = Some("Unsafe Key".into());
    invalid_versions.push(invalid_key);
    let mut oversized_body = prepared.version.clone();
    oversized_body.body = "x".repeat(MAX_PROJECT_MEMORY_BODY_BYTES + 1);
    invalid_versions.push(oversized_body);
    let mut forged_shape = prepared.version.clone();
    forged_shape.tags.clear();
    invalid_versions.push(forged_shape);
    let mut oversized_actor = prepared.version.clone();
    oversized_actor.actor.reason = "x".repeat(MAX_PROJECT_MEMORY_ATTRIBUTION_TEXT_BYTES + 1);
    invalid_versions.push(oversized_actor);

    for version in invalid_versions {
        let version_object = CanonicalObject::freeze(&version).expect("freeze invalid version");
        let mut assertion = prepared.assertion.clone();
        assertion.version = version_object.key().clone();
        assert!(matches!(
            validate_keyed_project_memory_shape(&version, &assertion),
            Err(StoreError::InvalidMemoryProjection(message))
                if message.contains("invalid canonical shape")
        ));
    }
}

#[test]
fn project_memory_rebuild_refuses_a_hash_consistent_unsafe_key() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let request = project_memory_request(
        "project-memory-rebuild-shape",
        "memory-rebuild-shape-session",
        Some("valid-key"),
        "valid body",
        1_700_000_000_000,
    );
    let prepared =
        prepare_project_memory(&request, "valid-key", None, None, false).expect("prepare fixture");
    let mut version = prepared.version;
    version.project_key = Some("Unsafe Key".into());
    let version_object = CanonicalObject::freeze(&version).expect("freeze malformed version");
    let mut assertion = prepared.assertion;
    assertion.version = version_object.key().clone();
    let assertion_object = CanonicalObject::freeze(&assertion).expect("freeze bound assertion");
    let transaction = store
        .connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .expect("begin restore fixture");
    SqliteStore::insert_object(&transaction, "memory_version", &version_object)
        .expect("insert malformed but hash-consistent version");
    SqliteStore::insert_object(&transaction, "memory_assertion_event", &assertion_object)
        .expect("insert bound assertion");
    assert!(matches!(
        SqliteStore::apply_memory_projection(
            &transaction,
            version_object.key(),
            assertion_object.key(),
            &version,
            &assertion,
            MemoryProjectionMode::Replay,
        ),
        Err(StoreError::InvalidMemoryProjection(message))
            if message.contains("invalid canonical shape")
    ));
}

#[test]
fn doctor_rejects_memory_head_projection_and_canonical_drift() {
    let dir = tempfile::tempdir().expect("tempdir");
    let database = dir.path().join("engram.db");
    let mut store = SqliteStore::open(&database).expect("store");
    let project = ProjectId("project-memory-integrity".into());
    let session = SessionId("memory-integrity-session".into());
    let request = project_memory_request(
        &project.0,
        &session.0,
        Some("integrity-key"),
        "trusted body",
        1_700_000_000_000,
    );
    store
        .remember_project_memory(&request, &DevelopmentNoopRedactor)
        .expect("remember fixture");
    let memory_id: String = store
        .connection
        .query_row(
            "SELECT memory_id FROM memory_heads WHERE project_id = ?1",
            [project.0.as_str()],
            |row| row.get(0),
        )
        .expect("memory id");
    store
        .connection
        .execute(
            "UPDATE memory_heads SET body = 'forged body' WHERE project_id = ?1",
            [project.0.as_str()],
        )
        .expect("corrupt projected body");
    let report = store.verify_all().expect("doctor body drift");
    assert!(
        report
            .invalid_objects
            .iter()
            .any(|item| item == &format!("memory_head:{memory_id}")),
        "{report:?}"
    );
    assert!(
        !report
            .invalid_objects
            .iter()
            .any(|item| item.starts_with("memory_head:missing:")),
        "drifted durable head must not also report missing: {report:?}"
    );
    store
        .connection
        .execute(
            "UPDATE memory_heads SET body = 'trusted body', status = 'tombstoned' WHERE project_id = ?1",
            [project.0.as_str()],
        )
        .expect("corrupt projected status");
    let report = store.verify_all().expect("doctor status drift");
    assert!(
        report
            .invalid_objects
            .iter()
            .any(|item| item == &format!("memory_head:{memory_id}")),
        "{report:?}"
    );
    store
        .connection
        .execute(
            "UPDATE memory_heads SET status = 'active' WHERE project_id = ?1",
            [project.0.as_str()],
        )
        .expect("restore projected status");

    // Rebuildable `project_memory_heads` drift is flagged by doctor and rebuilt
    // cleanly by explicit projection repair.
    store
        .connection
        .execute(
            "UPDATE project_memory_heads SET first_line = 'forged line', revision = 99
             WHERE project_id = ?1",
            [project.0.as_str()],
        )
        .expect("corrupt rebuildable project_memory_heads");
    let report = store
        .verify_all()
        .expect("doctor project_memory_heads drift");
    assert!(
        report
            .invalid_objects
            .iter()
            .any(|item| item == "project_memory_heads:projection_binding"),
        "{report:?}"
    );
    drop(store);
    let repaired = SqliteStore::repair_rebuildable_projections(&database)
        .expect("repair rebuildable project_memory_heads");
    assert!(repaired.is_healthy(), "{repaired:?}");
    let store = SqliteStore::open(&database).expect("reopen repaired store");
    let listed = store
        .project_memories(&project, &session, &actor(&session.0), None, None)
        .expect("list after repair");
    assert_eq!(listed.memories.len(), 1);
    assert_eq!(listed.memories[0].first_line, "trusted body");
    assert_eq!(listed.memories[0].revision, 1);

    let version_id = store
        .connection
        .query_row(
            "SELECT version_id FROM memory_heads WHERE project_id = ?1",
            [project.0.as_str()],
            |row| row.get::<_, String>(0),
        )
        .expect("version hash");
    let mut version: MemoryVersion = store
        .get_typed_object(
            &ObjectId::from_stored(version_id.clone()).expect("stored hash"),
            "memory_version",
        )
        .expect("load version")
        .expect("version exists");
    version.project_key = Some("forged-key".into());
    let forged_version = CanonicalObject::freeze(&version).expect("freeze forged canonical bytes");
    store
        .connection
        .execute(
            "UPDATE objects SET canonical_json = ?1 WHERE object_id = ?2",
            params![forged_version.bytes(), version_id],
        )
        .expect("corrupt canonical key without changing its hash");
    let report = store.verify_all().expect("doctor canonical drift");
    assert!(
        report.invalid_objects.iter().any(|item| {
            item == &format!("memory_head:{memory_id}")
                || item == "project_memory_head:project-memory-integrity:forged-key"
        }),
        "{report:?}"
    );
}

#[test]
fn doctor_verifies_the_complete_head_projection() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let project = ProjectId("project-memory-complete-head".into());
    let session = SessionId("memory-complete-head-session".into());
    store
        .remember_project_memory(
            &project_memory_request(
                &project.0,
                &session.0,
                Some("complete-head"),
                "trusted body",
                1_700_000_000_000,
            ),
            &DevelopmentNoopRedactor,
        )
        .expect("remember fixture");
    let (version_id, memory_id, original_title) = store
        .connection
        .query_row(
            "SELECT version_id, memory_id, title FROM memory_heads WHERE project_id = ?1",
            [project.0.as_str()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .expect("version identity");

    store
        .connection
        .execute(
            "UPDATE memory_heads SET memory_id = '00000000-0000-7000-8000-000000000001'
             WHERE version_id = ?1",
            [version_id.as_str()],
        )
        .expect("corrupt projected memory id");
    let report = store.verify_all().expect("doctor memory_id drift");
    assert!(
        report
            .invalid_objects
            .iter()
            .any(|item| item == "memory_head:00000000-0000-7000-8000-000000000001"),
        "{report:?}"
    );
    store
        .connection
        .execute(
            "UPDATE memory_heads SET memory_id = ?1 WHERE version_id = ?2",
            params![memory_id, version_id],
        )
        .expect("restore projected memory id");

    store
        .connection
        .execute(
            "UPDATE memory_heads SET project_id = 'forged-project', scope_kind = 'task'
             WHERE version_id = ?1",
            [version_id.as_str()],
        )
        .expect("corrupt projected project scope");
    let report = store.verify_all().expect("doctor scope drift");
    assert!(
        report
            .invalid_objects
            .iter()
            .any(|item| item == &format!("memory_head:{memory_id}")),
        "{report:?}"
    );
    store
        .connection
        .execute(
            "UPDATE memory_heads SET project_id = ?1, scope_kind = 'project',
                    title = 'forged title', delivery = 'pinned'
             WHERE version_id = ?2",
            params![project.0, version_id],
        )
        .expect("corrupt projected metadata");
    let report = store.verify_all().expect("doctor metadata drift");
    assert!(
        report
            .invalid_objects
            .iter()
            .any(|item| item == &format!("memory_head:{memory_id}")),
        "{report:?}"
    );
    store
        .connection
        .execute(
            "UPDATE memory_heads SET title = ?1, delivery = 'on_demand'
             WHERE version_id = ?2",
            params![original_title, version_id],
        )
        .expect("restore projected metadata");
    let report = store.verify_all().expect("healthy after restore");
    assert!(report.is_healthy(), "{report:?}");
}

#[test]
fn doctor_and_repair_flag_missing_durable_memory_head() {
    let dir = tempfile::tempdir().expect("tempdir");
    let database = dir.path().join("engram.db");
    let mut store = SqliteStore::open(&database).expect("store");
    let project = ProjectId("project-memory-missing-head".into());
    let session = SessionId("memory-missing-head-session".into());
    let request = project_memory_request(
        &project.0,
        &session.0,
        Some("reserved-key"),
        "trusted body",
        1_700_000_000_000,
    );
    store
        .remember_project_memory(&request, &DevelopmentNoopRedactor)
        .expect("remember fixture");
    store
        .connection
        .execute(
            "DELETE FROM memory_heads WHERE project_id = ?1",
            [project.0.as_str()],
        )
        .expect("delete durable head fixture");
    let report = store.verify_all().expect("doctor missing head");
    assert!(
        report
            .invalid_objects
            .iter()
            .any(|item| item == "memory_head:missing:project-memory-missing-head:reserved-key"),
        "{report:?}"
    );
    drop(store);
    assert!(matches!(
        SqliteStore::repair_rebuildable_projections(&database),
        Err(StoreError::InvalidMemoryProjection(message))
            if message.contains("durable memory heads are invalid")
    ));
}

#[test]
fn project_memory_heads_queries_use_declared_indexes_without_memory_heads_scans() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let project = ProjectId("project-memory-plans".into());
    let session = SessionId("memory-plans-session".into());
    let extended_year_ts: chrono::DateTime<Utc> = "+10000-01-01T00:00:00.123456789Z"
        .parse()
        .expect("parse extended ISO-8601 timestamp");
    let mut request = project_memory_request(
        &project.0,
        &session.0,
        Some("plan-key"),
        "searchable projection content",
        1_700_000_000_000,
    );
    request.created_at = extended_year_ts;
    store
        .remember_project_memory(&request, &DevelopmentNoopRedactor)
        .expect("remember fixture");

    // Verify signed-year/nanosecond RFC3339 timestamps round-trip losslessly
    // across unfiltered list, FTS list, full read, and doctor.
    let listed = store
        .project_memories(&project, &session, &actor(&session.0), None, None)
        .expect("unfiltered listing round-trips extended-year timestamp");
    assert_eq!(listed.memories.len(), 1);
    assert_eq!(listed.memories[0].remembered_at, extended_year_ts);
    let searched = store
        .project_memories(
            &project,
            &session,
            &actor(&session.0),
            Some("searchable"),
            None,
        )
        .expect("FTS listing round-trips extended-year timestamp");
    assert_eq!(searched.memories.len(), 1);
    assert_eq!(searched.memories[0].remembered_at, extended_year_ts);
    let full = store
        .project_memory_full(&project, &session, &actor(&session.0), "plan-key", None)
        .expect("full read round-trips extended-year timestamp");
    assert_eq!(full.remembered_at, extended_year_ts);
    assert!(store.verify_all().expect("doctor").is_healthy());

    let explain = |sql: &str, bound: &[&dyn rusqlite::ToSql]| -> Vec<String> {
        store
            .connection
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .expect("prepare explain")
            .query_map(bound, |row| row.get::<_, String>(3))
            .expect("query explain")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect explain")
    };
    let assert_no_durable_memory_heads = |plan: &[String]| {
        assert!(
            !plan
                .iter()
                .any(|step| step.contains(" memory_heads") || step.starts_with("memory_heads")),
            "production project-memory query must not scan memory_heads: {plan:?}"
        );
    };

    let list_plan = explain(
        super::read::PROJECT_MEMORY_LIST_UNFILTERED_SQL,
        params![project.0.as_str(), 21_i64],
    );
    assert!(
        list_plan.iter().any(|step| {
            step.contains("SEARCH project_memory_heads USING INDEX project_memory_heads_active_key")
        }),
        "{list_plan:?}"
    );
    assert!(
        !list_plan
            .iter()
            .any(|step| step.contains("USE TEMP B-TREE")),
        "{list_plan:?}"
    );
    assert_no_durable_memory_heads(&list_plan);

    let after_plan = explain(
        super::read::PROJECT_MEMORY_LIST_UNFILTERED_AFTER_SQL,
        params![project.0.as_str(), "a", 21_i64],
    );
    assert!(
        after_plan.iter().any(|step| {
            step.contains(
                "SEARCH project_memory_heads USING INDEX project_memory_heads_active_key (project_id=? AND project_key>?)",
            )
        }),
        "{after_plan:?}"
    );
    assert!(
        !after_plan
            .iter()
            .any(|step| step.contains("USE TEMP B-TREE")),
        "{after_plan:?}"
    );
    assert_no_durable_memory_heads(&after_plan);

    let fts_plan = explain(
        super::read::PROJECT_MEMORY_LIST_FTS_SQL,
        params![
            project.0.as_str(),
            "\"searchable\"",
            "searchable",
            "searchable",
            21_i64
        ],
    );
    assert!(
        fts_plan.iter().any(|step| {
            step.contains("SEARCH head USING INDEX project_memory_heads_version (version_id=?)")
        }),
        "{fts_plan:?}"
    );
    assert_no_durable_memory_heads(&fts_plan);

    let key_plan = explain(
        super::read::PROJECT_MEMORY_HEAD_BY_KEY_SQL,
        params![project.0.as_str(), "plan-key"],
    );
    assert!(
        key_plan.iter().any(|step| {
            step.contains("SEARCH project_memory_heads USING INDEX")
                && step.contains("(project_id=? AND project_key=?)")
        }),
        "{key_plan:?}"
    );
    assert_no_durable_memory_heads(&key_plan);
}

#[test]
fn project_memory_state_drift_refuses_and_rebuilds_from_canonical_history() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let project = ProjectId("project-memory-state-drift".into());
    let session = SessionId("memory-state-drift-session".into());
    store
        .remember_project_memory(
            &project_memory_request(
                &project.0,
                &session.0,
                Some("retained"),
                "retained body",
                1_700_000_000_000,
            ),
            &DevelopmentNoopRedactor,
        )
        .expect("remember fixture");
    store
        .connection
        .execute(
            "DELETE FROM project_memory_state WHERE project_id = ?1",
            [project.0.as_str()],
        )
        .expect("delete advisory state fixture");
    assert!(matches!(
        store.project_memory_advertisement_candidate(&project, &session, None),
        Err(StoreError::InvalidMemoryProjection(message))
            if message.contains("state is missing")
    ));
    let before_versions = store
        .connection
        .query_row(
            "SELECT COUNT(*) FROM objects WHERE object_kind = 'memory_version'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .expect("count versions before refused mutation");
    assert!(matches!(
        store.remember_project_memory(
            &project_memory_request(
                &project.0,
                &session.0,
                Some("new-key"),
                "new body",
                1_700_000_001_000,
            ),
            &DevelopmentNoopRedactor,
        ),
        Err(StoreError::InvalidMemoryProjection(_))
    ));
    assert_eq!(
        store
            .connection
            .query_row(
                "SELECT COUNT(*) FROM objects WHERE object_kind = 'memory_version'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .expect("count versions after refused mutation"),
        before_versions
    );
    store
        .rebuild_memory_index()
        .expect("rebuild derived memory state");
    let repaired = store
        .project_memory_advertisement_candidate(&project, &session, None)
        .expect("read rebuilt advisory state");
    assert_eq!(repaired.count, 1);
    assert!(repaired.changed);
}

#[test]
fn project_memory_related_reads_share_one_snapshot_across_connections() {
    let directory = crate::test_support::temp_home().expect("temporary directory");
    let database = directory.path().join("engram.sqlite3");
    let mut reader = SqliteStore::open(&database).expect("reader");
    let mut writer = SqliteStore::open(&database).expect("writer");
    let project = ProjectId("project-memory-snapshot".into());
    let session = SessionId("memory-snapshot-session".into());
    reader
        .remember_project_memory(
            &project_memory_request(
                &project.0,
                &session.0,
                Some("first"),
                "first body",
                1_700_000_000_000,
            ),
            &DevelopmentNoopRedactor,
        )
        .expect("remember first fixture");

    let transaction = reader
        .connection
        .unchecked_transaction()
        .expect("read transaction");
    let before_rows = project_memory_rows_on(&transaction, &project, None, None, 20)
        .expect("rows before concurrent write");
    let before_state =
        project_memory_state_on(&transaction, &project).expect("state before concurrent write");
    writer
        .remember_project_memory(
            &project_memory_request(
                &project.0,
                &session.0,
                Some("second"),
                "second body",
                1_700_000_001_000,
            ),
            &DevelopmentNoopRedactor,
        )
        .expect("concurrent writer commits");
    assert_eq!(
        project_memory_state_on(&transaction, &project).expect("snapshot state"),
        before_state
    );
    assert_eq!(before_state.0, before_rows.0.len());
    transaction.commit().expect("finish read snapshot");
    assert_eq!(
        reader
            .project_memories(&project, &session, &actor(&session.0), None, None)
            .expect("fresh snapshot")
            .memories
            .len(),
        2
    );
}

#[test]
fn concurrent_project_memory_create_has_one_typed_winner() {
    let directory = crate::test_support::temp_home().expect("temporary directory");
    let database = directory.path().join("engram.sqlite3");
    SqliteStore::open(&database).expect("initialize store");
    let barrier = Arc::new(Barrier::new(3));
    let spawn = |session: &'static str, body: &'static str| {
        let database = database.clone();
        let barrier = Arc::clone(&barrier);
        std::thread::spawn(move || {
            let mut store = SqliteStore::open(&database).expect("contending store");
            let request = project_memory_request(
                "project-memory-create-race",
                session,
                Some("shared-key"),
                body,
                1_700_000_000_000,
            );
            barrier.wait();
            store.remember_project_memory(&request, &DevelopmentNoopRedactor)
        })
    };
    let first = spawn("memory-race-first", "first contender");
    let second = spawn("memory-race-second", "second contender");
    barrier.wait();
    let results = [
        first.join().expect("first contender joins"),
        second.join().expect("second contender joins"),
    ];
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|result| {
                matches!(result, Err(StoreError::ProjectMemoryExists(key)) if key == "shared-key")
            })
            .count(),
        1
    );
}

#[test]
fn project_memory_unique_index_collision_fails_closed_as_a_typed_refusal() {
    let mut store = SqliteStore::open_in_memory().expect("project memory unique-index fixture");
    let key = "shared-key";
    let first_request = project_memory_request(
        "project-memory-unique-index",
        "memory-first",
        Some(key),
        "first body",
        1_700_000_000_000,
    );
    let second_request = project_memory_request(
        "project-memory-unique-index",
        "memory-second",
        Some(key),
        "second body",
        1_700_000_001_000,
    );
    let first = prepare_project_memory(&first_request, key, None, None, false)
        .expect("prepare first memory");
    let second = prepare_project_memory(&second_request, key, None, None, false)
        .expect("prepare second memory");
    let transaction = store
        .connection
        .transaction()
        .expect("project memory unique-index transaction");
    SqliteStore::insert_object(&transaction, "memory_version", &first.version_object)
        .expect("reserve the project-memory key");

    assert!(matches!(
        SqliteStore::insert_project_memory_version_object(
            &transaction,
            &second.version_object,
            &first_request.project_id,
            key,
        ),
        Err(StoreError::InvalidMemoryProjection(detail))
            if detail == "project memory uniqueness was violated without a canonical key binding"
    ));
}

fn forget_request(
    project: &str,
    session: &str,
    key: &str,
    at_ms: i64,
) -> ForgetProjectMemoryRequest {
    ForgetProjectMemoryRequest {
        project_id: ProjectId(project.into()),
        session_id: SessionId(session.into()),
        key: key.into(),
        actor: actor(session),
        created_at: Utc.timestamp_millis_opt(at_ms).unwrap(),
    }
}

fn seed_project_memory(store: &mut SqliteStore, project: &str, session: &str, key: &str) {
    store
        .remember_project_memory(
            &project_memory_request(
                project,
                session,
                Some(key),
                "admission seed body",
                1_700_000_000_000,
            ),
            &DevelopmentNoopRedactor,
        )
        .expect("seed memory");
}

fn refuse_forget_before_effects(live: &SessionId) {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let project = "project-memory-admit";
    let key = "admit-seed";
    seed_project_memory(&mut store, project, "seed-session", key);
    let before = crate::storage::test_database_shape_snapshot(&store.connection).expect("before");
    let error = store
        .forget_project_memory(
            &forget_request(project, &live.0, key, 1_700_000_010_000),
            &DevelopmentNoopRedactor,
        )
        .expect_err("oversized forget identity");
    assert_oversized_session_refusal(&error, live);
    assert_eq!(
        crate::storage::test_database_shape_snapshot(&store.connection).expect("after"),
        before,
        "oversized forget must not write a tombstone or other table rows"
    );
    store
        .project_memory_full(
            &ProjectId(project.into()),
            &SessionId("seed-session".into()),
            &actor("seed-session"),
            key,
            None,
        )
        .expect("seed memory stays live");
}

fn refuse_remember_before_effects(live: &SessionId) {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let before = crate::storage::test_database_shape_snapshot(&store.connection).expect("before");
    let error = store
        .remember_project_memory(
            &project_memory_request(
                "project-memory-admit",
                &live.0,
                Some("should-not-write"),
                "must not persist",
                1_700_000_000_000,
            ),
            &DevelopmentNoopRedactor,
        )
        .expect_err("oversized remember identity");
    assert_oversized_session_refusal(&error, live);
    assert_eq!(
        crate::storage::test_database_shape_snapshot(&store.connection).expect("after"),
        before,
        "oversized remember must not persist a project memory"
    );
}

fn refuse_full_before_effects(live: &SessionId) {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let project = "project-memory-admit";
    let key = "admit-seed";
    seed_project_memory(&mut store, project, "seed-session", key);
    let before = crate::storage::test_database_shape_snapshot(&store.connection).expect("before");
    let error = store
        .project_memory_full(&ProjectId(project.into()), live, &actor(&live.0), key, None)
        .expect_err("oversized full identity");
    assert_oversized_session_refusal(&error, live);
    assert_eq!(
        crate::storage::test_database_shape_snapshot(&store.connection).expect("after"),
        before,
        "oversized full must not open a snapshot that mutates tables"
    );
}

fn refuse_list_before_effects(live: &SessionId) {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let project = "project-memory-admit";
    seed_project_memory(&mut store, project, "seed-session", "admit-seed");
    let before = crate::storage::test_database_shape_snapshot(&store.connection).expect("before");
    let error = store
        .project_memories(
            &ProjectId(project.into()),
            live,
            &actor(&live.0),
            None,
            None,
        )
        .expect_err("oversized list identity");
    assert_oversized_session_refusal(&error, live);
    assert_eq!(
        crate::storage::test_database_shape_snapshot(&store.connection).expect("after"),
        before,
        "oversized list must not mutate tables"
    );
}

fn latest_assertion(store: &SqliteStore) -> crate::domain::MemoryAssertionEvent {
    let bytes: Vec<u8> = store
        .connection
        .query_row(
            "SELECT canonical_json FROM objects
             WHERE object_kind = 'memory_assertion_event'
             ORDER BY rowid DESC
             LIMIT 1",
            [],
            |row| row.get(0),
        )
        .expect("latest assertion");
    serde_json::from_slice(&bytes).expect("decode assertion")
}

fn preserve_exact_session(session: &str) {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let project = "project-memory-admit-64";
    let key = "exact-session";
    store
        .remember_project_memory(
            &project_memory_request(
                project,
                session,
                Some(key),
                "exact admitted session body",
                1_700_000_000_000,
            ),
            &DevelopmentNoopRedactor,
        )
        .expect("admitted remember");
    let remembered = store
        .project_memory_full(
            &ProjectId(project.into()),
            &SessionId(session.into()),
            &actor(session),
            key,
            None,
        )
        .expect("full after remember");
    assert_eq!(
        remembered.session_id.as_ref().map(|id| id.0.as_str()),
        Some(session)
    );
    store
        .forget_project_memory(
            &forget_request(project, session, key, 1_700_000_010_000),
            &DevelopmentNoopRedactor,
        )
        .expect("admitted forget");
    let forgotten = latest_assertion(&store);
    assert_eq!(forgotten.status, MemoryStatus::Tombstoned);
    assert_eq!(
        forgotten.actor.session_id.as_ref().map(|id| id.0.as_str()),
        Some(session)
    );
}

#[test]
fn forget_project_memory_refuses_an_ascii65_session_before_effects() {
    refuse_forget_before_effects(&ascii65_session());
}

#[test]
fn forget_project_memory_refuses_a_utf8_oversized_session_before_effects() {
    refuse_forget_before_effects(&utf8_oversized_session());
}

#[test]
fn remember_project_memory_refuses_an_ascii65_session_before_effects() {
    refuse_remember_before_effects(&ascii65_session());
}

#[test]
fn remember_project_memory_refuses_a_utf8_oversized_session_before_effects() {
    refuse_remember_before_effects(&utf8_oversized_session());
}

#[test]
fn project_memory_full_refuses_an_ascii65_session_before_effects() {
    refuse_full_before_effects(&ascii65_session());
}

#[test]
fn project_memory_full_refuses_a_utf8_oversized_session_before_effects() {
    refuse_full_before_effects(&utf8_oversized_session());
}

#[test]
fn project_memories_refuses_an_ascii65_session_before_effects() {
    refuse_list_before_effects(&ascii65_session());
}

#[test]
fn project_memories_refuses_a_utf8_oversized_session_before_effects() {
    refuse_list_before_effects(&utf8_oversized_session());
}

#[test]
fn project_memory_preserves_an_exact_64_byte_ascii_session() {
    preserve_exact_session(&exact_64_ascii_session());
}

#[test]
fn project_memory_preserves_an_exact_64_byte_utf8_session() {
    preserve_exact_session(&exact_64_utf8_session());
}

fn refuse_remember_actor_only_before_effects(live: &SessionId) {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let before = crate::storage::test_database_shape_snapshot(&store.connection).expect("before");
    let mut request = project_memory_request(
        "project-memory-admit",
        "short-caller",
        Some("should-not-write"),
        "must not persist",
        1_700_000_000_000,
    );
    request.actor = actor(&live.0);
    let error = store
        .remember_project_memory(&request, &DevelopmentNoopRedactor)
        .expect_err("oversized actor session");
    assert_oversized_session_refusal(&error, live);
    assert_eq!(
        crate::storage::test_database_shape_snapshot(&store.connection).expect("after"),
        before
    );
}

fn refuse_advertisement_ack_before_effects(live: &SessionId) {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let project = "project-memory-admit";
    seed_project_memory(&mut store, project, "seed-session", "admit-seed");
    let before = crate::storage::test_database_shape_snapshot(&store.connection).expect("before");
    let error = store
        .acknowledge_project_memory_advertisement(
            &ProjectId(project.into()),
            live,
            &ProjectMemoryAdvertisement {
                count: 1,
                changed: true,
                generation_unlisted: false,
                changes: None,
                change_position: 1,
            },
        )
        .expect_err("oversized advertisement session");
    assert_oversized_session_refusal(&error, live);
    assert_eq!(
        crate::storage::test_database_shape_snapshot(&store.connection).expect("after"),
        before
    );
}

fn insert_historical_project_memory(store: &mut SqliteStore, session: &str, key: &str) {
    let request = project_memory_request(
        "project-memory-historical",
        session,
        Some(key),
        "historical oversized actor body",
        1_700_000_000_000,
    );
    let prepared =
        prepare_project_memory(&request, key, None, None, false).expect("prepare historical");
    let transaction = store.connection.transaction().expect("historical tx");
    project_memory_state_on(&transaction, &request.project_id).expect("state");
    SqliteStore::insert_project_memory_version_object(
        &transaction,
        &prepared.version_object,
        &request.project_id,
        key,
    )
    .expect("insert version");
    SqliteStore::insert_object(
        &transaction,
        "memory_assertion_event",
        &prepared.assertion_object,
    )
    .expect("insert assertion");
    SqliteStore::apply_memory_projection(
        &transaction,
        prepared.version_object.key(),
        prepared.assertion_object.key(),
        &prepared.version,
        &prepared.assertion,
        MemoryProjectionMode::Live,
    )
    .expect("project historical memory");
    advance_project_memory_state_on(&transaction, &request.project_id, 1).expect("advance");
    transaction.commit().expect("commit historical");
}

#[test]
fn remember_project_memory_refuses_an_ascii65_actor_session_with_a_short_caller() {
    refuse_remember_actor_only_before_effects(&ascii65_session());
}

#[test]
fn remember_project_memory_refuses_a_utf8_oversized_actor_session_with_a_short_caller() {
    refuse_remember_actor_only_before_effects(&utf8_oversized_session());
}

#[test]
fn project_memory_advertisement_refuses_an_ascii65_session_before_effects() {
    refuse_advertisement_ack_before_effects(&ascii65_session());
}

#[test]
fn project_memory_advertisement_refuses_a_utf8_oversized_session_before_effects() {
    refuse_advertisement_ack_before_effects(&utf8_oversized_session());
}

#[test]
fn project_memory_advertisement_preserves_an_exact_64_byte_session() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let project = ProjectId("project-memory-admit-64".into());
    let session = exact_64_ascii_session();
    seed_project_memory(&mut store, &project.0, "seed-session", "admit-seed");
    store
        .acknowledge_project_memory_advertisement(
            &project,
            &SessionId(session.clone()),
            &ProjectMemoryAdvertisement {
                count: 1,
                changed: true,
                generation_unlisted: false,
                changes: None,
                change_position: 1,
            },
        )
        .expect("admitted advertisement");
    let stored: String = store
        .connection
        .query_row(
            "SELECT session_id FROM project_memory_advertisements WHERE project_id = ?1",
            [project.0.as_str()],
            |row| row.get(0),
        )
        .expect("stored advertisement session");
    assert_eq!(stored, session);
}

#[test]
fn short_caller_reads_and_restores_a_historical_oversized_project_memory_actor_without_rewrite() {
    let historical = ascii65_session();
    let mut source = SqliteStore::open_in_memory().expect("source");
    insert_historical_project_memory(&mut source, &historical.0, "historical-key");
    let reader = actor("short-reader");
    let reader_session = SessionId("short-reader".into());
    let project = ProjectId("project-memory-historical".into());
    let read = source
        .project_memory_full(&project, &reader_session, &reader, "historical-key", None)
        .expect("short caller reads historical memory");
    assert_eq!(
        read.session_id.as_ref().map(|id| id.0.as_str()),
        Some(historical.0.as_str())
    );
    source
        .create_work(
            &CreateWorkRequest {
                acceptance_bindings: Vec::new(),
                evaluation_mode: None,
                external_ref: None,
                notes: Vec::new(),
                project_id: project.clone(),
                parent_id: None,
                child_requirement: crate::ChildRequirement::Required,
                title: "Historical restore root".into(),
                outcome: "restore keeps stored actor session".into(),
                acceptance: vec!["historical session is unchanged".into()],
                kind: crate::WorkItemKind::Task,
                priority: 1,
                labels: Vec::new(),
                assigned_to: None,
                deferred_until: None,
                origin: crate::WorkOrigin::Local,
                source_snapshot_id: None,
                actor: actor("planner-session"),
                idempotency_key: "historical-restore-root".into(),
                created_at: Utc.timestamp_millis_opt(1_700_000_000_100).unwrap(),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("create root");
    let saved = source
        .save_work_graph_snapshot(
            &project,
            &actor("saver"),
            None,
            crate::WorkGraphSnapshotDestinationKind::Stdout,
            Utc.timestamp_millis_opt(1_700_000_000_200).unwrap(),
            &DevelopmentNoopRedactor,
        )
        .expect("save");
    let bytes = serde_json::to_vec_pretty(&saved.document).expect("snapshot bytes");
    let mut destination = SqliteStore::open_in_memory().expect("destination");
    destination
        .load_work_graph_snapshot(
            &project,
            &actor("loader"),
            &bytes,
            false,
            Utc.timestamp_millis_opt(1_700_000_000_300).unwrap(),
            &DevelopmentNoopRedactor,
        )
        .expect("load");
    let restored = destination
        .project_memory_full(&project, &reader_session, &reader, "historical-key", None)
        .expect("short caller reads restored historical memory");
    assert_eq!(
        restored.session_id.as_ref().map(|id| id.0.as_str()),
        Some(historical.0.as_str())
    );
    let stored: Vec<u8> = destination
        .connection
        .query_row(
            "SELECT canonical_json FROM objects
             WHERE object_kind = 'memory_version'
             ORDER BY rowid DESC
             LIMIT 1",
            [],
            |row| row.get(0),
        )
        .expect("restored version bytes");
    let version: crate::MemoryVersion = serde_json::from_slice(&stored).expect("decode version");
    assert_eq!(
        version.actor.session_id.as_ref().map(|id| id.0.as_str()),
        Some(historical.0.as_str())
    );
}

// A memory write still waiting for the write lock at ten seconds says so once
// on stderr and goes on: the warning neither ends the wait nor changes the
// stored memory.
#[test]
fn a_memory_write_still_waiting_after_ten_seconds_warns_once_and_still_stores() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let clock = std::rc::Rc::new(crate::operation_time::test_clock::Probe::install());
    let waiting = std::rc::Rc::clone(&clock);
    let request = project_memory_request(
        "project-memory-slow-writer",
        "memory-session",
        Some("slow-writer"),
        "stored after a slow wait",
        1_700_000_000_000,
    );
    let past_warning = crate::operation_time::WARN_AFTER + std::time::Duration::from_secs(1);
    let created = crate::storage::with_writer_admission_test_policy(
        None,
        move || waiting.advance(past_warning),
        || {
            store
                .remember_project_memory(&request, &DevelopmentNoopRedactor)
                .expect("remember")
        },
    );
    assert_eq!(created.key, "slow-writer");
    assert!(!created.duplicate);
    let warned: Vec<_> = clock
        .events()
        .into_iter()
        .map(|(operation, _, elapsed)| (operation, elapsed))
        .collect();
    assert_eq!(
        warned,
        [(
            "project memory write admission",
            crate::operation_time::WARN_AFTER
        )]
    );
}
