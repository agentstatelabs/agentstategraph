//! Scoped handles in the wasm binding (DESIGN.md Plan F t-012): `scoped`
//! makes one caller's handle, and the methods that name a namespace act
//! through a handle for it rather than a fork per call.

#![cfg(target_arch = "wasm32")]

use agentstategraph_wasm::{WasmAgentStateGraph, WasmScopedRepository};

use wasm_bindgen_test::*;

fn team(asg: &WasmAgentStateGraph, name: &str) -> WasmScopedRepository {
    let context = serde_json::json!({
        "agent_id": format!("agent/{name}"),
        "principal": format!("human/{name}"),
        "namespace": name,
    });
    let handle = asg.scoped(&context.to_string()).expect("scoped");
    handle.call("init", None).expect("init");
    handle
}

#[wasm_bindgen_test]
fn a_handle_writes_in_its_namespace_as_its_caller() {
    let asg = WasmAgentStateGraph::new(Some("wasm-scoped-1".into())).expect("new");
    let a = team(&asg, "team-a");
    let commit = a
        .set(
            "/x",
            r#"{"error":"a value, not a failure"}"#,
            "write",
            None,
            None,
        )
        .expect("set");
    assert!(!commit.is_empty());
    assert_eq!(
        a.get("/x", None).expect("get"),
        r#"{"error":"a value, not a failure"}"#
    );
    let log: serde_json::Value =
        serde_json::from_str(&a.call("log", Some(r#"{"limit":1}"#.into())).expect("log")).unwrap();
    assert_eq!(log[0]["agent_id"], "agent/team-a");
    assert_eq!(log[0]["principal"], "human/team-a");

    let b = team(&asg, "team-b");
    let err = b.get("/x", None).unwrap_err();
    assert!(format!("{err:?}").contains("path_not_found"), "{err:?}");
    // The plain methods naming a namespace see the same state.
    assert_eq!(
        asg.get("/x", None, Some("team-a".into()))
            .expect("plain get"),
        r#"{"error":"a value, not a failure"}"#
    );
    a.delete("/x", "remove", None, None).expect("delete");
}

#[wasm_bindgen_test]
fn failures_carry_their_code() {
    let asg = WasmAgentStateGraph::new(Some("wasm-scoped-2".into())).expect("new");
    let handle = asg.scoped(r#"{"agent_id":"agent/x"}"#).expect("scoped");
    let err = handle.call("no.such", None).unwrap_err();
    assert!(format!("{err:?}").contains("invalid_operation"), "{err:?}");
    assert!(asg
        .scoped(r#"{"agent_id":"a","namespace":"not valid!"}"#)
        .is_err());
    assert!(WasmScopedRepository::operations().contains("spec.create"));
}

/// A speculation made in a namespace was lost with the fork made for the
/// call. Now the speculation calls find it by its handle id.
#[wasm_bindgen_test]
fn a_speculation_in_a_namespace_outlives_the_call() {
    let asg = WasmAgentStateGraph::new(Some("wasm-scoped-3".into())).expect("new");
    team(&asg, "team-a");
    let handle = asg
        .speculate(None, Some("try".into()), Some("team-a".into()))
        .expect("speculate");
    asg.spec_set(handle, "/tried", "1").expect("spec_set");
    asg.commit_speculation(handle, "Refine", "promote", None, None)
        .expect("commit");
    assert_eq!(
        asg.get("/tried", None, Some("team-a".into())).expect("get"),
        "1"
    );
    assert!(asg.get("/tried", None, None).is_err());
}
