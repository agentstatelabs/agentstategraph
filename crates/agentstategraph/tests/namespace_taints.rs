//! Taints and reminders by namespace (DESIGN.md Plan F t-011).
//!
//! A scoped handle records its namespace on the taints and reminders it
//! makes. A taint applies to writes in its namespace, and a handle lists,
//! reads and changes only its namespace's records. A record without a
//! namespace (a plain repository's, or one from before) is store-wide: it
//! applies in every namespace and every handle lists it, and a handle changes
//! one only as `Action::Admin`. Plain calls are unchanged, except that a
//! plain write is checked against its own namespace's taints and the
//! store-wide ones.
//!
//! Each case runs on memory and SQLite, and on Postgres when
//! `TEST_DATABASE_URL` is set.

use std::sync::Arc;

use agentstategraph::{
    Action, AuditOutcome, AuditSink, Authorizer, CallContext, CommitOptions, Decision,
    GuardedRepository, MemoryAuditSink, RepoError, Repository, ScopedRepo, Target,
};
use agentstategraph_core::{IntentCategory, Namespace};
use agentstategraph_reminders::{CreateReminder, ReminderFilter, ReminderManager, ReminderStore};
use agentstategraph_storage::{MemoryStorage, SqliteStorage, Storage};
use agentstategraph_taint::{TaintEffect, TaintKind, TaintParams, UntaintParams};
use serde_json::json;

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

/// Everything is allowed but `Action::Admin`.
struct NoAdmin;

impl Authorizer for NoAdmin {
    fn check(&self, _ctx: &CallContext, action: Action, _target: &Target) -> Decision {
        match action {
            Action::Admin => Decision::Deny("not an admin".into()),
            _ => Decision::Allow,
        }
    }
}

/// The default namespace and two teams, each with `/apps/web` on main, a
/// plain repository, and a guarded repository whose handles can't act as
/// `Admin`.
struct Fixture {
    plain: Repository,
    guarded: GuardedRepository,
    sink: Arc<MemoryAuditSink>,
    cleanup: Option<std::path::PathBuf>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(dir) = &self.cleanup {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn ns(name: &str) -> Namespace {
    Namespace::new(name).unwrap()
}

fn opts(d: &str) -> CommitOptions {
    CommitOptions::new("agent/setup", IntentCategory::Refine, d)
}

fn caller(namespace: &str) -> CallContext {
    CallContext::new(format!("agent/{namespace}")).with_namespace(ns(namespace))
}

fn taint(name: &str, effect: TaintEffect) -> TaintParams {
    TaintParams {
        name: name.to_string(),
        effect,
        reason: format!("{name} for the test"),
        severity: Default::default(),
        expires_at: None,
        propagate: true,
        metadata: Default::default(),
        agent_id: "agent/setup".to_string(),
    }
}

fn untaint() -> UntaintParams {
    UntaintParams {
        reason: "fixed".to_string(),
        proof: None,
        agent_id: "agent/setup".to_string(),
    }
}

fn reminder(title: &str) -> CreateReminder {
    CreateReminder::new(title, "do it", chrono::Utc::now(), "agent/setup")
}

impl Fixture {
    fn new(backend: &str) -> Option<Self> {
        let mut cleanup = None;
        let storage: Arc<dyn Storage + Send + Sync> = match backend {
            "memory" => Arc::new(MemoryStorage::new()),
            "sqlite" => {
                let dir = std::env::temp_dir().join(format!(
                    "asg-namespace-taints-{}",
                    uuid::Uuid::new_v4().simple()
                ));
                std::fs::create_dir_all(&dir).unwrap();
                let storage = SqliteStorage::open(dir.join("store.db")).unwrap();
                cleanup = Some(dir);
                Arc::new(storage)
            }
            _ => {
                let url = std::env::var("TEST_DATABASE_URL")
                    .ok()
                    .filter(|u| !u.is_empty())?;
                let tenant = format!("ns-taints-{}", uuid::Uuid::new_v4().simple());
                Arc::new(
                    agentstategraph_storage::PostgresStorage::connect_tenant_blocking(
                        &url, &tenant, 4,
                    )
                    .unwrap(),
                )
            }
        };
        let plain = Repository::from_shared(Arc::clone(&storage));
        plain.init().unwrap();
        plain
            .set_json("main", "/apps/web", &json!(0), opts("default"))
            .unwrap();
        for team in ["team-a", "team-b"] {
            plain.create_namespace(team).unwrap();
            let repo = plain.fork_namespace(ns(team));
            repo.init().unwrap();
            repo.set_json("main", "/apps/web", &json!(0), opts(team))
                .unwrap();
        }
        let sink = Arc::new(MemoryAuditSink::new());
        let guarded = Repository::from_shared(Arc::clone(&storage))
            .guarded(Arc::new(NoAdmin))
            .with_audit_sink(Arc::clone(&sink) as Arc<dyn AuditSink>);
        Some(Self {
            plain,
            guarded,
            sink,
            cleanup,
        })
    }

    /// A handle in `namespace` that can't act as `Admin`.
    fn handle(&self, namespace: &str) -> ScopedRepo {
        self.guarded.scoped(caller(namespace)).unwrap()
    }

    /// A handle in `namespace` that can do anything: a plain repository's.
    fn open_handle(&self, namespace: &str) -> ScopedRepo {
        self.plain.scoped(caller(namespace)).unwrap()
    }

    fn plain_in(&self, namespace: &str) -> Repository {
        self.plain.fork_namespace(ns(namespace))
    }
}

fn each_backend(case: impl Fn(&Fixture)) {
    for backend in ["memory", "sqlite", "postgres"] {
        match Fixture::new(backend) {
            Some(f) => case(&f),
            None => eprintln!("skip {backend}: TEST_DATABASE_URL not set"),
        }
    }
}

fn write(repo: &ScopedRepo, value: i64) -> Result<(), RepoError> {
    repo.set_json("main", "/apps/web", &json!(value), opts("write"))
        .map(|_| ())
}

fn blocked<T: std::fmt::Debug>(result: Result<T, RepoError>, what: &str) {
    assert!(
        matches!(result, Err(RepoError::Taint { .. })),
        "{what}: expected a taint refusal, got {result:?}"
    );
}

// ---------------------------------------------------------------------------
// Taints
// ---------------------------------------------------------------------------

/// A handle's taint records its namespace and blocks writes there only: not
/// another namespace's, nor a plain write in another namespace.
#[test]
fn a_taint_applies_in_its_namespace_only() {
    each_backend(|f| {
        let (a, b) = (f.handle("team-a"), f.handle("team-b"));
        let id = a
            .taint("main", "/apps", taint("frozen", TaintEffect::Block))
            .unwrap();
        assert_eq!(
            f.plain
                .get_taint(&id)
                .unwrap()
                .unwrap()
                .namespace
                .as_deref(),
            Some("team-a")
        );
        blocked(write(&a, 1), "team-a's own write");
        write(&b, 1).expect("team-b isn't blocked by team-a's taint");
        assert!(!a.check_taint("/apps/web", 1.0).unwrap().can_write);
        assert!(b.check_taint("/apps/web", 1.0).unwrap().can_write);
        f.plain
            .set_json("main", "/apps/web", &json!(1), opts("plain"))
            .expect("a plain write in default isn't blocked");
        blocked(
            f.plain_in("team-a")
                .set_json("main", "/apps/web", &json!(1), opts("plain in team-a")),
            "a plain write in team-a",
        );
    });
}

/// A store-wide taint, made by a plain call, applies in every namespace.
#[test]
fn a_store_wide_taint_applies_everywhere() {
    each_backend(|f| {
        let id = f
            .plain
            .taint("main", "/apps", taint("frozen", TaintEffect::Block))
            .unwrap();
        assert_eq!(f.plain.get_taint(&id).unwrap().unwrap().namespace, None);
        blocked(write(&f.handle("team-a"), 1), "team-a");
        blocked(write(&f.handle("team-b"), 1), "team-b");
        blocked(
            f.plain
                .set_json("main", "/apps/web", &json!(1), opts("plain")),
            "plain",
        );
    });
}

/// A handle lists and reads its namespace's taints and the store-wide ones,
/// and two namespaces can each have a taint of the same name on a path.
#[test]
fn a_handle_sees_its_namespaces_taints_and_the_store_wide_ones() {
    each_backend(|f| {
        let (a, b) = (f.handle("team-a"), f.handle("team-b"));
        let wide = f
            .plain
            .taint("main", "/data", taint("pii", TaintEffect::Warn))
            .unwrap();
        let a_id = a
            .taint("main", "/apps", taint("stale", TaintEffect::Warn))
            .unwrap();
        let b_id = b
            .taint("main", "/apps", taint("stale", TaintEffect::Warn))
            .expect("team-b's taint of the same name on the same path");
        let mut listed: Vec<String> = a
            .list_taints(None, None, false)
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        listed.sort();
        let mut expected = vec![wide.clone(), a_id.clone()];
        expected.sort();
        assert_eq!(listed, expected);
        assert!(a.get_taint(&b_id).unwrap().is_none(), "team-b's taint");
        assert!(a.get_taint(&wide).unwrap().is_some(), "a store-wide taint");
        assert!(a.get_taint(&a_id).unwrap().is_some());
        // Plain calls list every namespace's.
        assert_eq!(f.plain.list_taints(None, None, false).unwrap().len(), 3);
    });
}

/// A handle resolves its namespace's taint, never another namespace's. A
/// store-wide one needs `Action::Admin`, and a namespace's own goes first.
#[test]
fn resolving_a_taint_stays_in_the_namespace() {
    each_backend(|f| {
        let (a, b) = (f.handle("team-a"), f.handle("team-b"));
        let a_id = a
            .taint("main", "/apps", taint("stale", TaintEffect::Warn))
            .unwrap();
        assert!(
            b.untaint("main", "/apps", "stale", untaint()).is_err(),
            "team-b resolved team-a's taint"
        );
        assert!(
            f.plain
                .get_taint(&a_id)
                .unwrap()
                .unwrap()
                .resolved_at
                .is_none()
        );

        // With a store-wide taint of the same name beside it, team-a's goes.
        let wide = f
            .plain
            .taint("main", "/apps", taint("stale", TaintEffect::Warn))
            .unwrap();
        a.untaint("main", "/apps", "stale", untaint()).unwrap();
        assert!(
            f.plain
                .get_taint(&a_id)
                .unwrap()
                .unwrap()
                .resolved_at
                .is_some()
        );
        assert!(
            f.plain
                .get_taint(&wide)
                .unwrap()
                .unwrap()
                .resolved_at
                .is_none()
        );

        // Now only the store-wide one is left, and team-a isn't an admin.
        let refused = a.untaint("main", "/apps", "stale", untaint());
        assert!(
            matches!(
                refused,
                Err(RepoError::Denied {
                    action: Action::Admin,
                    ..
                })
            ),
            "{refused:?}"
        );
        assert!(
            f.plain
                .get_taint(&wide)
                .unwrap()
                .unwrap()
                .resolved_at
                .is_none()
        );
        assert!(f.sink.events().iter().any(|e| e.operation == "untaint"
            && e.action == Action::Admin
            && matches!(e.outcome, AuditOutcome::Denied { .. })));
        f.open_handle("team-b")
            .untaint("main", "/apps", "stale", untaint())
            .expect("a handle allowed Admin resolves a store-wide taint");
        assert!(
            f.plain
                .get_taint(&wide)
                .unwrap()
                .unwrap()
                .resolved_at
                .is_some()
        );
    });
}

/// Quarantines and watches follow the same rules.
#[test]
fn quarantines_and_watches_stay_in_the_namespace() {
    each_backend(|f| {
        let (a, b) = (f.handle("team-a"), f.handle("team-b"));
        a.quarantine(
            "main",
            "/apps",
            agentstategraph_taint::QuarantineParams {
                name: "incident".into(),
                reason: "under review".into(),
                severity: Default::default(),
                authorized_agents: vec![],
                expires_at: None,
                propagate: true,
                agent_id: String::new(),
            },
        )
        .unwrap();
        blocked(write(&a, 2), "team-a under quarantine");
        write(&b, 2).expect("team-b isn't quarantined");
        assert!(
            b.unquarantine("main", "/apps", "incident", untaint())
                .is_err()
        );
        assert_eq!(
            a.list_taints(None, Some(TaintKind::Quarantine), false)
                .unwrap()
                .len(),
            1
        );
        assert!(
            b.list_taints(None, Some(TaintKind::Quarantine), false)
                .unwrap()
                .is_empty()
        );
        a.unquarantine("main", "/apps", "incident", untaint())
            .unwrap();
        write(&a, 3).unwrap();
    });
}

/// A taint's namespace and a reminder's are on their control-ref records,
/// so a store imported from an export, whose tables are rebuilt from the
/// control ref, keeps them.
#[test]
fn an_imported_store_keeps_the_namespaces() {
    each_backend(|f| {
        let a = f.handle("team-a");
        let id = a
            .taint("main", "/apps", taint("frozen", TaintEffect::Block))
            .unwrap();
        let made = ReminderManager::new(Arc::new(a.reminders()))
            .create(reminder("check the import"))
            .unwrap();
        let (bundle, _) = f.plain.export_store(Vec::new()).unwrap();

        let copy = Repository::from_shared(Arc::new(MemoryStorage::new()));
        copy.import_store(
            bundle.as_slice(),
            agentstategraph::sync::BundleLimits::unlimited(),
        )
        .unwrap();
        assert_eq!(
            copy.get_taint(&id).unwrap().unwrap().namespace.as_deref(),
            Some("team-a")
        );
        assert_eq!(
            ReminderStore::get(&copy, &made.id)
                .unwrap()
                .unwrap()
                .namespace
                .as_deref(),
            Some("team-a")
        );
        let write_in = |team: &str| {
            copy.scoped(caller(team)).unwrap().set_json(
                "main",
                "/apps/web",
                &json!(5),
                opts("after import"),
            )
        };
        write_in("team-b").expect("team-b isn't blocked in the copy");
        blocked(write_in("team-a"), "team-a in the copy");
    });
}

// ---------------------------------------------------------------------------
// Reminders
// ---------------------------------------------------------------------------

/// A handle's reminders are its namespace's: another namespace's handle
/// can't list, read, change or delete them.
#[test]
fn reminders_stay_in_their_namespace() {
    each_backend(|f| {
        let (a, b) = (
            f.handle("team-a").reminders(),
            f.handle("team-b").reminders(),
        );
        let made = ReminderManager::new(Arc::new(a.clone()))
            .create(reminder("check the import"))
            .unwrap();
        let stored = ReminderStore::get(&f.plain, &made.id).unwrap().unwrap();
        assert_eq!(stored.namespace.as_deref(), Some("team-a"));
        assert_eq!(a.list(&ReminderFilter::default()).unwrap().len(), 1);
        assert!(b.list(&ReminderFilter::default()).unwrap().is_empty());
        assert!(b.get(&made.id).unwrap().is_none());
        let mut edited = stored.clone();
        edited.title = "team-b was here".into();
        assert!(b.update(&edited).is_err());
        assert!(!b.update_if_unchanged(&stored, &edited).unwrap_or(false));
        assert!(!b.delete(&made.id).unwrap());
        assert_eq!(
            ReminderStore::get(&f.plain, &made.id)
                .unwrap()
                .unwrap()
                .title,
            "check the import"
        );

        // An update can't move it out of team-a.
        let mut moved = stored.clone();
        moved.title = "renamed".into();
        moved.namespace = Some("team-b".into());
        a.update(&moved).unwrap();
        let after = ReminderStore::get(&f.plain, &made.id).unwrap().unwrap();
        assert_eq!(
            (after.title.as_str(), after.namespace.as_deref()),
            ("renamed", Some("team-a"))
        );
        // Nor can a save make one elsewhere.
        let mut elsewhere = reminder("sneaky").into_reminder();
        elsewhere.namespace = Some("team-b".into());
        assert!(a.save(&elsewhere).is_err());
        assert!(a.delete(&made.id).unwrap());
    });
}

/// A store-wide reminder, made by a plain call, is listed to every handle,
/// and changing it through one needs `Action::Admin`.
#[test]
fn a_store_wide_reminder_is_seen_everywhere_and_changed_by_admins() {
    each_backend(|f| {
        let plain_store: Arc<dyn ReminderStore> = Arc::new(f.plain.fork_namespace(ns("default")));
        let wide = ReminderManager::new(plain_store)
            .create(reminder("rotate the keys"))
            .unwrap();
        assert_eq!(wide.namespace, None);
        let (a, b) = (
            f.handle("team-a").reminders(),
            f.handle("team-b").reminders(),
        );
        for handle in [&a, &b] {
            assert_eq!(handle.list(&ReminderFilter::default()).unwrap().len(), 1);
            assert!(handle.get(&wide.id).unwrap().is_some());
        }
        let mut edited = wide.clone();
        edited.title = "rotated".into();
        let refused = a.update(&edited);
        assert!(refused.is_err(), "{refused:?}");
        assert!(!a.delete(&wide.id).unwrap_or(false));
        assert!(
            f.sink
                .events()
                .iter()
                .any(|e| e.operation == "reminders.update"
                    && e.action == Action::Admin
                    && matches!(e.outcome, AuditOutcome::Denied { .. }))
        );
        f.open_handle("team-a")
            .reminders()
            .update(&edited)
            .expect("a handle allowed Admin changes a store-wide reminder");
        let after = ReminderStore::get(&f.plain, &wide.id).unwrap().unwrap();
        assert_eq!((after.title.as_str(), after.namespace), ("rotated", None));
    });
}
