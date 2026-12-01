//! Commit generations and the walks they bound (DESIGN.md Plan F t-006).
//!
//! The bounded walks must give the answers the full walks give: the same
//! merge base, tie-break included, and the same seal violations for a move
//! that orphans sealed commits. Each case builds the same commits in a store
//! that keeps generations and the sealed-commit index and in one that keeps
//! neither, and compares. SQLite and Postgres (with `TEST_DATABASE_URL`) run
//! against the plain memory store too.

use std::sync::Arc;

use agentstategraph::{RepoError, Repository};
use agentstategraph_core::{
    Authority, CommitBuilder, Intent, IntentCategory, Namespace, Object, ObjectId,
};
use agentstategraph_storage::{MemoryStorage, SqliteStorage, Storage};

/// The backends that keep generations and the index, each beside a plain
/// memory store that keeps neither.
fn stores() -> Vec<(&'static str, Arc<dyn Storage + Send + Sync>)> {
    let mut out: Vec<(&'static str, Arc<dyn Storage + Send + Sync>)> = vec![
        ("memory", Arc::new(MemoryStorage::new())),
        ("sqlite", Arc::new(SqliteStorage::in_memory().unwrap())),
    ];
    if let Some(url) = std::env::var("TEST_DATABASE_URL")
        .ok()
        .filter(|u| !u.is_empty())
    {
        let tenant = format!("generations-{}", uuid::Uuid::new_v4().simple());
        out.push((
            "postgres",
            Arc::new(
                agentstategraph_storage::PostgresStorage::connect_tenant_blocking(&url, &tenant, 2)
                    .unwrap(),
            ),
        ));
    }
    out
}

/// A graph of commits written to every store given, by name.
struct Graph {
    stores: Vec<Arc<dyn Storage + Send + Sync>>,
    root: Vec<ObjectId>,
    ids: std::collections::HashMap<String, ObjectId>,
}

impl Graph {
    fn new(stores: Vec<Arc<dyn Storage + Send + Sync>>) -> Self {
        let root = stores
            .iter()
            .map(|s| s.put_object(&Object::string("tree")).unwrap())
            .collect();
        Self {
            stores,
            root,
            ids: Default::default(),
        }
    }

    /// Commit `name` with `parents` (by name) in every store.
    fn commit(&mut self, name: &str, parents: &[&str]) -> ObjectId {
        let parents: Vec<ObjectId> = parents.iter().map(|p| self.ids[*p]).collect();
        // Built once: a commit's id covers its time, so each store gets the
        // same commit.
        let c = CommitBuilder::new(
            self.root[0],
            "agent/graph",
            Authority::simple("graph"),
            Intent::new(IntentCategory::Refine, name),
        )
        .parents(parents)
        .build();
        for store in &self.stores {
            store.put_commit(&c).unwrap();
        }
        self.ids.insert(name.to_string(), c.id);
        c.id
    }

    fn set_ref(&self, name: &str, commit: &str) {
        for store in &self.stores {
            store
                .set_ref(&Namespace::default_ns(), name, self.ids[commit])
                .unwrap();
        }
    }
}

fn plain() -> Arc<dyn Storage + Send + Sync> {
    Arc::new(MemoryStorage::without_host_indexes())
}

/// A small deterministic pseudo-random generator, so a failure repeats.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self, below: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 33) as usize) % below
    }
}

/// On random graphs with merges (criss-crosses among them), the walk in
/// generation order finds the merge base the full search finds, for every
/// pair of commits it's asked about.
#[test]
fn the_bounded_merge_base_matches_the_full_search() {
    for (label, store) in stores() {
        let plain = plain();
        let mut graph = Graph::new(vec![Arc::clone(&store), Arc::clone(&plain)]);
        let mut rng = Lcg(7);
        let mut names: Vec<String> = Vec::new();
        for i in 0..120 {
            let name = format!("c{i}");
            let parents: Vec<String> = match (names.len(), rng.next(4)) {
                (0, _) => vec![],
                (n, 0) if n > 1 => {
                    let a = rng.next(n);
                    let mut b = rng.next(n);
                    if a == b {
                        b = (b + 1) % n;
                    }
                    vec![names[a].clone(), names[b].clone()]
                }
                (n, _) => vec![names[n - 1 - rng.next(n.min(6))].clone()],
            };
            let refs: Vec<&str> = parents.iter().map(String::as_str).collect();
            graph.commit(&name, &refs);
            names.push(name);
        }
        let bounded = Repository::from_shared(Arc::clone(&store));
        let full = Repository::from_shared(Arc::clone(&plain));
        for _ in 0..200 {
            let (a, b) = (&names[rng.next(names.len())], &names[rng.next(names.len())]);
            graph.set_ref("a", a);
            graph.set_ref("b", b);
            let found = bounded.merge_base("a", "b");
            let expected = full.merge_base("a", "b");
            match (&found, &expected) {
                (Ok(x), Ok(y)) => assert_eq!(x, y, "[{label}] merge base of {a} and {b}"),
                (Err(RepoError::RefNotFound(_)), Err(RepoError::RefNotFound(_))) => {}
                _ => panic!("[{label}] {a} and {b}: {found:?} against {expected:?}"),
            }
        }
    }
}

/// Generations are stored for commits whose whole history the store holds,
/// and not for a commit above one it doesn't hold (a shallow boundary),
/// whose own history could raise them.
#[test]
fn generations_are_stored_only_over_a_whole_history() {
    for (label, store) in stores() {
        let mut graph = Graph::new(vec![Arc::clone(&store)]);
        graph.commit("root", &[]);
        graph.commit("one", &["root"]);
        graph.commit("two", &["one"]);
        graph.commit("side", &["one"]);
        graph.set_ref("main", "two");
        graph.set_ref("side", "side");
        let repo = Repository::from_shared(Arc::clone(&store));
        assert_eq!(repo.merge_base("main", "side").unwrap(), graph.ids["one"]);
        let stored = store
            .commit_generations(&[graph.ids["root"], graph.ids["one"], graph.ids["two"]])
            .unwrap();
        assert_eq!(stored, [Some(0), Some(1), Some(2)], "[{label}]");

        // A commit whose parent the store doesn't hold.
        let absent = ObjectId::hash(b"a commit this store never got");
        let tree = store.put_object(&Object::string("tree")).unwrap();
        let above = CommitBuilder::new(
            tree,
            "agent/graph",
            Authority::simple("graph"),
            Intent::new(IntentCategory::Refine, "above the boundary"),
        )
        .parents(vec![absent])
        .build();
        store.put_commit(&above).unwrap();
        store
            .set_ref(&Namespace::default_ns(), "shallow", above.id)
            .unwrap();
        assert!(
            repo.merge_base("shallow", "main").is_err(),
            "[{label}] unrelated"
        );
        assert_eq!(
            store.commit_generations(&[above.id]).unwrap(),
            [None],
            "[{label}] a generation over a missing commit was stored"
        );
    }
}

/// A rewind of main that orphans sealed commits is refused, naming the same
/// epoch and commits the full check names. One that orphans only commits
/// made after the seal goes through.
#[test]
fn the_bounded_seal_check_matches_the_full_check() {
    for (label, store) in stores() {
        let plain = plain();
        let mut graph = Graph::new(vec![Arc::clone(&store), Arc::clone(&plain)]);
        graph.commit("c0", &[]);
        for i in 1..30 {
            graph.commit(&format!("c{i}"), &[&format!("c{}", i - 1)]);
        }
        graph.set_ref("main", "c20");
        let repos: Vec<Repository> = [&store, &plain]
            .into_iter()
            .map(|s| Repository::from_shared(Arc::clone(s)))
            .collect();
        for repo in &repos {
            repo.create_epoch("sealed-at-20", "work", vec![]).unwrap();
            repo.seal_epoch("sealed-at-20", "done").unwrap();
        }
        // Main moves on past the seal, then back.
        graph.set_ref("main", "c29");
        let rewind = |repo: &Repository, to: &str| repo.set_ref("main", graph.ids[to]);
        for repo in &repos {
            // Back to c25: only commits after the seal go.
            rewind(repo, "c25").expect("a rewind past only unsealed commits");
        }
        let results: Vec<_> = repos.iter().map(|repo| rewind(repo, "c15")).collect();
        for result in &results {
            match result {
                Err(RepoError::EpochSealViolated {
                    epoch_id,
                    unreachable_commits,
                }) => {
                    assert_eq!(epoch_id, "sealed-at-20", "[{label}]");
                    let mut expected: Vec<ObjectId> =
                        (16..=20).map(|i| graph.ids[&format!("c{i}")]).collect();
                    expected.sort();
                    let mut got = unreachable_commits.clone();
                    got.sort();
                    assert_eq!(got, expected, "[{label}]");
                }
                other => panic!("[{label}] expected a seal violation, got {other:?}"),
            }
        }
    }
}
