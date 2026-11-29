//! What a reachability walk costs, against a point lookup (DESIGN.md Plan F
//! t-005). Run by hand:
//!
//! ```text
//! ASG_BENCH_COMMITS=100000 cargo test -p agentstategraph-storage --release \
//!     --features postgres --test namespace_walk_bench -- --ignored --nocapture
//! ```
//!
//! Postgres runs too when `TEST_DATABASE_URL` is set.

use std::time::Instant;

use agentstategraph_core::{Authority, CommitBuilder, Intent, IntentCategory, Namespace, Object};
use agentstategraph_storage::{CommitStore, ObjectStore, RefStore, SqliteStorage};

fn commits() -> usize {
    std::env::var("ASG_BENCH_COMMITS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20_000)
}

fn bench<S: ObjectStore + CommitStore + RefStore>(label: &str, store: &S, n: usize) {
    let root = store.put_object(&Object::string("bench")).unwrap();
    let ns = Namespace::default_ns();
    let start = Instant::now();
    let mut parent = None;
    let mut ids = Vec::with_capacity(n);
    for i in 0..n {
        let mut b = CommitBuilder::new(
            root,
            "agent/bench",
            Authority::simple("bench"),
            Intent::new(IntentCategory::Refine, format!("c{i}")),
        );
        if let Some(p) = parent {
            b = b.parents(vec![p]);
        }
        let c = b.build();
        store.put_commit(&c).unwrap();
        parent = Some(c.id);
        ids.push(c.id);
    }
    let head = parent.unwrap();
    store.set_ref(&ns, "main", head).unwrap();
    eprintln!("[{label}] built {n} commits in {:?}", start.elapsed());

    let t = Instant::now();
    let walk = store.list_commits_dag(&head, usize::MAX).unwrap();
    assert_eq!(walk.commits.len(), n);
    eprintln!(
        "[{label}] full walk (a miss, or a hit at the root): {:?}",
        t.elapsed()
    );

    let t = Instant::now();
    let walk = store.list_commits_dag(&head, n / 2).unwrap();
    assert_eq!(walk.commits.len(), n / 2);
    eprintln!("[{label}] walk to depth {}: {:?}", n / 2, t.elapsed());

    let t = Instant::now();
    let all = store.all_commit_ids().unwrap();
    let prefix = ids[n / 3].to_hex()[..8].to_string();
    let hits = all
        .iter()
        .filter(|id| id.to_hex().starts_with(&prefix))
        .count();
    assert!(hits >= 1);
    eprintln!(
        "[{label}] today's prefix scan (all_commit_ids): {:?}",
        t.elapsed()
    );

    let t = Instant::now();
    let rounds = 1000;
    for id in ids.iter().step_by((n / rounds).max(1)).take(rounds) {
        assert!(store.has_commit(id).unwrap());
    }
    eprintln!(
        "[{label}] point lookup (has_commit), per call: {:?}",
        t.elapsed() / rounds as u32
    );

    // The namespace commit index: filling it, then the lookups a scoped
    // resolution makes.
    let t = Instant::now();
    store.namespace_index_add(&ns, &ids, true).unwrap();
    eprintln!("[{label}] index: add {n} commits: {:?}", t.elapsed());
    let t = Instant::now();
    for id in ids.iter().step_by((n / rounds).max(1)).take(rounds) {
        assert!(
            store
                .namespace_index_missing(&ns, &[*id])
                .unwrap()
                .is_empty()
        );
    }
    eprintln!(
        "[{label}] index: lookup by id, per call: {:?}",
        t.elapsed() / rounds as u32
    );
    let t = Instant::now();
    let found = store
        .namespace_index_prefix(&ns, &prefix, usize::MAX)
        .unwrap();
    assert_eq!(found.len(), hits);
    eprintln!("[{label}] index: lookup by prefix: {:?}", t.elapsed());
}

#[test]
#[ignore = "a benchmark, run by hand"]
fn walk_against_lookup_sqlite() {
    let dir = std::env::temp_dir().join(format!("asg-walk-bench-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = SqliteStorage::open(dir.join("bench.db")).unwrap();
    eprintln!();
    bench("sqlite", &store, commits());
    drop(store);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(feature = "postgres")]
#[test]
#[ignore = "a benchmark, run by hand"]
fn walk_against_lookup_postgres() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skip: TEST_DATABASE_URL not set");
        return;
    };
    let tenant = format!("walk-bench-{}", uuid::Uuid::new_v4().simple());
    let store = agentstategraph_storage::PostgresStorage::connect_tenant_blocking(&url, &tenant, 4)
        .unwrap();
    eprintln!();
    bench("postgres", &store, commits());
}
