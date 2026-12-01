//! The async facade (DESIGN.md Plan F t-006): calls run on tokio's blocking
//! pool, not on the calling task's worker. Needs the `async` feature:
//!
//! ```text
//! cargo test -p agentstategraph --features async --test async_repo
//! ```

#![cfg(feature = "async")]

use std::sync::Arc;

use agentstategraph::{AsyncRepository, CallContext, CommitOptions, Repository};
use agentstategraph_core::{IntentCategory, Namespace};
use agentstategraph_storage::MemoryStorage;
use serde_json::json;

fn repo() -> AsyncRepository {
    let repo = Repository::new(Box::new(MemoryStorage::new()));
    repo.init().unwrap();
    AsyncRepository::new(Arc::new(repo))
}

fn opts(d: &str) -> CommitOptions {
    CommitOptions::new("agent/async", IntentCategory::Refine, d)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn calls_run_and_answer() {
    let repo = repo();
    let commit = repo
        .set_json("main", "/x", json!({ "n": 1 }), opts("write"))
        .await
        .unwrap();
    assert_eq!(
        repo.get_json("main", "/x").await.unwrap(),
        json!({ "n": 1 })
    );
    assert_eq!(repo.log("main", 1).await.unwrap()[0].id, commit);
    let head = repo.run(|r| r.head("main")).await.unwrap();
    assert_eq!(head, commit);
    repo.delete("main", "/x", opts("remove")).await.unwrap();
    assert!(repo.get_json("main", "/x").await.is_err());
}

/// A call runs on the blocking pool, so a slow one doesn't hold up other
/// tasks on a single-threaded runtime.
#[tokio::test(flavor = "current_thread")]
async fn a_call_runs_off_the_reactor() {
    let repo = repo();
    let slow = repo.run(|_| {
        std::thread::sleep(std::time::Duration::from_millis(300));
        std::thread::current().name().map(str::to_string)
    });
    let quick = async {
        tokio::task::yield_now().await;
        std::time::Instant::now()
    };
    let started = std::time::Instant::now();
    let (thread, finished_quick) = tokio::join!(slow, quick);
    assert!(
        finished_quick.duration_since(started) < std::time::Duration::from_millis(200),
        "the quick task waited on the slow call"
    );
    assert_ne!(thread, std::thread::current().name().map(str::to_string));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scoped_handle_runs_off_the_reactor_too() {
    let repo = repo();
    repo.run(|r| r.create_namespace("team-a")).await.unwrap();
    let handle = repo
        .scoped(CallContext::new("agent/team-a").with_namespace(Namespace::new("team-a").unwrap()))
        .await
        .unwrap();
    handle.call("init", json!({})).await.unwrap();
    handle
        .set_json("main", "/x", json!("team data"), opts("write"))
        .await
        .unwrap();
    assert_eq!(
        handle.get_json("main", "/x").await.unwrap(),
        json!("team data")
    );
    let log = handle.call("log", json!({ "limit": 1 })).await.unwrap();
    assert_eq!(log[0]["agent_id"], "agent/team-a");
    assert!(
        repo.get_json("main", "/x").await.is_err(),
        "default doesn't see it"
    );
}

/// A panic in a call comes back to the task that awaited it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_resumes_in_the_caller() {
    let repo = repo();
    let caught = tokio::spawn(async move { repo.run(|_| -> () { panic!("boom") }).await }).await;
    let panic = caught.unwrap_err().into_panic();
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"boom"));
}
