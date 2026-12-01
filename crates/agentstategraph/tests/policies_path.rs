//! A scoped handle can't change `/policies` (DESIGN.md Plan F t-004): the
//! policies an authorizer judges a caller by change only through the policy
//! store, which the host runs on a plain repository. Every way a handle
//! changes state is covered, since the check is on the commit. Plain calls
//! are unchanged.

use std::sync::Arc;

use agentstategraph::{CallContext, CommitOptions, POLICIES_PATH, RepoError, Repository};
use agentstategraph_core::IntentCategory;
use agentstategraph_storage::{MemoryStorage, Storage};
use serde_json::json;

fn opts(d: &str) -> CommitOptions {
    CommitOptions::new("agent/a", IntentCategory::Refine, d)
}

fn reserved<T: std::fmt::Debug>(r: Result<T, RepoError>, what: &str) {
    assert!(
        matches!(&r, Err(RepoError::ReservedPath(p)) if p.starts_with(POLICIES_PATH)),
        "{what}: {r:?}"
    );
}

/// A store whose main has a policy, written by a plain call.
fn store() -> (Repository, Arc<dyn Storage + Send + Sync>) {
    let storage: Arc<dyn Storage + Send + Sync> = Arc::new(MemoryStorage::new());
    let plain = Repository::from_shared(Arc::clone(&storage));
    plain.init().unwrap();
    plain
        .set_json(
            "main",
            "/policies/p/_meta",
            &json!({ "v": 1 }),
            CommitOptions::new("host", IntentCategory::PolicyPropose, "propose"),
        )
        .unwrap();
    plain
        .set_json("main", "/data", &json!({ "k": 1 }), opts("data"))
        .unwrap();
    (plain, storage)
}

#[test]
fn a_handle_cant_change_policies_any_way() {
    let (plain, _) = store();
    let h = plain.scoped(CallContext::new("agent/a")).unwrap();
    let before = plain.head("main").unwrap();

    reserved(
        h.set_json("main", "/policies/p/_meta", &json!({ "v": 2 }), opts("w")),
        "a write under /policies",
    );
    reserved(
        h.set_json(
            "main",
            "/policies/q/_meta",
            &json!({}),
            CommitOptions::new("agent/a", IntentCategory::PolicyRatify, "claims"),
        ),
        "a write with a policy intent",
    );
    reserved(h.delete("main", "/policies/p", opts("drop")), "a delete");
    reserved(
        h.set_json("main", "/", &json!({ "data": { "k": 1 } }), opts("root")),
        "a write at the root that drops them",
    );

    // A branch where a plain call changed them, merged by the handle.
    plain.branch("edited", "main").unwrap();
    plain
        .set_json(
            "edited",
            "/policies/p/_meta",
            &json!({ "v": 9 }),
            CommitOptions::new("host", IntentCategory::PolicySupersede, "edit"),
        )
        .unwrap();
    reserved(
        h.merge("edited", "main", opts("m")),
        "a merge that brings them",
    );

    // A speculation can stage a change, but not commit it.
    let spec = h.speculate("main", None).unwrap();
    h.spec_set_json(spec, "/policies/p/_meta", &json!({ "v": 3 }))
        .unwrap();
    reserved(h.commit_speculation(spec, opts("spec")), "a speculation");

    assert_eq!(plain.head("main").unwrap(), before, "nothing landed");
    assert_eq!(
        plain.get_json("main", "/policies/p/_meta").unwrap(),
        json!({ "v": 1 })
    );
}

#[test]
fn a_handle_works_beside_them_and_reads_them() {
    let (plain, _) = store();
    let h = plain.scoped(CallContext::new("agent/a")).unwrap();
    assert_eq!(
        h.get_json("main", "/policies/p/_meta").unwrap(),
        json!({ "v": 1 })
    );
    h.set_json("main", "/data/k", &json!(2), opts("k")).unwrap();
    h.set_json(
        "main",
        "/",
        &json!({ "data": { "k": 3 }, "policies": { "p": { "_meta": { "v": 1 } } } }),
        opts("root, policies as they are"),
    )
    .unwrap();
    // A merge that leaves them alone.
    h.branch("side", "main").unwrap();
    h.set_json("side", "/other", &json!(true), opts("o"))
        .unwrap();
    h.merge("side", "main", opts("m")).unwrap();
    assert_eq!(h.get_json("main", "/other").unwrap(), json!(true));
}

#[test]
fn plain_calls_are_unchanged() {
    let (plain, _) = store();
    plain
        .set_json(
            "main",
            "/policies/p/_meta",
            &json!({ "v": 2 }),
            opts("plain"),
        )
        .unwrap();
    plain.delete("main", "/policies", opts("drop")).unwrap();
    plain.branch("x", "main").unwrap();
    plain
        .set_json("x", "/policies/r", &json!(1), opts("again"))
        .unwrap();
    plain.merge("x", "main", opts("m")).unwrap();
    assert_eq!(plain.get_json("main", "/policies/r").unwrap(), json!(1));
}
