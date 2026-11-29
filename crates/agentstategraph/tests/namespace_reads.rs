//! Namespace read isolation (DESIGN.md Plan F t-005). A handle reads the
//! commits its namespace's refs reach, by id or prefix, and no others unless
//! its authorizer allows `Action::ReadAcross`. The control refs can't be
//! named, and epochs and the history report are the namespace's own.
//!
//! Each case runs on memory and SQLite, which keep the namespace commit
//! index, and on a memory store without it, where the repository walks the
//! namespace's refs instead. Postgres runs too when `TEST_DATABASE_URL` is
//! set.

use std::sync::Arc;

use agentstategraph::{
    Action, AllowAll, AuditOutcome, AuditSink, Authorizer, CallContext, CommitOptions,
    CreateSessionParams, Decision, GuardedRepository, MemoryAuditSink, RepoError, Repository,
    ScopedRepo, Target,
};
use agentstategraph_core::{Authority, CommitBuilder, Intent, IntentCategory, Namespace, ObjectId};
use agentstategraph_storage::{MemoryStorage, SqliteStorage, Storage};
use serde_json::json;

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    Memory,
    MemoryWithoutIndex,
    Sqlite,
    Postgres,
}

/// Everything else is allowed; reading across namespaces isn't.
struct NoCrossing;

impl Authorizer for NoCrossing {
    fn check(&self, _ctx: &CallContext, action: Action, _target: &Target) -> Decision {
        match action {
            Action::ReadAcross => Decision::Deny("stay in your namespace".into()),
            _ => Decision::Allow,
        }
    }
}

/// Two namespaces with a commit each, a plain repository to set things up
/// from below, and a guarded repository whose handles can't read across.
struct Fixture {
    backend: Backend,
    storage: Arc<dyn Storage + Send + Sync>,
    plain: Repository,
    guarded: GuardedRepository,
    sink: Arc<MemoryAuditSink>,
    /// `/x` on team-a's main.
    a: ObjectId,
    /// `/x` on team-b's main.
    b: ObjectId,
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
    CallContext::new(format!("agent/{namespace}"))
        .with_principal(format!("human/{namespace}"))
        .with_namespace(ns(namespace))
}

impl Fixture {
    fn new(backend: Backend) -> Option<Self> {
        let mut cleanup = None;
        let storage: Arc<dyn Storage + Send + Sync> = match backend {
            Backend::Memory => Arc::new(MemoryStorage::new()),
            Backend::MemoryWithoutIndex => Arc::new(MemoryStorage::without_namespace_index()),
            Backend::Sqlite => {
                let dir = std::env::temp_dir().join(format!(
                    "asg-namespace-reads-{}",
                    uuid::Uuid::new_v4().simple()
                ));
                std::fs::create_dir_all(&dir).unwrap();
                let storage = SqliteStorage::open(dir.join("store.db")).unwrap();
                cleanup = Some(dir);
                Arc::new(storage)
            }
            Backend::Postgres => {
                let url = std::env::var("TEST_DATABASE_URL")
                    .ok()
                    .filter(|u| !u.is_empty())?;
                let tenant = format!("ns-reads-{}", uuid::Uuid::new_v4().simple());
                Arc::new(
                    agentstategraph_storage::PostgresStorage::connect_tenant_blocking(
                        &url, &tenant, 4,
                    )
                    .unwrap(),
                )
            }
        };
        let plain = Repository::from_shared(Arc::clone(&storage));
        let write = |namespace: &str, value: &str| {
            plain.create_namespace(namespace).unwrap();
            let repo = plain.fork_namespace(ns(namespace));
            repo.init().unwrap();
            repo.set_json("main", "/x", &json!(value), opts(value))
                .unwrap()
        };
        let a = write("team-a", "a's");
        let b = write("team-b", "b's");
        let sink = Arc::new(MemoryAuditSink::new());
        let guarded = Repository::from_shared(Arc::clone(&storage))
            .guarded(Arc::new(NoCrossing))
            .with_audit_sink(Arc::clone(&sink) as Arc<dyn AuditSink>);
        Some(Self {
            backend,
            storage,
            plain,
            guarded,
            sink,
            a,
            b,
            cleanup,
        })
    }

    fn handle(&self, namespace: &str) -> ScopedRepo {
        self.guarded.scoped(caller(namespace)).unwrap()
    }

    /// The plain repository in `namespace`.
    fn plain_in(&self, namespace: &str) -> Repository {
        self.plain.fork_namespace(ns(namespace))
    }

    fn indexed(&self) -> bool {
        self.backend != Backend::MemoryWithoutIndex
    }
}

/// Run `case` on every backend this run has.
fn each_backend(case: impl Fn(&Fixture)) {
    for backend in [
        Backend::Memory,
        Backend::MemoryWithoutIndex,
        Backend::Sqlite,
        Backend::Postgres,
    ] {
        match Fixture::new(backend) {
            Some(f) => case(&f),
            None => eprintln!("skip {backend:?}: TEST_DATABASE_URL not set"),
        }
    }
}

fn not_found<T: std::fmt::Debug>(result: Result<T, RepoError>, what: &str) {
    assert!(
        matches!(result, Err(RepoError::CommitNotFound(_))),
        "{what}: expected CommitNotFound, got {result:?}"
    );
}

fn read_across_refusals(f: &Fixture) -> usize {
    f.sink
        .drain()
        .iter()
        .filter(|e| {
            e.operation == "read_across"
                && e.action == Action::ReadAcross
                && matches!(e.outcome, AuditOutcome::Denied { .. })
        })
        .count()
}

// ---------------------------------------------------------------------------
// Commit ids and prefixes
// ---------------------------------------------------------------------------

#[test]
fn a_handle_reads_only_its_namespaces_commits() {
    each_backend(|f| {
        let b = f.b.to_string();
        let b_prefix = &f.b.to_hex()[..12];
        let a = f.handle("team-a");

        // Its own commit, by id and by prefix.
        assert_eq!(a.get_json(&f.a.to_string(), "/x").unwrap(), json!("a's"));
        assert_eq!(a.head(&f.a.to_hex()[..12]).unwrap(), f.a);
        assert!(a.get_commit(&f.a).unwrap().is_some());

        // Another namespace's, by every way of naming a commit.
        not_found(a.get_json(&b, "/x"), "get_json by id");
        not_found(a.get_json(b_prefix, "/x"), "get_json by prefix");
        not_found(a.head(&b), "head");
        not_found(a.log(&b, 10), "log");
        not_found(a.diff("main", &b), "diff");
        not_found(a.branch("stolen", &b), "branch from it");
        not_found(a.merge(&b, "main", opts("take b's")), "merge it in");
        not_found(a.speculate(&b, None), "speculate on it");
        assert!(a.get_commit(&f.b).unwrap().is_none(), "get_commit");
        assert!(a.commit_trace(&f.b).unwrap().is_none(), "commit_trace");
        assert!(
            a.list_branches(None)
                .unwrap()
                .iter()
                .all(|(name, _)| name != "stolen"),
            "{:?}: nothing was made from it",
            f.backend
        );
        assert_eq!(
            a.get_json("main", "/x").unwrap(),
            json!("a's"),
            "nothing was merged"
        );
        assert_eq!(read_across_refusals(f), 10, "{:?}", f.backend);

        // A commit that doesn't exist reads the same, and asks nothing.
        not_found(a.head(&ObjectId::hash(b"nowhere").to_string()), "absent");
        assert_eq!(read_across_refusals(f), 0);

        // The other namespace's handle reads its own.
        let other = f.handle("team-b");
        assert_eq!(other.get_json(&b, "/x").unwrap(), json!("b's"));
        assert_eq!(other.head(b_prefix).unwrap(), f.b);
    });
}

#[test]
fn an_authorizer_can_let_a_handle_read_across() {
    each_backend(|f| {
        // A plain repository's handles allow everything, this included.
        let open = f.plain.scoped(caller("team-a")).unwrap();
        assert_eq!(open.get_json(&f.b.to_string(), "/x").unwrap(), json!("b's"));
        assert_eq!(open.head(&f.b.to_hex()[..12]).unwrap(), f.b);
        assert!(open.get_commit(&f.b).unwrap().is_some());

        // A guarded one that allows it records the question.
        let sink = Arc::new(MemoryAuditSink::new());
        let allowing = Repository::from_shared(Arc::clone(&f.storage))
            .guarded(Arc::new(AllowAll))
            .with_audit_sink(Arc::clone(&sink) as Arc<dyn AuditSink>);
        let a = allowing.scoped(caller("team-a")).unwrap();
        assert_eq!(a.head(&f.b.to_string()).unwrap(), f.b);
        let asked: Vec<_> = sink
            .drain()
            .into_iter()
            .filter(|e| e.action == Action::ReadAcross)
            .collect();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].target.namespace, ns("team-a"));
        assert_eq!(
            asked[0].target.id.as_deref(),
            Some(f.b.to_string().as_str())
        );
        assert!(matches!(asked[0].outcome, AuditOutcome::Allowed));
    });
}

#[test]
fn a_prefix_counts_only_the_namespaces_commits() {
    each_backend(|f| {
        // The shortest prefix of a's commit that no other commit of team-a
        // has, then commits in team-b until one of them shares it.
        let a_ids = [f.plain_in("team-a").log("main", 10).unwrap()]
            .concat()
            .into_iter()
            .map(|c| c.id.to_hex())
            .collect::<Vec<_>>();
        let hex = f.a.to_hex();
        let len = (1..=64)
            .find(|&n| a_ids.iter().filter(|id| id.starts_with(&hex[..n])).count() == 1)
            .unwrap();
        let prefix = &hex[..len];
        let b = f.plain_in("team-b");
        let mut i = 0;
        while !b
            .log("main", 1)
            .unwrap()
            .first()
            .is_some_and(|c| c.id.to_hex().starts_with(prefix))
        {
            b.set_json("main", "/i", &json!(i), opts("another"))
                .unwrap();
            i += 1;
            assert!(i < 20_000, "no commit of team-b shares {prefix}");
        }

        // A plain repository sees both (and any other commit of team-b's
        // that shares the prefix); the handle sees only its own.
        assert!(matches!(
            f.plain.head(prefix),
            Err(RepoError::AmbiguousCommitPrefix { count, .. }) if count >= 2
        ));
        assert_eq!(f.handle("team-a").head(prefix).unwrap(), f.a);
    });
}

// ---------------------------------------------------------------------------
// The index as refs move
// ---------------------------------------------------------------------------

#[test]
fn a_commit_a_ref_no_longer_reaches_still_resolves_for_its_namespace() {
    each_backend(|f| {
        // The first handle in a namespace builds its set; from then on, the
        // write path keeps it.
        let a = f.handle("team-a");
        a.branch("feature", "main").unwrap();
        let gone = a
            .set_json("feature", "/y", &json!("soon gone"), opts("y"))
            .unwrap();
        assert!(a.delete_branch("feature").unwrap());

        let by_id = a.head(&gone.to_string());
        if f.indexed() {
            assert_eq!(by_id.unwrap(), gone, "{:?}", f.backend);
        } else {
            // A walk finds only what a ref reaches now.
            not_found(by_id, "unindexed, after the branch went");
        }
        // Other namespaces never could.
        not_found(f.handle("team-b").head(&gone.to_string()), "team-b");
    });
}

#[test]
fn a_ref_moved_below_the_repository_is_caught_up_on_the_next_read() {
    each_backend(|f| {
        let a = f.handle("team-a");

        // A commit and a ref move the repository never saw: another build,
        // or sync, moving the ref.
        let c = CommitBuilder::new(
            f.storage
                .put_object(&agentstategraph_core::Object::string("raw"))
                .unwrap(),
            "agent/elsewhere",
            Authority::simple("elsewhere"),
            Intent::new(IntentCategory::Refine, "moved below"),
        )
        .parents(vec![f.a])
        .build();
        f.storage.put_commit(&c).unwrap();
        f.storage.set_ref(&ns("team-a"), "side", c.id).unwrap();

        assert_eq!(a.head(&c.id.to_string()).unwrap(), c.id);
        assert_eq!(a.head(&c.id.to_hex()[..14]).unwrap(), c.id);
        not_found(f.handle("team-b").head(&c.id.to_string()), "team-b");
    });
}

#[test]
fn a_namespace_made_again_doesnt_inherit_the_old_ones_commits() {
    each_backend(|f| {
        let old = f.plain_in("team-c");
        f.plain.create_namespace("team-c").unwrap();
        old.init().unwrap();
        let x = old
            .set_json("main", "/x", &json!("old"), opts("old"))
            .unwrap();
        assert_eq!(f.handle("team-c").head(&x.to_string()).unwrap(), x);

        assert!(f.plain.delete_namespace("team-c").unwrap());
        f.plain.create_namespace("team-c").unwrap();
        f.plain_in("team-c").init().unwrap();
        not_found(
            f.handle("team-c").head(&x.to_string()),
            "a new namespace of the same name",
        );
    });
}

// ---------------------------------------------------------------------------
// The control refs, epochs and history
// ---------------------------------------------------------------------------

#[test]
fn the_control_refs_cant_be_named() {
    let f = Fixture::new(Backend::Memory).unwrap();
    // Something on the control ref: an epoch is recorded there.
    let default = f.handle("default");
    f.plain.init().unwrap();
    default.create_epoch("e1", "an epoch", Vec::new()).unwrap();
    let control = f.plain.head("_control").unwrap();

    // Even a plain repository's handle, which allows everything.
    let open = f.plain.scoped(caller("default")).unwrap();
    for handle in [&default, &open] {
        let reserved = |r: Result<_, RepoError>, what: &str| {
            assert!(matches!(r, Err(RepoError::ReservedRef(_))), "{what}: {r:?}")
        };
        reserved(handle.get_json("_control", "/").map(|_| ()), "get_json");
        reserved(handle.head("_control-local").map(|_| ()), "head");
        reserved(handle.log("_control-pushlog", 5).map(|_| ()), "log");
        reserved(handle.diff("main", "_control").map(|_| ()), "diff");
        reserved(handle.branch("copy", "_control").map(|_| ()), "branch");
        reserved(
            handle
                .merge("_control", "main", opts("take it"))
                .map(|_| ()),
            "merge",
        );
    }
    // Nor by commit id: no namespace's refs reach a control commit.
    not_found(default.head(&control.to_string()), "by id");
    assert!(default.get_commit(&control).unwrap().is_none());
}

#[test]
fn epochs_are_the_namespaces_own() {
    let f = Fixture::new(Backend::Memory).unwrap();
    let a = f.handle("team-a");
    let b = f.handle("team-b");
    b.create_epoch("b-epoch", "b's", Vec::new()).unwrap();
    assert!(b.list_epochs().unwrap().iter().any(|e| e.id == "b-epoch"));
    assert_eq!(b.get_epoch("b-epoch").unwrap().id, "b-epoch");

    assert!(a.list_epochs().unwrap().is_empty());
    let missing = |r: Result<_, RepoError>, what: &str| {
        assert!(
            matches!(&r, Err(RepoError::RefNotFound(m)) if m.contains("epoch not found")),
            "{what}: {r:?}"
        )
    };
    missing(a.get_epoch("b-epoch").map(|_| ()), "get_epoch");
    missing(a.export_epoch("b-epoch").map(|_| ()), "export_epoch");
    missing(a.seal_epoch("b-epoch", "mine now"), "seal_epoch");
    missing(a.archive_epoch("b-epoch"), "archive_epoch");
    assert_eq!(
        b.get_epoch("b-epoch").unwrap().status,
        agentstategraph_core::EpochStatus::Active,
        "a's handle changed nothing"
    );
    b.seal_epoch("b-epoch", "done").unwrap();
}

#[test]
fn the_history_report_covers_only_the_namespace() {
    let f = Fixture::new(Backend::Sqlite).unwrap();
    // The history rollups attribute a commit to the namespace of the session
    // it was made in.
    for team in ["team-a", "team-b"] {
        let handle = f.handle(team);
        let session = handle
            .create_session("main", CreateSessionParams::default())
            .unwrap();
        let in_session = f
            .guarded
            .scoped(caller(team).with_session(session.id.clone()))
            .unwrap();
        in_session
            .set_json("main", "/y", &json!(team), opts(team))
            .unwrap();
    }
    let report = f
        .handle("team-a")
        .history_report("day", 10, true, false)
        .unwrap();
    assert_eq!(report["namespaces"], json!(["team-a"]), "{report}");
    assert_eq!(report["totals"]["commits"], json!(1));
    assert!(report.get("store_shape").is_none());
}
