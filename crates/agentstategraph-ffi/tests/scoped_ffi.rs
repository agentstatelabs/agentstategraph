//! Scoped handles through the C ABI (DESIGN.md Plan F t-012):
//! `agentstategraph_scoped` makes one caller's handle from a JSON context,
//! and `agentstategraph_scoped_call` runs the shared operation set on it.

use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::ptr;

use agentstategraph_ffi::*;
use serde_json::{json, Value};

fn text(out: *mut c_char) -> String {
    assert!(!out.is_null());
    let text = unsafe { CStr::from_ptr(out).to_string_lossy().into_owned() };
    agentstategraph_free_string(out);
    text
}

fn scoped(repo: *mut SgRepo, context: Value) -> Result<*mut SgScoped, String> {
    let context = CString::new(context.to_string()).unwrap();
    let mut error: *mut c_char = ptr::null_mut();
    let handle = agentstategraph_scoped(repo, context.as_ptr(), &mut error);
    if handle.is_null() {
        Err(text(error))
    } else {
        assert!(error.is_null());
        Ok(handle)
    }
}

/// The reply to `operation`, as `Ok(result)` or `Err((code, message))`.
fn call(handle: *mut SgScoped, operation: &str, request: Value) -> Result<Value, (String, String)> {
    let op = CString::new(operation).unwrap();
    let body = CString::new(request.to_string()).unwrap();
    let reply: Value = serde_json::from_str(&text(agentstategraph_scoped_call(
        handle,
        op.as_ptr(),
        body.as_ptr(),
    )))
    .unwrap();
    match reply.get("ok") {
        Some(ok) => Ok(ok.clone()),
        None => Err((
            reply["code"].as_str().unwrap_or_default().to_string(),
            reply["error"].as_str().unwrap_or_default().to_string(),
        )),
    }
}

fn plain_get(repo: *mut SgRepo, path: &str) -> Option<Value> {
    let (r, p) = (CString::new("main").unwrap(), CString::new(path).unwrap());
    let out = agentstategraph_get(repo, r.as_ptr(), p.as_ptr());
    if out.is_null() {
        return None;
    }
    let value: Value = serde_json::from_str(&text(out)).ok()?;
    (value.get("error").is_none()).then_some(value)
}

fn team(repo: *mut SgRepo, name: &str) -> *mut SgScoped {
    let handle = scoped(
        repo,
        json!({
            "agent_id": format!("agent/{name}"),
            "principal": format!("human/{name}"),
            "namespace": name,
            "device": "laptop-1",
        }),
    )
    .unwrap();
    call(handle, "init", json!({})).unwrap();
    handle
}

#[test]
fn a_handle_writes_in_its_namespace_as_its_caller() {
    let repo = agentstategraph_new_memory();
    let a = team(repo, "team-a");
    let written = call(
        a,
        "set",
        json!({
            "path": "/x",
            "value": {"error": "a value, not a failure"},
            "description": "write",
            "agent_id": "agent/spoofed",
        }),
    )
    .unwrap();
    assert!(written["commit"].is_string(), "{written}");
    assert_eq!(
        call(a, "get", json!({ "path": "/x" })).unwrap(),
        json!({"error": "a value, not a failure"}),
        "a stored value with an error key comes back under ok"
    );
    let log = call(a, "log", json!({ "limit": 1 })).unwrap();
    assert_eq!(log[0]["agent_id"], "agent/team-a");
    assert_eq!(log[0]["principal"], "human/team-a");
    assert!(plain_get(repo, "/x").is_none(), "default doesn't see it");

    let context = call(a, "context", json!({})).unwrap();
    assert_eq!(context["namespace"], "team-a");
    assert_eq!(context["device"], "laptop-1");

    // Another namespace's handle doesn't see team-a's branches. A plain
    // repository's handles may read across namespaces by commit id, as
    // plain calls can (DESIGN.md Plan F t-005): only an authorizer refusing
    // `ReadAcross` stops that, as a guarded repository's do (below).
    let b = team(repo, "team-b");
    assert!(call(b, "get", json!({ "path": "/x" })).is_err());
    let commit = written["commit"].as_str().unwrap();
    assert!(call(b, "get", json!({ "ref": commit, "path": "/x" })).is_ok());

    agentstategraph_scoped_free(a);
    agentstategraph_scoped_free(b);
    agentstategraph_free(repo);
}

#[test]
fn speculations_taints_and_epochs_go_through_the_handle() {
    let repo = agentstategraph_new_memory();
    let a = team(repo, "team-a");
    let spec = call(a, "spec.create", json!({ "label": "try" })).unwrap()["handle"].clone();
    call(
        a,
        "spec.set",
        json!({ "handle": spec, "path": "/tried", "value": 1 }),
    )
    .unwrap();
    call(
        a,
        "spec.commit",
        json!({ "handle": spec, "description": "promote" }),
    )
    .unwrap();
    assert_eq!(
        call(a, "get", json!({ "path": "/tried" })).unwrap(),
        json!(1)
    );

    let taint = call(
        a,
        "taint.apply",
        json!({ "path": "/locked", "name": "frozen", "effect": "block", "reason": "test" }),
    )
    .unwrap();
    assert!(taint["id"].is_string());
    let (code, _) = call(
        a,
        "set",
        json!({ "path": "/locked/x", "value": 1, "description": "write" }),
    )
    .unwrap_err();
    assert_eq!(code, "taint_blocked");
    let b = team(repo, "team-b");
    call(
        b,
        "set",
        json!({ "path": "/locked/x", "value": 1, "description": "team-b isn't frozen" }),
    )
    .unwrap();
    assert_eq!(
        call(b, "taint.list", json!({})).unwrap(),
        json!([]),
        "team-b doesn't see team-a's taint"
    );
    call(
        a,
        "taint.remove",
        json!({ "path": "/locked", "name": "frozen", "reason": "done" }),
    )
    .unwrap();

    call(
        a,
        "epoch.create",
        json!({ "id": "e-1", "description": "work" }),
    )
    .unwrap();
    assert_eq!(call(a, "epoch.list", json!({})).unwrap()[0]["id"], "e-1");
    assert!(call(b, "epoch.get", json!({ "id": "e-1" })).is_err());

    agentstategraph_scoped_free(a);
    agentstategraph_scoped_free(b);
    agentstategraph_free(repo);
}

#[test]
fn a_context_that_doesnt_hold_is_refused_with_a_reason() {
    let repo = agentstategraph_new_memory();
    let refused = |context: Value| scoped(repo, context).unwrap_err();
    assert!(refused(json!({})).contains("agent_id"));
    assert!(refused(json!({ "agent_id": "a", "namespace": "not valid!" })).contains("namespace"));
    let expired = refused(json!({
        "agent_id": "agent/x",
        "principal": "human/y",
        "delegation": [{
            "from": "human/y", "to": "agent/x", "scope": "Wildcard",
            "granted_at": "2020-01-01T00:00:00Z", "expires": "2020-01-02T00:00:00Z",
        }],
    }));
    assert!(expired.contains("expired"), "{expired}");

    let context = CString::new("not json").unwrap();
    assert!(agentstategraph_scoped(repo, context.as_ptr(), ptr::null_mut()).is_null());
    agentstategraph_free(repo);
}

#[test]
fn bad_calls_answer_with_an_error_and_a_code() {
    let repo = agentstategraph_new_memory();
    let handle = scoped(repo, json!({ "agent_id": "agent/x" })).unwrap();
    let (code, message) = call(handle, "no.such", json!({})).unwrap_err();
    assert_eq!(code, "invalid_operation");
    assert!(message.contains("no.such"));
    let (code, message) = call(handle, "set", json!({ "value": 1 })).unwrap_err();
    assert_eq!(code, "invalid_operation");
    assert!(message.contains("path"));
    // A `migrate` category is no capability: /_meta stays refused.
    let (code, _) = call(
        handle,
        "set",
        json!({ "path": "/_meta/x", "value": 1, "category": "migrate", "description": "sneak" }),
    )
    .unwrap_err();
    assert_eq!(code, "reserved_path");

    let operations: Vec<String> =
        serde_json::from_str(&text(agentstategraph_scoped_operations())).unwrap();
    assert_eq!(operations, agentstategraph::ops::OPERATIONS);
    agentstategraph_scoped_free(handle);
    agentstategraph_free(repo);
}

// ---------------------------------------------------------------------------
// Guarded repositories: checked handles
// ---------------------------------------------------------------------------

fn guarded(repo: *mut SgRepo, options: Value) -> Result<*mut SgGuarded, String> {
    let options = CString::new(options.to_string()).unwrap();
    let mut error: *mut c_char = ptr::null_mut();
    let guarded = agentstategraph_guarded(repo, options.as_ptr(), &mut error);
    if guarded.is_null() {
        Err(text(error))
    } else {
        assert!(error.is_null());
        Ok(guarded)
    }
}

fn guarded_scoped(guarded: *mut SgGuarded, context: Value) -> *mut SgScoped {
    let context = CString::new(context.to_string()).unwrap();
    let mut error: *mut c_char = ptr::null_mut();
    let handle = agentstategraph_guarded_scoped(guarded, context.as_ptr(), &mut error);
    assert!(!handle.is_null(), "{}", text(error));
    handle
}

fn drain(guarded: *mut SgGuarded) -> Value {
    serde_json::from_str(&text(agentstategraph_guarded_audit_drain(guarded))).unwrap()
}

/// Members of team-a may read and write in it; nothing else is allowed.
const TEAM_A_CEDAR: &str = r#"permit(principal in Group::"team-a", action in [Action::"read", Action::"write"], resource) when { context.situation.namespace == "team-a" };"#;

fn cedar_policy() -> Value {
    json!({
        "path": "scoped/team-a", "version": 1, "situation": "scoped calls",
        "situation_selector": {"kind": "always"},
        "allow": [], "deny": [], "require_approval": [], "triggers": [], "required_fields": [],
        "severity": "low", "proposed_by": "test",
        "proposed_at": "2026-01-01T00:00:00Z", "active_from": "2026-01-01T00:00:00Z",
        "external_evaluator": {"kind": "cedar", "source": {"kind": "inline", "body": TEAM_A_CEDAR}},
    })
}

#[test]
fn an_own_namespace_handle_cant_read_across() {
    let repo = agentstategraph_new_memory();
    let a = team(repo, "team-a");
    let written = call(
        a,
        "set",
        json!({ "path": "/x", "value": 1, "description": "write" }),
    )
    .unwrap();
    let commit = written["commit"].as_str().unwrap();

    let g = guarded(repo, json!({ "authorizer": "own_namespace" })).unwrap();
    let b = guarded_scoped(
        g,
        json!({ "agent_id": "agent/team-b", "namespace": "team-b" }),
    );
    call(b, "init", json!({})).unwrap();
    call(
        b,
        "set",
        json!({ "path": "/y", "value": 2, "description": "write" }),
    )
    .unwrap();
    let (code, _) = call(b, "get", json!({ "ref": commit, "path": "/x" })).unwrap_err();
    assert_eq!(code, "commit_not_found");
    assert_eq!(
        call(b, "commit.get", json!({ "id": commit })).unwrap(),
        Value::Null
    );
    // Audit is off unless asked for.
    assert_eq!(drain(g)["code"], "invalid_operation");

    agentstategraph_scoped_free(a);
    agentstategraph_scoped_free(b);
    agentstategraph_guarded_free(g);
    agentstategraph_free(repo);
}

#[test]
fn a_policy_handle_follows_stored_cedar_policies_and_is_audited() {
    let repo = agentstategraph_new_memory();
    agentstategraph_scoped_free(team(repo, "team-a"));
    let (r, prefix, agent) = (
        CString::new("main").unwrap(),
        CString::new("/policies").unwrap(),
        CString::new("host").unwrap(),
    );
    let store = agentstategraph_policy_store_new(repo, prefix.as_ptr(), agent.as_ptr());
    let policy = CString::new(cedar_policy().to_string()).unwrap();
    text(agentstategraph_policy_propose(
        store,
        r.as_ptr(),
        policy.as_ptr(),
    ));
    let (path, who, why) = (
        CString::new("scoped/team-a").unwrap(),
        CString::new("human/root").unwrap(),
        CString::new("for the test").unwrap(),
    );
    let ratified = text(agentstategraph_policy_ratify(
        store,
        r.as_ptr(),
        path.as_ptr(),
        who.as_ptr(),
        why.as_ptr(),
    ));
    assert!(!ratified.contains("\"error\""), "{ratified}");

    let g = guarded(repo, json!({ "authorizer": "policy", "audit": true })).unwrap();
    let member = guarded_scoped(
        g,
        json!({ "agent_id": "agent/alice", "namespace": "team-a", "groups": ["team-a"] }),
    );
    let outsider = guarded_scoped(
        g,
        json!({ "agent_id": "agent/mallory", "namespace": "team-a", "groups": ["team-b"] }),
    );
    let set = json!({ "path": "/x", "value": 1, "description": "write" });
    assert!(call(member, "set", set.clone()).unwrap()["commit"].is_string());
    let (code, message) = call(outsider, "set", set).unwrap_err();
    assert_eq!(code, "denied", "{message}");

    let drained = drain(g);
    let events = drained["ok"]["events"].as_array().unwrap();
    let seen: Vec<(&str, &str, &str)> = events
        .iter()
        .map(|e| {
            (
                e["context"]["agent_id"].as_str().unwrap(),
                e["operation"].as_str().unwrap(),
                e["outcome"]["kind"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            ("agent/alice", "set_json", "allowed"),
            ("agent/alice", "set_json", "succeeded"),
            ("agent/mallory", "set_json", "denied"),
        ]
    );
    assert_eq!(drained["ok"]["dropped"], 0);
    assert!(drain(g)["ok"]["events"].as_array().unwrap().is_empty());

    agentstategraph_scoped_free(member);
    agentstategraph_scoped_free(outsider);
    agentstategraph_guarded_free(g);
    agentstategraph_policy_store_free(store);
    agentstategraph_free(repo);
}

#[test]
fn guard_options_are_checked() {
    let repo = agentstategraph_new_memory();
    assert!(guarded(repo, json!({})).unwrap_err().contains("authorizer"));
    assert!(guarded(
        repo,
        json!({ "authorizer": "own_namespace", "audti": true })
    )
    .unwrap_err()
    .contains("unknown guard option"));
    let options = CString::new("not json").unwrap();
    assert!(agentstategraph_guarded(repo, options.as_ptr(), ptr::null_mut()).is_null());
    assert!(agentstategraph_guarded(ptr::null(), options.as_ptr(), ptr::null_mut()).is_null());
    let context = CString::new(r#"{"agent_id":"a"}"#).unwrap();
    assert!(
        agentstategraph_guarded_scoped(ptr::null(), context.as_ptr(), ptr::null_mut()).is_null()
    );
    let g = guarded(repo, json!({ "authorizer": "own_namespace" })).unwrap();
    let mut error: *mut c_char = ptr::null_mut();
    let bad = CString::new(r#"{"agent_id":"a","namespace":"not valid!"}"#).unwrap();
    assert!(agentstategraph_guarded_scoped(g, bad.as_ptr(), &mut error).is_null());
    assert!(text(error).contains("namespace"));
    agentstategraph_guarded_free(g);
    agentstategraph_guarded_free(ptr::null_mut());
    agentstategraph_free(repo);
}
