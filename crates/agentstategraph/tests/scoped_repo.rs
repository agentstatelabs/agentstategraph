//! `ScopedRepo` (DESIGN.md Plan F t-001): one caller's handle on a shared
//! repository. These check what a scoped call must never do: act as anyone
//! but its caller, reach another caller's speculations or namespace, or pick
//! up the repository's process-wide session and epoch. The backend-specific
//! half (sessions, epochs and concurrent callers on SQLite and Postgres) is
//! `scoped_calls_keep_to_their_context` in `backend_conformance.rs`.

use std::sync::Arc;

use agentstategraph::{CallContext, CommitOptions, RepoError, Repository, RetentionPolicy};
use agentstategraph_core::{AuthScope, DelegationLink, IntentCategory, Namespace};
use agentstategraph_storage::{MemoryStorage, SqliteStorage};
use agentstategraph_taint::QuarantineParams;
use chrono::{Duration, Utc};
use serde_json::json;

fn memory_repo() -> Arc<Repository> {
    let repo = Arc::new(Repository::new(Box::new(MemoryStorage::new())));
    repo.init().unwrap();
    repo
}

fn ns(name: &str) -> Namespace {
    Namespace::new(name).unwrap()
}

fn link(from: &str, to: &str) -> DelegationLink {
    DelegationLink {
        from: from.into(),
        to: to.into(),
        scope: AuthScope::Wildcard,
        granted_at: Utc::now(),
        expires: None,
    }
}

/// `agent` acting for `principal` in `namespace`.
fn caller(agent: &str, principal: &str, namespace: &str) -> CallContext {
    CallContext::new(agent)
        .with_principal(principal)
        .with_delegation(vec![link(principal, agent)])
        .with_namespace(ns(namespace))
}

/// Options that claim to be someone the caller isn't.
fn claiming(agent: &str, desc: &str) -> CommitOptions {
    CommitOptions::new(agent, IntentCategory::Refine, desc)
        .with_principal("human/mallory")
        .with_device("someone-elses-laptop")
}

fn invalid_context(result: Result<impl std::fmt::Debug, RepoError>, needle: &str) {
    match result {
        Err(RepoError::InvalidContext(reason)) => {
            assert!(reason.contains(needle), "{reason:?} names {needle:?}")
        }
        other => panic!("expected InvalidContext about {needle:?}, got {other:?}"),
    }
}

#[test]
fn a_scoped_commit_is_the_callers_whatever_the_options_claim() {
    let repo = memory_repo();
    let alice = repo
        .scoped(caller("agent/a", "human/alice", "team-a").with_device("laptop"))
        .unwrap();
    alice.init().unwrap();
    let id = alice
        .set_json("main", "/x", &json!(1), claiming("agent/mallory", "x"))
        .unwrap();

    let commit = repo.get_commit(&id).unwrap().unwrap();
    assert_eq!(commit.agent_id, "agent/a");
    assert_eq!(commit.authority.principal, "human/alice");
    assert_eq!(
        commit.authority.delegation_chain,
        vec![link("human/alice", "agent/a")]
            .into_iter()
            .map(|mut l| {
                l.granted_at = commit.authority.delegation_chain[0].granted_at;
                l
            })
            .collect::<Vec<_>>()
    );
    assert_eq!(commit.device.as_deref(), Some("laptop"));
    // The rest of the options are the call's own.
    assert_eq!(commit.intent.description, "x");

    // A merge and a speculation commit are stamped the same way.
    alice.branch("feature", "main").unwrap();
    alice
        .set_json("feature", "/y", &json!(2), claiming("agent/m", "y"))
        .unwrap();
    alice
        .set_json("main", "/z", &json!(3), claiming("agent/m", "z"))
        .unwrap();
    let merged = alice
        .merge("feature", "main", claiming("agent/m", "merge"))
        .unwrap();
    let spec = alice.speculate("main", None).unwrap();
    alice.spec_set_json(spec, "/w", &json!(4)).unwrap();
    let speculated = alice
        .commit_speculation(spec, claiming("agent/m", "spec"))
        .unwrap();
    for id in [merged, speculated] {
        let c = repo.get_commit(&id).unwrap().unwrap();
        assert_eq!(
            (c.agent_id.as_str(), c.authority.principal.as_str()),
            ("agent/a", "human/alice"),
            "{}",
            c.intent.description
        );
        assert_eq!(c.device.as_deref(), Some("laptop"));
    }
}

#[test]
fn a_call_cant_name_another_agent_to_pass_a_taint() {
    let repo = memory_repo();
    let alice = repo
        .scoped(caller("agent/a", "human/alice", "team-a"))
        .unwrap();
    alice.init().unwrap();
    alice
        .set_json(
            "main",
            "/vault/key",
            &json!("v1"),
            alice.commit_options(IntentCategory::Refine, "seed"),
        )
        .unwrap();
    alice
        .quarantine(
            "main",
            "/vault",
            QuarantineParams {
                name: "lockdown".into(),
                reason: "only the trusted agent writes here".into(),
                severity: Default::default(),
                authorized_agents: vec!["agent/trusted".into()],
                expires_at: None,
                propagate: true,
                agent_id: "ignored".into(),
            },
        )
        .unwrap();

    // Plain, an agent named in the options passes the quarantine ...
    // (in team-a, where the quarantined path lives)
    let plain_team = repo.fork_namespace(ns("team-a"));
    plain_team
        .set_json(
            "main",
            "/vault/key",
            &json!("v2"),
            CommitOptions::new("agent/trusted", IntentCategory::Refine, "trusted"),
        )
        .unwrap();
    // ... but a scoped call is its caller, whatever its options name.
    let refused = alice.set_json(
        "main",
        "/vault/key",
        &json!("v3"),
        claiming("agent/trusted", "spoof"),
    );
    assert!(
        matches!(refused, Err(RepoError::Taint { .. })),
        "{refused:?}"
    );
    assert_eq!(alice.get_json("main", "/vault/key").unwrap(), json!("v2"));
    assert!(!alice.check_taint("/vault/key", 1.0).unwrap().can_write);
}

#[test]
fn callers_work_in_their_own_namespace() {
    let repo = memory_repo();
    let alice = repo
        .scoped(caller("agent/a", "human/alice", "team-a"))
        .unwrap();
    let bob = repo
        .scoped(caller("agent/b", "human/bob", "team-b"))
        .unwrap();
    alice.init().unwrap();
    bob.init().unwrap();
    alice
        .set_json(
            "main",
            "/who",
            &json!("alice"),
            alice.commit_options(IntentCategory::Refine, "a"),
        )
        .unwrap();
    bob.set_json(
        "main",
        "/who",
        &json!("bob"),
        bob.commit_options(IntentCategory::Refine, "b"),
    )
    .unwrap();

    assert_eq!(alice.get_json("main", "/who").unwrap(), json!("alice"));
    assert_eq!(bob.get_json("main", "/who").unwrap(), json!("bob"));
    assert!(
        repo.get_json("main", "/who").is_err(),
        "the default namespace has neither"
    );
    assert_eq!(alice.namespace().as_str(), "team-a");

    // Without a namespace in the context, the repository's configured one.
    let plain = repo.scoped(CallContext::new("agent/c")).unwrap();
    assert_eq!(plain.namespace().as_str(), Namespace::DEFAULT);
}

#[test]
fn speculations_belong_to_their_principal_and_namespace() {
    let repo = memory_repo();
    let alice = repo
        .scoped(caller("agent/a", "human/alice", "team-a"))
        .unwrap();
    alice.init().unwrap();
    let spec = alice.speculate("main", Some("alice's".into())).unwrap();
    alice
        .spec_set_json(spec, "/draft", &json!("alice"))
        .unwrap();

    // Another agent for the same principal, in the same namespace, reaches
    // it through its own handle: a namespaced speculation outlives the call.
    let alice_again = repo
        .scoped(caller("agent/a2", "human/alice", "team-a"))
        .unwrap();
    assert_eq!(
        alice_again.spec_get(spec, "/draft").unwrap(),
        json!("alice").into_object()
    );
    assert_eq!(alice_again.list_speculations().unwrap().len(), 1);

    // Nobody else does: another principal, the same principal elsewhere,
    // or a plain call.
    let mallory = repo
        .scoped(caller("agent/m", "human/mallory", "team-a"))
        .unwrap();
    let alice_elsewhere = repo
        .scoped(caller("agent/a", "human/alice", "team-b"))
        .unwrap();
    for (who, attempt) in [
        ("another principal", mallory.spec_get(spec, "/draft")),
        (
            "another namespace",
            alice_elsewhere.spec_get(spec, "/draft"),
        ),
        ("a plain call", repo.spec_get(spec, "/draft")),
    ] {
        assert!(
            matches!(attempt, Err(ref e) if e.code() == "speculation_not_found"),
            "{who}: {attempt:?}"
        );
    }
    assert!(
        mallory
            .spec_set_json(spec, "/draft", &json!("mallory"))
            .is_err()
    );
    assert!(mallory.discard_speculation(spec).is_err());
    assert!(
        mallory
            .commit_speculation(
                spec,
                mallory.commit_options(IntentCategory::Refine, "steal")
            )
            .is_err()
    );
    assert!(repo.discard_speculation(spec).is_err());
    assert!(mallory.list_speculations().unwrap().is_empty());
    assert!(repo.list_speculations().is_empty());

    // A plain speculation is the plain repository's alone.
    let plain_spec = repo.speculate("main", None).unwrap();
    assert!(alice.spec_get(plain_spec, "/").is_err());
    repo.discard_speculation(plain_spec).unwrap();

    // Still alice's after all that.
    let id = alice_again
        .commit_speculation(
            spec,
            alice_again.commit_options(IntentCategory::Refine, "land"),
        )
        .unwrap();
    assert_eq!(alice.get_json("main", "/draft").unwrap(), json!("alice"));
    assert_eq!(repo.get_commit(&id).unwrap().unwrap().agent_id, "agent/a2");
}

trait IntoObject {
    fn into_object(self) -> agentstategraph_core::Object;
}

impl IntoObject for serde_json::Value {
    fn into_object(self) -> agentstategraph_core::Object {
        let store = MemoryStorage::new();
        let id = agentstategraph::tree::json_to_tree(&store, &self).unwrap();
        agentstategraph_storage::ObjectStore::get_object(&store, &id)
            .unwrap()
            .unwrap()
    }
}

/// Another caller's failed attempt on a speculation must not drop its GC
/// pins: a sweep would then take the speculation's writes.
#[test]
fn another_callers_attempt_leaves_a_speculation_pinned() {
    let db = std::env::temp_dir().join(format!(
        "asg-scoped-pins-{}.db",
        uuid::Uuid::new_v4().simple()
    ));
    let repo = Repository::new(Box::new(
        SqliteStorage::open(&db)
            .unwrap()
            .with_gc_grace(std::time::Duration::ZERO),
    ));
    repo.init().unwrap();
    let alice = repo
        .scoped(caller("agent/a", "human/alice", "team-a"))
        .unwrap();
    let mallory = repo
        .scoped(caller("agent/m", "human/mallory", "team-a"))
        .unwrap();
    alice.init().unwrap();
    let spec = alice.speculate("main", None).unwrap();
    alice
        .spec_set_json(spec, "/spec_only", &json!("speculation 9c1e"))
        .unwrap();

    assert!(mallory.discard_speculation(spec).is_err());
    assert!(
        mallory
            .commit_speculation(spec, mallory.commit_options(IntentCategory::Refine, "x"))
            .is_err()
    );
    assert!(repo.discard_speculation(spec).is_err());

    repo.extract_history(10_000).unwrap();
    let swept = repo
        .gc_sweep(
            RetentionPolicy {
                keep_recent: 1,
                checkpoint_every: 0,
                keep_milestones: false,
            },
            true,
            false,
        )
        .unwrap();
    assert_eq!(swept["mutated"], json!(true), "sweep did not run: {swept}");

    alice
        .commit_speculation(spec, alice.commit_options(IntentCategory::Refine, "land"))
        .unwrap();
    assert_eq!(
        alice.get_json("main", "/spec_only").unwrap(),
        json!("speculation 9c1e")
    );
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", db.display()));
    }
}

#[test]
fn a_context_that_doesnt_hold_is_refused() {
    let repo = memory_repo();
    invalid_context(
        repo.scoped(
            CallContext::new("agent/a")
                .with_principal("human/alice")
                .with_delegation(vec![link("human/bob", "agent/a")]),
        ),
        "starts at",
    );

    // A delegation that runs out refuses the writes after it.
    let expiring = DelegationLink {
        expires: Some(Utc::now() + Duration::milliseconds(300)),
        ..link("human/alice", "agent/a")
    };
    let alice = repo
        .scoped(
            CallContext::new("agent/a")
                .with_principal("human/alice")
                .with_delegation(vec![expiring]),
        )
        .unwrap();
    alice
        .set_json(
            "main",
            "/a",
            &json!(1),
            alice.commit_options(IntentCategory::Refine, "in time"),
        )
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(400));
    invalid_context(
        alice.set_json(
            "main",
            "/b",
            &json!(2),
            alice.commit_options(IntentCategory::Refine, "late"),
        ),
        "expired",
    );
    invalid_context(alice.speculate("main", None), "expired");
    invalid_context(alice.create_epoch("e1", "late", vec![]), "expired");
    assert!(repo.get_json("main", "/b").is_err());
    // Nor can it read: the agent no longer acts for the principal.
    invalid_context(alice.get_json("main", "/a"), "expired");
    assert_eq!(repo.get_json("main", "/a").unwrap(), json!(1));

    // A session scoped to one namespace can't be used in another.
    let head = repo.head("main").unwrap();
    let session = repo
        .sessions()
        .create(
            "agent/a",
            "main",
            head,
            agentstategraph::CreateSessionParams {
                parent_session: None,
                delegated_intent: None,
                report_to: None,
                path_scope: None,
                scope_namespace: Some(ns("team-a")),
            },
        )
        .unwrap();
    invalid_context(
        repo.scoped(
            CallContext::new("agent/a")
                .with_session(session.id.clone())
                .with_namespace(ns("team-b")),
        ),
        "scoped to namespace",
    );
    // Without a namespace, the session's.
    let in_session = repo
        .scoped(CallContext::new("agent/a").with_session(session.id))
        .unwrap();
    assert_eq!(in_session.namespace().as_str(), "team-a");
}

#[test]
fn reminders_commit_as_the_caller() {
    use agentstategraph::control::CONTROL_REF;
    use agentstategraph_reminders::{ReminderManager, ReminderStore};
    let repo = memory_repo();
    let alice = repo
        .scoped(caller("agent/a", "human/alice", "team-a").with_device("laptop"))
        .unwrap();
    let store = alice.reminders();
    let manager = ReminderManager::new(Arc::new(store) as Arc<dyn ReminderStore>);
    manager
        .create(agentstategraph_reminders::CreateReminder::new(
            "rotate",
            "rotate the key",
            Utc::now() + Duration::days(1),
            "agent/a",
        ))
        .unwrap();
    let control = repo.log(CONTROL_REF, 1);
    // The control ref lives in the store, not a namespace; read it plainly.
    let newest = control.unwrap().remove(0);
    assert_eq!(newest.agent_id, "agent/a");
    assert_eq!(newest.authority.principal, "human/alice");
    assert_eq!(newest.device.as_deref(), Some("laptop"));
}
