//! What merge-base and the epoch-seal check cost on a long history
//! (DESIGN.md Plan F t-006). Run by hand:
//!
//! ```text
//! ASG_BENCH_COMMITS=100000 cargo test -p agentstategraph --release \
//!     --test host_perf_bench -- --ignored --nocapture
//! ```
//!
//! Postgres runs too when `TEST_DATABASE_URL` is set.

use std::sync::Arc;
use std::time::Instant;

use agentstategraph::Repository;
use agentstategraph_core::{
    Authority, CommitBuilder, Intent, IntentCategory, Namespace, Object, ObjectId,
};
use agentstategraph_storage::{SqliteStorage, Storage};

fn commits() -> usize {
    std::env::var("ASG_BENCH_COMMITS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20_000)
}

/// A chain of `n` commits on main, with branches `left` and `right` of
/// five commits each from its head.
fn build(storage: &Arc<dyn Storage + Send + Sync>, n: usize) -> ObjectId {
    let root = storage.put_object(&Object::string("bench")).unwrap();
    let ns = Namespace::default_ns();
    let commit = |tag: String, parent: Option<ObjectId>| {
        let mut b = CommitBuilder::new(
            root,
            "agent/bench",
            Authority::simple("bench"),
            Intent::new(IntentCategory::Refine, tag),
        );
        if let Some(p) = parent {
            b = b.parents(vec![p]);
        }
        let c = b.build();
        storage.put_commit(&c).unwrap();
        c.id
    };
    let mut head = None;
    for i in 0..n {
        head = Some(commit(format!("c{i}"), head));
    }
    let head = head.unwrap();
    storage.set_ref(&ns, "main", head).unwrap();
    for side in ["left", "right"] {
        let mut tip = head;
        for i in 0..5 {
            tip = commit(format!("{side}{i}"), Some(tip));
        }
        storage.set_ref(&ns, side, tip).unwrap();
    }
    head
}

fn bench(label: &str, storage: Arc<dyn Storage + Send + Sync>, n: usize) {
    let t = Instant::now();
    let head = build(&storage, n);
    eprintln!("[{label}] built {n} commits in {:?}", t.elapsed());
    let repo = Repository::from_shared(Arc::clone(&storage));

    let t = Instant::now();
    let base = repo.merge_base("left", "right").unwrap();
    assert_eq!(base, head);
    eprintln!(
        "[{label}] merge_base of two 5-commit branches, first (fills generations): {:?}",
        t.elapsed()
    );
    let t = Instant::now();
    assert_eq!(repo.merge_base("left", "right").unwrap(), head);
    eprintln!("[{label}] merge_base again: {:?}", t.elapsed());

    // A sealed epoch, then what a rewind of main pays.
    repo.create_epoch("e", "bench", vec![]).unwrap();
    let t = Instant::now();
    repo.seal_epoch("e", "sealed").unwrap();
    eprintln!("[{label}] seal_epoch: {:?}", t.elapsed());
    let parent = storage.get_commit(&head).unwrap().unwrap().parents[0];
    let t = Instant::now();
    let violations = repo.check_epoch_seal_violations(&parent).unwrap();
    assert_eq!(violations.len(), 1);
    eprintln!(
        "[{label}] full seal check (check_epoch_seal_violations): {:?}",
        t.elapsed()
    );
    for attempt in ["first (indexes the seal)", "again"] {
        let t = Instant::now();
        let refused = repo.set_ref("main", parent);
        assert!(
            matches!(
                refused,
                Err(agentstategraph::RepoError::EpochSealViolated { .. })
            ),
            "{refused:?}"
        );
        eprintln!(
            "[{label}] refused rewind of main by one commit, {attempt}: {:?}",
            t.elapsed()
        );
    }
}

#[test]
#[ignore = "a benchmark: run by hand, see the module docs"]
fn merge_base_and_seal_check_on_a_long_history() {
    let n = commits();
    let dir = std::env::temp_dir().join(format!("asg-host-perf-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    bench(
        "sqlite",
        Arc::new(SqliteStorage::open(dir.join("store.db")).unwrap()),
        n,
    );
    let _ = std::fs::remove_dir_all(&dir);

    if let Some(url) = std::env::var("TEST_DATABASE_URL")
        .ok()
        .filter(|u| !u.is_empty())
    {
        let tenant = format!("host-perf-{}", uuid::Uuid::new_v4().simple());
        bench(
            "postgres",
            Arc::new(
                agentstategraph_storage::PostgresStorage::connect_tenant_blocking(&url, &tenant, 4)
                    .unwrap(),
            ),
            n,
        );
    }
}
