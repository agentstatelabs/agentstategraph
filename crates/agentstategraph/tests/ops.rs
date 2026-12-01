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
