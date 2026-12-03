//! Authorization and audit for scoped calls (DESIGN.md Plan F t-002).
//!
//! The coverage test is the guarantee: under a deny-all authorizer, every
//! operation a `ScopedRepo` (or its reminder store) offers must fail, change
//! nothing, and leave a `Denied` record. The operations are read from
//! `src/scoped.rs` itself, so a new public method that isn't in the table
//! fails the test until it's added.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use agentstategraph::{
    Action, AllowAll, AuditError, AuditEvent, AuditOutcome, AuditSink, Authorizer, CallContext,
    CommitOptions, CreateSessionParams, Decision, DenyAll, GuardedRepository, MemoryAuditSink,
    RepoError, Repository, RetentionPolicy, ScopedRepo, SpecHandle, Target,
};
use agentstategraph_core::{
    AuthScope, DelegationLink, EpochScope, Intent, IntentCategory, Namespace, ObjectId,
    QueryFilters, SessionStatus,
};
use agentstategraph_reminders::{CreateReminder, ReminderFilter, ReminderStore};
use agentstategraph_storage::{MemoryStorage, Storage};
use chrono::Utc;
use serde_json::json;

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

/// A store with something in it, a plain repository onto it to look at it
/// from below, and a guarded repository over the same storage.
struct Fixture {
    plain: Repository,
    guarded: GuardedRepository,
    sink: Arc<MemoryAuditSink>,
    head: ObjectId,
}

fn fixture(authorizer: Arc<dyn Authorizer>) -> Fixture {
    let storage: Arc<dyn Storage + Send + Sync> = Arc::new(MemoryStorage::new());
    let plain = Repository::from_shared(Arc::clone(&storage));
    plain.init().unwrap();
    let opts = |d: &str| CommitOptions::new("seed", IntentCategory::Refine, d);
    plain
        .set_json("main", "/open", &json!("hello"), opts("open"))
        .unwrap();
    plain
        .set_json("main", "/vault/key", &json!("s3cret"), opts("vault"))
        .unwrap();
    plain.branch("feature", "main").unwrap();
    let head = plain.head("main").unwrap();
    let sink = Arc::new(MemoryAuditSink::new());
    let guarded = Repository::from_shared(storage)
        .guarded(authorizer)
        .with_audit_sink(Arc::clone(&sink) as Arc<dyn AuditSink>);
    Fixture {
        plain,
        guarded,
        sink,
        head,
    }
}

fn caller() -> CallContext {
    CallContext::new("agent/a")
        .with_principal("human/alice")
        .with_delegation(vec![DelegationLink {
            from: "human/alice".into(),
            to: "agent/a".into(),
            scope: AuthScope::Wildcard,
            granted_at: Utc::now(),
            expires: None,
        }])
        .with_request_id("req-1")
}

fn opts(d: &str) -> CommitOptions {
    CommitOptions::new("agent/a", IntentCategory::Refine, d)
}

/// What a plain look at the store sees, to show a refused call changed
/// nothing.
fn snapshot(repo: &Repository) -> serde_json::Value {
    json!({
        "head": repo.head("main").unwrap().to_string(),
        "branches": repo.list_branches(None).unwrap().len(),
        "namespaces": repo.list_namespaces().unwrap().len(),
        "epochs": repo.list_all_epochs().unwrap().len(),
        "taints": repo.list_taints(None, None, true).unwrap().len(),
        "sessions": repo.sessions().count().unwrap(),
        "reminders": ReminderStore::list(repo, &ReminderFilter::default()).unwrap().len(),
        "tree": repo.get_json("main", "/").unwrap(),
    })
}

type Op = Box<dyn Fn(&ScopedRepo, ObjectId) -> Result<(), String>>;

/// One call of every operation, with arguments it would accept.
fn every_operation() -> Vec<(&'static str, Op)> {
    fn op<T>(f: impl Fn(&ScopedRepo, ObjectId) -> Result<T, RepoError> + 'static) -> Op {
        Box::new(move |s, head| f(s, head).map(|_| ()).map_err(|e| e.code().to_string()))
    }
    fn reminder<T>(
        f: impl Fn(&dyn ReminderStore) -> Result<T, agentstategraph_reminders::ReminderError> + 'static,
    ) -> Op {
        Box::new(move |s, _| {
            let store = s.reminders();
            f(&store).map(|_| ()).map_err(|e| e.to_string())
        })
    }
    let spec = SpecHandle::from_id(1);
    let a_reminder = || CreateReminder::new("t", "i", Utc::now(), "agent/a").into_reminder();
    let taint = || {
        serde_json::from_value(json!({
            "name": "t", "effect": "block", "reason": "r", "agent_id": "x",
        }))
        .unwrap()
    };
    let untaint = || serde_json::from_value(json!({"reason": "r", "agent_id": "x"})).unwrap();
    let quarantine = || {
        serde_json::from_value(json!({
            "name": "q", "reason": "r", "authorized_agents": [], "agent_id": "x",
        }))
        .unwrap()
    };
    let watch =
        || serde_json::from_value(json!({"name": "w", "reason": "r", "agent_id": "x"})).unwrap();
    let unwatch = || serde_json::from_value(json!({"agent_id": "x"})).unwrap();
    let policy = || RetentionPolicy {
        keep_recent: 1,
        checkpoint_every: 0,
        keep_milestones: false,
    };
    let intent = Intent::new(IntentCategory::Refine, "read");

    vec![
        ("init", op(|s, _| s.init())),
        ("get", op(|s, _| s.get("main", "/open"))),
        ("get_json", op(|s, _| s.get_json("main", "/open"))),
        (
            "get_json_many",
            op(|s, _| s.get_json_many("main", &["/open"])),
        ),
        (
            "get_json_capped",
            op(|s, _| s.get_json_capped("main", "/", 2)),
        ),
        ("get_with_intent", {
            let intent = intent.clone();
            op(move |s, _| s.get_with_intent("main", "/open", &intent))
        }),
        ("get_json_with_intent", {
            let intent = intent.clone();
            op(move |s, _| s.get_json_with_intent("main", "/open", &intent))
        }),
        ("list_paths", op(|s, _| s.list_paths("main", "/", None))),
        ("get_tree", op(|s, _| s.get_tree("main", "/"))),
        (
            "search_values",
            op(|s, _| s.search_values("main", "hello", None)),
        ),
        (
            "set",
            op(|s, _| {
                s.set(
                    "main",
                    "/x",
                    &agentstategraph_core::Object::empty_map(),
                    opts("x"),
                )
            }),
        ),
        (
            "set_json",
            op(|s, _| s.set_json("main", "/x", &json!(1), opts("x"))),
        ),
        (
            "set_json_cas",
            op(|s, head| s.set_json_cas("main", head, "/x", &json!(1), opts("x"))),
        ),
        ("delete", op(|s, _| s.delete("main", "/open", opts("x")))),
        ("head", op(|s, _| s.head("main"))),
        ("list_branches", op(|s, _| s.list_branches(None))),
        ("branch", op(|s, _| s.branch("other", "main"))),
        ("delete_branch", op(|s, _| s.delete_branch("feature"))),
        (
            "delete_branch_if",
            op(|s, head| s.delete_branch_if("feature", head)),
        ),
        ("merge", op(|s, _| s.merge("feature", "main", opts("m")))),
        (
            "merge_checked",
            op(|s, _| s.merge_checked("feature", "main", opts("m"), true)),
        ),
        (
            "merge_unrelated",
            op(|s, _| s.merge_unrelated("feature", "main", opts("m"))),
        ),
        ("merge_base", op(|s, _| s.merge_base("feature", "main"))),
        (
            "get_json_at_merge_base",
            op(|s, _| s.get_json_at_merge_base("feature", "main", "/open")),
        ),
        (
            "preview_merge",
            op(|s, _| s.preview_merge("feature", "main")),
        ),
        ("diff", op(|s, _| s.diff("feature", "main"))),
        ("speculate", op(|s, _| s.speculate("main", None))),
        ("spec_get", op(move |s, _| s.spec_get(spec, "/open"))),
        (
            "spec_set",
            op(move |s, _| s.spec_set(spec, "/x", &agentstategraph_core::Object::empty_map())),
        ),
        (
            "spec_set_json",
            op(move |s, _| s.spec_set_json(spec, "/x", &json!(1))),
        ),
        ("spec_delete", op(move |s, _| s.spec_delete(spec, "/open"))),
        (
            "compare_speculations",
            op(move |s, _| s.compare_speculations(&[spec])),
        ),
        (
            "commit_speculation",
            op(move |s, _| s.commit_speculation(spec, opts("c"))),
        ),
        (
            "commit_speculation_cas",
            op(move |s, head| s.commit_speculation_cas(spec, head, opts("c"))),
        ),
        (
            "discard_speculation",
            op(move |s, _| s.discard_speculation(spec)),
        ),
        ("list_speculations", op(|s, _| s.list_speculations())),
        ("log", op(|s, _| s.log("main", 10))),
        ("log_dag", op(|s, _| s.log_dag("main", 10))),
        ("get_commit", op(|s, head| s.get_commit(&head))),
        ("commit_trace", op(|s, head| s.commit_trace(&head))),
        (
            "query_commits",
            op(|s, _| s.query_commits("main", &QueryFilters::default(), 10)),
        ),
        (
            "query_commits_paged",
            op(|s, _| s.query_commits_paged("main", &QueryFilters::default(), 10, 0)),
        ),
        ("blame", op(|s, _| s.blame("main", "/open"))),
        (
            "blame_with_trace",
            op(|s, _| s.blame_with_trace("main", "/open")),
        ),
        ("commit_graph", op(|s, _| s.commit_graph("main", 5))),
        ("intent_tree", op(|s, _| s.intent_tree("main", None))),
        ("create_epoch", op(|s, _| s.create_epoch("e", "e", vec![]))),
        (
            "create_epoch_scoped",
            op(|s, _| s.create_epoch_scoped("e", "e", vec![], EpochScope::All)),
        ),
        ("seal_epoch", op(|s, _| s.seal_epoch("e", "done"))),
        ("archive_epoch", op(|s, _| s.archive_epoch("e"))),
        ("list_epochs", op(|s, _| s.list_epochs())),
        ("get_epoch", op(|s, _| s.get_epoch("e"))),
        ("export_epoch", op(|s, _| s.export_epoch("e"))),
        ("taint", op(move |s, _| s.taint("main", "/open", taint()))),
        (
            "untaint",
            op(move |s, _| s.untaint("main", "/open", "t", untaint())),
        ),
        (
            "quarantine",
            op(move |s, _| s.quarantine("main", "/open", quarantine())),
        ),
        (
            "unquarantine",
            op(move |s, _| s.unquarantine("main", "/open", "q", untaint())),
        ),
        (
            "watch_path",
            op(move |s, _| s.watch_path("main", "/open", watch())),
        ),
        (
            "unwatch",
            op(move |s, _| s.unwatch("main", "/open", "w", unwatch())),
        ),
        ("get_taint", op(|s, _| s.get_taint("t"))),
        ("list_taints", op(|s, _| s.list_taints(None, None, true))),
        ("check_taint", op(|s, _| s.check_taint("/open", 1.0))),
        (
            "create_session",
            op(|s, _| s.create_session("main", CreateSessionParams::default())),
        ),
        ("get_session", op(|s, _| s.get_session("s"))),
        (
            "end_session",
            op(|s, _| s.end_session("s", SessionStatus::Completed)),
        ),
        ("create_namespace", op(|s, _| s.create_namespace("other"))),
        ("list_namespaces", op(|s, _| s.list_namespaces())),
        ("delete_namespace", op(|s, _| s.delete_namespace("other"))),
        ("stats", op(|s, _| s.stats("main"))),
        ("extract_history", op(|s, _| s.extract_history(100))),
        (
            "history_report",
            op(|s, _| s.history_report("day", 5, false, false)),
        ),
        ("gc_dry_run", op(|s, _| s.gc_dry_run())),
        (
            "gc_sweep",
            op(move |s, _| s.gc_sweep(policy(), true, false)),
        ),
        ("gc_vacuum", op(|s, _| s.gc_vacuum())),
        ("reminders.save", reminder(move |r| r.save(&a_reminder()))),
        ("reminders.get", reminder(|r| r.get("r"))),
        (
            "reminders.update",
            reminder(move |r| r.update(&a_reminder())),
        ),
        (
            "reminders.update_if_unchanged",
            reminder(move |r| {
                let x = a_reminder();
                r.update_if_unchanged(&x, &x)
            }),
        ),
        ("reminders.delete", reminder(|r| r.delete("r"))),
        (
            "reminders.list",
            reminder(|r| r.list(&ReminderFilter::default())),
        ),
    ]
}

/// The operations `src/scoped.rs` offers: `ScopedRepo`'s public methods,
/// less its accessors, and the reminder store's trait methods.
fn operations_in_source() -> BTreeSet<String> {
    const NOT_OPERATIONS: &[&str] = &[
        "context",
        "namespace",
        "session",
        "epoch",
        "commit_options",
        // Builds the reminder store; its methods are the operations.
        "reminders",
    ];
    let source = include_str!("../src/scoped.rs");
    let (repo_part, reminder_part) = source
        .split_once("impl ReminderStore for ScopedReminders {")
        .expect("scoped.rs implements ReminderStore for ScopedReminders");
    let names = |text: &str, marker: &str| -> Vec<String> {
        text.match_indices(marker)
            .map(|(at, _)| {
                text[at + marker.len()..]
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect()
            })
            .collect()
    };
    let mut ops: BTreeSet<String> = names(repo_part, "    pub fn ")
        .into_iter()
        .filter(|n| !NOT_OPERATIONS.contains(&n.as_str()))
        .collect();
    ops.extend(
        names(reminder_part, "    fn ")
            .into_iter()
            .map(|n| format!("reminders.{n}")),
    );
    ops
}

// ---------------------------------------------------------------------------
// The coverage test
// ---------------------------------------------------------------------------

#[test]
fn deny_all_refuses_every_operation() {
    let f = fixture(Arc::new(DenyAll));
    let before = snapshot(&f.plain);
    let scoped = f.guarded.scoped(caller()).unwrap();
    let table = every_operation();

    let listed: BTreeSet<String> = table.iter().map(|(n, _)| n.to_string()).collect();
    let offered = operations_in_source();
    let unlisted: Vec<_> = offered.difference(&listed).collect();
    let stale: Vec<_> = listed.difference(&offered).collect();
    assert!(
        unlisted.is_empty(),
        "operations in src/scoped.rs missing from this test's table, so their check is unproven: {unlisted:?}"
    );
    assert!(
        stale.is_empty(),
        "table entries for operations that no longer exist: {stale:?}"
    );

    for (name, call) in &table {
        f.sink.drain();
        let result = call(&scoped, f.head);
        let error = result
            .err()
            .unwrap_or_else(|| panic!("{name} ran under DenyAll"));
        assert!(
            error.contains("denied"),
            "{name} failed for another reason first: {error}"
        );
        let events = f.sink.drain();
        assert_eq!(events.len(), 1, "{name}: one record, got {events:?}");
        assert_eq!(events[0].operation, *name);
        assert!(
            matches!(events[0].outcome, AuditOutcome::Denied { .. }),
            "{name}: {:?}",
            events[0].outcome
        );
        assert_eq!(events[0].context.request_id.as_deref(), Some("req-1"));
    }
    assert_eq!(
        snapshot(&f.plain),
        before,
        "a refused call changed the store"
    );
}

// ---------------------------------------------------------------------------
// What gets recorded
// ---------------------------------------------------------------------------

/// Allows everything, keeping what it was asked.
#[derive(Default)]
struct Recording {
    asked: Mutex<Vec<(Action, Target)>>,
}

impl Authorizer for Recording {
    fn check(&self, _: &CallContext, action: Action, target: &Target) -> Decision {
        self.asked.lock().unwrap().push((action, target.clone()));
        Decision::Allow
    }
}

fn outcomes(events: &[AuditEvent]) -> Vec<(&'static str, AuditOutcome)> {
    events
        .iter()
        .map(|e| (e.operation, e.outcome.clone()))
        .collect()
}

#[test]
fn every_decision_and_change_is_recorded() {
    let authorizer = Arc::new(Recording::default());
    let f = fixture(Arc::clone(&authorizer) as Arc<dyn Authorizer>);
    let scoped = f.guarded.scoped(caller()).unwrap();

    // A write: allowed before it runs, then its commit.
    let id = scoped
        .set_json("main", "/open", &json!("hi"), opts("greet"))
        .unwrap();
    // A read: one record.
    scoped.get_json("main", "/open").unwrap();
    // A write that fails: allowed, then failed with its code.
    scoped
        .set_json("nowhere", "/x", &json!(1), opts("x"))
        .unwrap_err();
    assert_eq!(
        outcomes(&f.sink.drain()),
        vec![
            ("set_json", AuditOutcome::Allowed),
            ("set_json", AuditOutcome::Succeeded { commit: Some(id) }),
            ("get_json", AuditOutcome::Allowed),
            ("set_json", AuditOutcome::Allowed),
            (
                "set_json",
                AuditOutcome::Failed {
                    code: "branch_not_found"
                }
            ),
        ]
    );

    // The authorizer saw the action and its target.
    let asked = authorizer.asked.lock().unwrap();
    let (action, target) = &asked[0];
    assert_eq!(*action, Action::Write);
    assert_eq!(target.namespace, Namespace::default_ns());
    assert_eq!(target.ref_name.as_deref(), Some("main"));
    assert_eq!(target.path.as_deref(), Some("/open"));
    assert_eq!(asked[1].0, Action::Read);
}

/// Fails every record.
struct Broken;

impl AuditSink for Broken {
    fn record(&self, _: &AuditEvent) -> Result<(), AuditError> {
        Err(AuditError("the audit log is unreachable".into()))
    }
}

#[test]
fn no_audit_no_operation_unless_best_effort() {
    let storage: Arc<dyn Storage + Send + Sync> = Arc::new(MemoryStorage::new());
    let plain = Repository::from_shared(Arc::clone(&storage));
    plain.init().unwrap();
    let before = plain.head("main").unwrap();

    let required = Repository::from_shared(Arc::clone(&storage))
        .guarded(Arc::new(AllowAll))
        .with_audit_sink(Arc::new(Broken));
    let scoped = required.scoped(caller()).unwrap();
    let refused = scoped.set_json("main", "/x", &json!(1), opts("x"));
    assert!(
        matches!(refused, Err(RepoError::AuditFailed(_))),
        "{refused:?}"
    );
    assert!(matches!(
        scoped.get_json("main", "/"),
        Err(RepoError::AuditFailed(_))
    ));
    assert_eq!(plain.head("main").unwrap(), before, "nothing ran");

    let best_effort = Repository::from_shared(storage)
        .guarded(Arc::new(AllowAll))
        .with_audit_sink(Arc::new(Broken))
        .with_best_effort_audit();
    best_effort
        .scoped(caller())
        .unwrap()
        .set_json("main", "/x", &json!(1), opts("x"))
        .unwrap();
    assert_eq!(plain.get_json("main", "/x").unwrap(), json!(1));
}

// ---------------------------------------------------------------------------
// Built-in rules, contexts and redaction
// ---------------------------------------------------------------------------

#[test]
fn built_in_rules_hold_before_the_authorizer() {
    let authorizer = Arc::new(Recording::default());
    let f = fixture(Arc::clone(&authorizer) as Arc<dyn Authorizer>);
    let scoped = f.guarded.scoped(caller()).unwrap();

    let meta = scoped.set_json("main", "/_meta/flag", &json!(1), opts("no"));
    assert!(matches!(meta, Err(RepoError::ReservedPath(_))), "{meta:?}");
    let control = scoped.set_json("_control", "/x", &json!(1), opts("no"));
    assert!(
        matches!(control, Err(RepoError::ReservedRef(_))),
        "{control:?}"
    );
    let secret = scoped.get_json("main", "/_meta/_secret/k");
    assert!(
        matches!(secret, Err(RepoError::ReservedPath(_))),
        "{secret:?}"
    );
    assert!(
        authorizer.asked.lock().unwrap().is_empty(),
        "the authorizer isn't asked about what the rules refuse"
    );
    let events = f.sink.drain();
    assert_eq!(events.len(), 3);
    assert!(
        events
            .iter()
            .all(|e| matches!(e.outcome, AuditOutcome::Denied { .. }))
    );

    // A Migrate intent may write /_meta, as on a plain repository.
    scoped
        .set_json(
            "main",
            "/_meta/flag",
            &json!(1),
            CommitOptions::new("agent/a", IntentCategory::Migrate, "migrate"),
        )
        .unwrap();
}

#[test]
fn a_context_that_doesnt_hold_is_refused_and_recorded() {
    let f = fixture(Arc::new(AllowAll));
    let expired = CallContext::new("agent/a")
        .with_principal("human/alice")
        .with_delegation(vec![DelegationLink {
            from: "human/alice".into(),
            to: "agent/a".into(),
            scope: AuthScope::Wildcard,
            granted_at: Utc::now(),
            expires: Some(Utc::now() - chrono::Duration::seconds(1)),
        }]);
    assert!(matches!(
        f.guarded.scoped(expired),
        Err(RepoError::InvalidContext(_))
    ));
    let events = f.sink.drain();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].operation, "scoped");
    assert!(matches!(events[0].outcome, AuditOutcome::Denied { .. }));
}

/// Allows everything except `/vault`.
struct NoVault;

impl Authorizer for NoVault {
    fn check(&self, _: &CallContext, _: Action, _: &Target) -> Decision {
        Decision::AllowExcept(vec!["/vault".into()])
    }
}

#[test]
fn allow_except_redacts_reads_and_refuses_what_it_cant() {
    let f = fixture(Arc::new(NoVault));
    let scoped = f.guarded.scoped(caller()).unwrap();
    let denied =
        |r: Result<serde_json::Value, RepoError>| matches!(r, Err(RepoError::Denied { .. }));

    // JSON reads leave the vault out; a read of it is refused.
    assert_eq!(
        scoped.get_json("main", "/").unwrap(),
        json!({"open": "hello", "_meta": f.plain.get_json("main", "/_meta").unwrap()})
    );
    assert!(denied(scoped.get_json("main", "/vault/key")));
    assert!(denied(scoped.get_tree("main", "/vault")));
    let paths = scoped.list_paths("main", "/", None).unwrap();
    assert!(paths.iter().all(|p| !p.starts_with("/vault")), "{paths:?}");
    assert!(paths.iter().any(|p| p == "/open"));
    assert!(
        scoped
            .search_values("main", "s3cret", None)
            .unwrap()
            .is_empty()
    );
    assert!(
        !scoped
            .search_values("main", "hello", None)
            .unwrap()
            .is_empty()
    );

    // What can't be redacted is refused where it would reach the vault.
    assert!(matches!(
        scoped.get("main", "/"),
        Err(RepoError::Denied { .. })
    ));
    scoped.get("main", "/open").unwrap();
    assert!(matches!(
        scoped.set_json("main", "/vault/key", &json!("mine"), opts("x")),
        Err(RepoError::Denied { .. })
    ));
    assert!(matches!(
        scoped.set_json("main", "/", &json!({}), opts("x")),
        Err(RepoError::Denied { .. })
    ));
    assert!(matches!(
        scoped.merge("feature", "main", opts("m")),
        Err(RepoError::Denied { .. })
    ));
    scoped
        .set_json("main", "/open", &json!("still"), opts("x"))
        .unwrap();
    assert_eq!(
        f.plain.get_json("main", "/vault/key").unwrap(),
        json!("s3cret")
    );

    // A diff leaves out what changed in the vault.
    f.plain
        .set_json(
            "feature",
            "/vault/key",
            &json!("rotated"),
            CommitOptions::new("seed", IntentCategory::Refine, "rotate"),
        )
        .unwrap();
    let ops = scoped.diff("main", "feature").unwrap();
    assert!(
        ops.iter().all(|op| !format!("{op:?}").contains("vault")),
        "{ops:?}"
    );
    // History holds no values, so it reads as usual.
    assert!(!scoped.log("main", 10).unwrap().is_empty());
}

#[test]
fn a_plain_repositorys_handles_allow_everything_and_record_nothing() {
    let repo = Repository::new(Box::new(MemoryStorage::new()));
    repo.init().unwrap();
    let scoped = repo.scoped(caller()).unwrap();
    scoped.set_json("main", "/x", &json!(1), opts("x")).unwrap();
    assert_eq!(scoped.get_json("main", "/x").unwrap(), json!(1));
    // The built-in rules still hold.
    assert!(matches!(
        scoped.set_json("main", "/_meta/x", &json!(1), opts("x")),
        Err(RepoError::ReservedPath(_))
    ));
}

// ---------------------------------------------------------------------------
// Own namespace only, and a bounded audit buffer
// ---------------------------------------------------------------------------

/// `OwnNamespaceOnly` refuses reading another namespace's commit by id, and
/// nothing a handle does in its own namespace.
#[test]
fn own_namespace_only_refuses_only_reading_across() {
    let storage: Arc<dyn Storage + Send + Sync> = Arc::new(MemoryStorage::new());
    let plain = Repository::from_shared(Arc::clone(&storage));
    plain.init().unwrap();
    let team = |name: &str| {
        CallContext::new(format!("agent/{name}")).with_namespace(Namespace::new(name).unwrap())
    };
    let a = plain.scoped(team("team-a")).unwrap();
    a.init().unwrap();
    let theirs = a
        .set_json("main", "/x", &json!(1), opts("team-a's"))
        .unwrap();

    let sink = Arc::new(MemoryAuditSink::new());
    let guarded = Repository::from_shared(storage)
        .guarded(Arc::new(agentstategraph::OwnNamespaceOnly))
        .with_audit_sink(Arc::clone(&sink) as Arc<dyn AuditSink>);
    let b = guarded.scoped(team("team-b")).unwrap();
    b.init().unwrap();
    let ours = b
        .set_json("main", "/y", &json!(2), opts("team-b's"))
        .unwrap();
    assert_eq!(b.get_json("main", "/y").unwrap(), json!(2));
    assert!(b.get_commit(&ours).unwrap().is_some());

    // Another namespace's commit reads as not found.
    assert!(b.get_commit(&theirs).unwrap().is_none());
    let by_id = b.get_json(&theirs.to_string(), "/x");
    assert!(
        matches!(by_id, Err(RepoError::CommitNotFound(_))),
        "{by_id:?}"
    );
    let refused: Vec<_> = sink
        .events()
        .into_iter()
        .filter(|e| e.action == Action::ReadAcross)
        .collect();
    assert_eq!(refused.len(), 2, "both refusals are recorded");
    assert!(matches!(
        &refused[0].outcome,
        AuditOutcome::Denied { reason } if reason.contains("team-b")
    ));

    // A plain handle still may.
    let plain_b = plain.scoped(team("team-b")).unwrap();
    assert!(plain_b.get_commit(&theirs).unwrap().is_some());
}

/// A bounded sink refuses an allowed operation's event once full, so under
/// required audit the operation doesn't run, until the host drains it.
#[test]
fn a_bounded_sink_holds_allowed_operations_until_drained() {
    let storage: Arc<dyn Storage + Send + Sync> = Arc::new(MemoryStorage::new());
    Repository::from_shared(Arc::clone(&storage))
        .init()
        .unwrap();
    let sink = Arc::new(MemoryAuditSink::bounded(2));
    let guarded = Repository::from_shared(Arc::clone(&storage))
        .guarded(Arc::new(AllowAll))
        .with_audit_sink(Arc::clone(&sink) as Arc<dyn AuditSink>);
    let scoped = guarded.scoped(caller()).unwrap();
    scoped.get_json("main", "/").unwrap();
    scoped.get_json("main", "/").unwrap();
    let full = scoped.get_json("main", "/");
    assert!(matches!(full, Err(RepoError::AuditFailed(_))), "{full:?}");
    assert_eq!(sink.dropped(), 1);
    let (events, dropped) = sink.drain_counting();
    assert_eq!((events.len(), dropped), (2, 1));
    assert_eq!(sink.dropped(), 0, "a drain resets the count");
    scoped.get_json("main", "/").unwrap();

    // Refusals still go in past the capacity, up to twice it.
    let sink = Arc::new(MemoryAuditSink::bounded(1));
    let denied = Repository::from_shared(storage)
        .guarded(Arc::new(DenyAll))
        .with_audit_sink(Arc::clone(&sink) as Arc<dyn AuditSink>);
    let scoped = denied.scoped(caller()).unwrap();
    for _ in 0..3 {
        assert!(matches!(
            scoped.get_json("main", "/"),
            Err(RepoError::Denied { .. })
        ));
    }
    assert_eq!(sink.events().len(), 2);
    assert_eq!(sink.dropped(), 1);
}
