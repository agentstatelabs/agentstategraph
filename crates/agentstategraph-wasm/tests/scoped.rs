//! Scoped handles in the wasm binding (DESIGN.md Plan F t-012): `scoped`
//! makes one caller's handle, and the methods that name a namespace act
//! through a handle for it rather than a fork per call. `guarded` makes
//! checked handles (DESIGN.md Plan F, "checked handles in the bindings").

#![cfg(target_arch = "wasm32")]

use agentstategraph_wasm::{WasmAgentStateGraph, WasmPolicyStore, WasmScopedRepository};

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

/// A guarded own-namespace handle reads another namespace's commits as not
/// found, where a plain one reads them.
#[wasm_bindgen_test]
fn an_own_namespace_handle_cant_read_across() {
    let asg = WasmAgentStateGraph::new(Some("wasm-scoped-4".into())).expect("new");
    let a = team(&asg, "team-a");
    let commit = a.set("/x", "1", "write", None, None).expect("set");
    let plain_b = team(&asg, "team-b");
    assert_eq!(plain_b.get("/x", Some(commit.clone())).expect("plain"), "1");

    let guarded = asg
        .guarded(r#"{"authorizer":"own_namespace"}"#)
        .expect("guarded");
    assert_eq!(guarded.authorizer(), "own_namespace");
    let b = guarded
        .scoped(r#"{"agent_id":"agent/team-b","namespace":"team-b"}"#)
        .expect("scoped");
    b.set("/y", "2", "write", None, None).expect("own write");
    let err = b.get("/x", Some(commit.clone())).unwrap_err();
    assert!(format!("{err:?}").contains("commit_not_found"), "{err:?}");
    let request = serde_json::json!({ "id": commit }).to_string();
    assert_eq!(
        b.call("commit.get", Some(request)).expect("commit.get"),
        "null"
    );
    assert!(
        guarded.audit_drain().is_err(),
        "audit is off unless asked for"
    );
}

const TEAM_A_CEDAR: &str = r#"permit(principal in Group::"team-a", action in [Action::"read", Action::"write"], resource) when { context.situation.namespace == "team-a" };"#;

/// A guarded policy handle is judged by the store's ratified Cedar
/// policies, and its decisions are recorded.
#[wasm_bindgen_test]
fn a_policy_handle_follows_stored_cedar_policies_and_is_audited() {
    let asg = WasmAgentStateGraph::new(Some("wasm-scoped-5".into())).expect("new");
    team(&asg, "team-a");
    let store = WasmPolicyStore::new(&asg, "/policies", "host");
    let policy = serde_json::json!({
        "path": "scoped/team-a", "version": 1, "situation": "scoped calls",
        "situation_selector": { "kind": "always" }, "severity": "low",
        "proposed_by": "wasm-test",
        "proposed_at": "2026-01-01T00:00:00Z", "active_from": "2026-01-01T00:00:00Z",
        "external_evaluator": {
            "kind": "cedar", "source": { "kind": "inline", "body": TEAM_A_CEDAR },
        },
    });
    store.propose("main", &policy.to_string()).expect("propose");
    store
        .ratify("main", "scoped/team-a", "human/root", "for the test")
        .expect("ratify");

    let guarded = asg
        .guarded(r#"{"authorizer":"policy","audit":true}"#)
        .expect("guarded");
    let member = guarded
        .scoped(r#"{"agent_id":"agent/alice","namespace":"team-a","groups":["team-a"]}"#)
        .expect("member");
    let outsider = guarded
        .scoped(r#"{"agent_id":"agent/mallory","namespace":"team-a","groups":["team-b"]}"#)
        .expect("outsider");
    member
        .set("/x", "1", "write", None, None)
        .expect("member write");
    let err = outsider.set("/x", "2", "write", None, None).unwrap_err();
    assert!(format!("{err:?}").contains("denied"), "{err:?}");

    let drained: serde_json::Value =
        serde_json::from_str(&guarded.audit_drain().expect("drain")).unwrap();
    assert_eq!(drained["dropped"], 0);
    let seen: Vec<String> = drained["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            format!(
                "{} {} {}",
                e["context"]["agent_id"].as_str().unwrap_or_default(),
                e["operation"].as_str().unwrap_or_default(),
                e["outcome"]["kind"].as_str().unwrap_or_default()
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            "agent/alice set_json allowed",
            "agent/alice set_json succeeded",
            "agent/mallory set_json denied",
        ]
    );
    let again: serde_json::Value =
        serde_json::from_str(&guarded.audit_drain().expect("drain")).unwrap();
    assert!(again["events"].as_array().unwrap().is_empty());
}

#[wasm_bindgen_test]
fn guard_options_are_checked() {
    let asg = WasmAgentStateGraph::new(Some("wasm-scoped-6".into())).expect("new");
    for bad in [
        "not json",
        r#"{}"#,
        r#"{"authorizer":"everyone"}"#,
        r#"{"authorizer":"own_namespace","policy_ref":"main"}"#,
        r#"{"authorizer":"own_namespace","audit_capacity":5}"#,
        r#"{"authorizer":"policy","policy_prefix":"/elsewhere"}"#,
    ] {
        assert!(asg.guarded(bad).is_err(), "{bad}");
    }
}
