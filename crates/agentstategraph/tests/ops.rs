//! The JSON operation set the bindings share (DESIGN.md Plan F t-012).

use agentstategraph::{CallContext, Repository, ops};
use agentstategraph_core::Namespace;
use agentstategraph_storage::MemoryStorage;
use serde_json::{Value, json};

fn handle() -> (Repository, agentstategraph::ScopedRepo) {
    let repo = Repository::new(Box::new(MemoryStorage::new()));
    repo.init().unwrap();
    let handle = repo
        .scoped(CallContext::new("agent/ops").with_namespace(Namespace::new("team-a").unwrap()))
        .unwrap();
    ops::call(&handle, "init", &json!({})).unwrap();
    (repo, handle)
}

/// Every listed operation is one `call` knows: none answers "unknown
/// operation", whatever it makes of an empty request.
#[test]
fn every_listed_operation_is_dispatched() {
    let (_repo, handle) = handle();
    for operation in ops::OPERATIONS {
        if let Err(e) = ops::call(&handle, operation, &json!({})) {
            assert!(
                !e.to_string().contains("unknown operation"),
                "{operation} isn't dispatched"
            );
        }
    }
    let unknown = ops::call(&handle, "no.such", &json!({})).unwrap_err();
    assert!(unknown.to_string().contains("unknown operation"));
}

#[test]
fn replies_wrap_results_and_errors() {
    let (_repo, handle) = handle();
    let written = ops::reply(ops::call(
        &handle,
        "set",
        &json!({ "path": "/x", "value": {"error": "data"}, "description": "write" }),
    ));
    assert!(written["ok"]["commit"].is_string(), "{written}");
    assert_eq!(
        ops::reply(ops::call(&handle, "get", &json!({ "path": "/x" }))),
        json!({ "ok": { "error": "data" } })
    );
    let missing = ops::reply(ops::call(&handle, "get", &json!({ "path": "/nope" })));
    assert_eq!(missing["code"], "path_not_found", "{missing}");
    assert!(missing.get("ok").is_none());
    let bad = ops::reply(ops::call(&handle, "get", &json!("not an object")));
    assert_eq!(bad["code"], "invalid_operation");
}

/// A merge that conflicts answers with the conflicts.
#[test]
fn a_merge_conflict_carries_its_conflicts() {
    let (_repo, handle) = handle();
    let set = |reference: &str, value: Value| {
        ops::call(
            &handle,
            "set",
            &json!({ "ref": reference, "path": "/x", "value": value, "description": "write" }),
        )
        .unwrap();
    };
    set("main", json!(0));
    ops::call(&handle, "branch.create", &json!({ "name": "side" })).unwrap();
    set("main", json!(1));
    set("side", json!(2));
    let reply = ops::reply(ops::call(
        &handle,
        "merge",
        &json!({ "source": "side", "description": "merge" }),
    ));
    assert_eq!(reply["code"], "merge_conflict", "{reply}");
    assert!(reply["conflicts"].as_array().is_some_and(|c| !c.is_empty()));
}

/// The context reads every field, and refuses one it can't read.
#[test]
fn contexts_read_from_json() {
    let context = ops::context_from_json(&json!({
        "agent_id": "agent/x", "principal": "human/y", "namespace": "team-a",
        "device": "laptop", "request_id": "r-1", "groups": ["g"],
        "attributes": { "level": 3 },
    }))
    .unwrap();
    assert_eq!(context.principal(), "human/y");
    assert_eq!(
        context.namespace.as_ref().map(|n| n.as_str()),
        Some("team-a")
    );
    assert_eq!(context.groups, ["g"]);
    assert_eq!(context.attributes["level"], json!(3));
    for bad in [
        json!({}),
        json!("agent/x"),
        json!({ "agent_id": "a", "groups": "g" }),
        json!({ "agent_id": "a", "namespace": "not valid!" }),
    ] {
        assert!(ops::context_from_json(&bad).is_err(), "{bad}");
    }
}

/// Audit events come out as the same JSON in every binding.
#[test]
fn audit_events_read_as_json() {
    use agentstategraph::{AuditSink, MemoryAuditSink, OwnNamespaceOnly};
    use std::sync::Arc;

    let storage: Arc<dyn agentstategraph_storage::Storage + Send + Sync> =
        Arc::new(MemoryStorage::new());
    let plain = Repository::from_shared(Arc::clone(&storage));
    plain.init().unwrap();
    // A commit in another namespace.
    let other = plain
        .scoped(CallContext::new("agent/b").with_namespace(Namespace::new("team-b").unwrap()))
        .unwrap();
    ops::call(&other, "init", &json!({})).unwrap();
    let elsewhere = ops::call(
        &other,
        "set",
        &json!({ "path": "/y", "value": 2, "description": "theirs" }),
    )
    .unwrap()["commit"]
        .as_str()
        .unwrap()
        .to_string();
    let sink = Arc::new(MemoryAuditSink::bounded(10));
    let guarded = Repository::from_shared(storage)
        .guarded(Arc::new(OwnNamespaceOnly))
        .with_audit_sink(Arc::clone(&sink) as Arc<dyn AuditSink>);
    let handle = guarded
        .scoped(
            CallContext::new("agent/a")
                .with_principal("human/alice")
                .with_request_id("r-1"),
        )
        .unwrap();
    let written = ops::call(
        &handle,
        "set",
        &json!({ "path": "/x", "value": 1, "description": "write" }),
    )
    .unwrap();
    // Another namespace's commit: refused as reading across.
    assert_eq!(
        ops::call(&handle, "commit.get", &json!({ "id": elsewhere })).unwrap(),
        Value::Null
    );

    let drained = ops::audit_drain_json(&sink);
    assert_eq!(drained["dropped"], 0);
    let events = drained["events"].as_array().unwrap();
    assert_eq!(events[0]["operation"], "set_json");
    assert_eq!(events[0]["action"], "write");
    assert_eq!(
        events[0]["target"],
        json!({ "namespace": "default", "ref": "main", "path": "/x", "id": null })
    );
    assert_eq!(events[0]["context"]["agent_id"], "agent/a");
    assert_eq!(events[0]["context"]["principal"], "human/alice");
    assert_eq!(events[0]["context"]["request_id"], "r-1");
    assert_eq!(events[0]["decision"], json!({ "kind": "allow" }));
    assert_eq!(events[0]["outcome"], json!({ "kind": "allowed" }));
    assert_eq!(
        events[1]["outcome"],
        json!({ "kind": "succeeded", "commit": written["commit"] })
    );
    assert!(events[0]["at"].as_str().is_some_and(|t| t.contains('T')));
    let across = events
        .iter()
        .find(|e| e["action"] == "read_across")
        .expect("the refusal is recorded");
    assert_eq!(across["decision"]["kind"], "deny");
    assert_eq!(across["outcome"]["kind"], "denied");
    assert_eq!(across["target"]["id"], elsewhere);
    assert!(
        ops::audit_drain_json(&sink)["events"]
            .as_array()
            .unwrap()
            .is_empty(),
        "a drain takes them"
    );
}
