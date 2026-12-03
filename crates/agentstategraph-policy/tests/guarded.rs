//! Guarded repositories from JSON options, as the C ABI and the bindings
//! open them (DESIGN.md Plan F, "checked handles in the bindings").

use std::sync::Arc;

use agentstategraph::{CallContext, Repository, ScopedRepo, ops};
use agentstategraph_policy::{AuthorizedAction, Guarded, Policy, PolicyStore, Selector, Severity};
use agentstategraph_storage::MemoryStorage;
use chrono::Utc;
use serde_json::{Value, json};

fn repo() -> Arc<Repository> {
    let repo = Arc::new(Repository::new(Box::new(MemoryStorage::new())));
    repo.init().unwrap();
    repo
}

/// A plain handle for `name`'s team, in its namespace, initialized.
fn plain_team(repo: &Repository, name: &str) -> ScopedRepo {
    let handle = repo.scoped(team(name)).unwrap();
    handle.init().unwrap();
    handle
}

fn team(name: &str) -> CallContext {
    ops::context_from_json(&json!({
        "agent_id": format!("agent/{name}"),
        "principal": format!("human/{name}"),
        "namespace": name,
        "groups": [name],
    }))
    .unwrap()
}

fn call(handle: &ScopedRepo, operation: &str, request: Value) -> Value {
    ops::reply(ops::call(handle, operation, &request))
}

fn write(handle: &ScopedRepo, path: &str) -> Value {
    call(
        handle,
        "set",
        json!({ "path": path, "value": 1, "description": "write" }),
    )
}

#[test]
fn options_are_checked() {
    let repo = repo();
    let refused = |options: Value| {
        Guarded::from_json(&repo, &options, None)
            .map(|_| ())
            .unwrap_err()
            .to_string()
    };
    assert!(refused(json!({})).contains("authorizer"));
    assert!(refused(Value::Null).contains("authorizer"));
    assert!(refused(json!({ "authorizer": "everyone" })).contains("unknown authorizer"));
    assert!(
        refused(json!({ "authorizer": "own_namespace", "authoriser": "x" }))
            .contains("unknown guard option: authoriser")
    );
    assert!(
        refused(json!({ "authorizer": "own_namespace", "policy_ref": "main" }))
            .contains("goes only with")
    );
    assert!(
        refused(json!({ "authorizer": "own_namespace", "audit_capacity": 5 }))
            .contains("goes only with \"audit\": true")
    );
    assert!(
        refused(json!({ "authorizer": "own_namespace", "audit": true, "audit_capacity": 0 }))
            .contains("positive integer")
    );
    assert!(
        refused(json!({ "authorizer": "own_namespace", "audit": true, "audit_mode": "maybe" }))
            .contains("unknown audit_mode")
    );
    assert!(
        refused(json!({ "authorizer": "own_namespace", "audit": "yes" })).contains("true or false")
    );
    // The policies must stay where no handle can write.
    assert!(
        refused(json!({ "authorizer": "policy", "policy_prefix": "/rules" }))
            .contains("policy_prefix")
    );
    let ok = Guarded::from_json(
        &repo,
        &json!({ "authorizer": "policy", "policy_prefix": "/policies/team-a" }),
        None,
    )
    .unwrap();
    assert_eq!(ok.authorizer(), "policy");
    assert!(!ok.records_audit());
}

/// `own_namespace` handles do their own namespace's work, and can't read
/// another's commits by id.
#[test]
fn own_namespace_handles_stay_home() {
    let repo = repo();
    let a = plain_team(&repo, "team-a");
    let theirs = write(&a, "/x")["ok"]["commit"]
        .as_str()
        .unwrap()
        .to_string();
    // A plain handle in team-b may read team-a's commit by id.
    let plain_b = plain_team(&repo, "team-b");
    assert!(call(&plain_b, "get", json!({ "ref": theirs, "path": "/x" }))["ok"].is_number());

    let guarded =
        Guarded::from_json(&repo, &json!({ "authorizer": "own_namespace" }), None).unwrap();
    let b = guarded.scoped(team("team-b")).unwrap();
    assert!(write(&b, "/y")["ok"]["commit"].is_string());
    assert_eq!(
        call(&b, "get", json!({ "ref": theirs, "path": "/x" }))["code"],
        "commit_not_found"
    );
    assert_eq!(
        call(&b, "commit.get", json!({ "id": theirs }))["ok"],
        Value::Null
    );
    assert!(
        guarded
            .audit_drain()
            .unwrap_err()
            .to_string()
            .contains("no audit"),
        "audit is off unless asked for"
    );
}

/// Members of team-a may read, write and branch in it.
fn team_a_policy() -> Policy {
    Policy {
        path: "scoped/team-a".into(),
        version: 0,
        situation: "team-a's own namespace".into(),
        situation_selector: Selector::Eq {
            key: "namespace".into(),
            value: "team-a".into(),
        },
        allow: ["read", "write", "branch"]
            .into_iter()
            .map(|action| AuthorizedAction {
                action: action.into(),
                condition: None,
                preconditions: vec![],
            })
            .collect(),
        deny: vec![],
        require_approval: vec![],
        procedure: None,
        triggers: vec![],
        required_fields: vec![],
        severity: Severity::Low,
        proposed_by: String::new(),
        proposed_at: Utc::now(),
        ratified_by: None,
        ratified_at: None,
        ratification_reasoning: None,
        active_from: Utc::now(),
        expires_at: None,
        supersedes: None,
        signature: None,
        tenant_id: None,
        external_evaluator: None,
    }
}

fn ratify(repo: &Arc<Repository>, policy: Policy) {
    let store = PolicyStore::new(Arc::clone(repo), "/policies", "host");
    let path = policy.path.clone();
    store.propose("main", policy).unwrap();
    store
        .ratify("main", &path, "human/root", "for the test")
        .unwrap();
}

/// `policy` handles do what the store's ratified policies allow, and are
/// refused the rest, which is recorded.
#[test]
fn policy_handles_follow_the_stores_policies() {
    let repo = repo();
    plain_team(&repo, "team-a");
    plain_team(&repo, "team-b");
    ratify(&repo, team_a_policy());

    let guarded = Guarded::from_json(
        &repo,
        &json!({ "authorizer": "policy", "audit": true }),
        None,
    )
    .unwrap();
    let a = guarded.scoped(team("team-a")).unwrap();
    let written = write(&a, "/x");
    assert!(written["ok"]["commit"].is_string(), "{written}");
    assert_eq!(call(&a, "get", json!({ "path": "/x" }))["ok"], 1);
    // Nothing allows a merge or admin work, so they're refused.
    assert_eq!(call(&a, "namespace.list", json!({}))["code"], "denied");

    let b = guarded.scoped(team("team-b")).unwrap();
    let refused = write(&b, "/x");
    assert_eq!(refused["code"], "denied", "{refused}");
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("no policy allows write")
    );

    let drained = guarded.audit_drain().unwrap();
    let events = drained["events"].as_array().unwrap();
    let kinds: Vec<(&str, &str)> = events
        .iter()
        .map(|e| {
            (
                e["operation"].as_str().unwrap(),
                e["outcome"]["kind"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        kinds,
        [
            ("set_json", "allowed"),
            ("set_json", "succeeded"),
            ("get_json", "allowed"),
            ("list_namespaces", "denied"),
            ("set_json", "denied"),
        ]
    );
    assert_eq!(events[4]["context"]["agent_id"], "agent/team-b");
    assert_eq!(drained["dropped"], 0);

    // With allow_unmatched, what no policy decides is allowed.
    let open = Guarded::from_json(
        &repo,
        &json!({ "authorizer": "policy", "allow_unmatched": true }),
        None,
    )
    .unwrap();
    let b = open.scoped(team("team-b")).unwrap();
    assert!(write(&b, "/x")["ok"]["commit"].is_string());
    // And no handle can change the policies it's judged by.
    assert_eq!(
        write(&b, "/policies/scoped/team-a")["code"],
        "reserved_path"
    );
}

/// A full audit buffer stops allowed operations until the host drains it,
/// unless audit is best effort.
#[test]
fn a_full_audit_buffer_waits_for_a_drain() {
    let repo = repo();
    let guarded = Guarded::from_json(
        &repo,
        &json!({ "authorizer": "own_namespace", "audit": true, "audit_capacity": 2 }),
        None,
    )
    .unwrap();
    let handle = guarded.scoped(team("default")).unwrap();
    assert!(call(&handle, "head", json!({}))["ok"].is_object());
    assert!(call(&handle, "head", json!({}))["ok"].is_object());
    assert_eq!(call(&handle, "head", json!({}))["code"], "audit_failed");
    let drained = guarded.audit_drain().unwrap();
    assert_eq!(drained["events"].as_array().unwrap().len(), 2);
    assert_eq!(drained["dropped"], 1);
    assert!(call(&handle, "head", json!({}))["ok"].is_object());

    let best_effort = Guarded::from_json(
        &repo,
        &json!({
            "authorizer": "own_namespace", "audit": true, "audit_capacity": 1,
            "audit_mode": "best_effort",
        }),
        None,
    )
    .unwrap();
    let handle = best_effort.scoped(team("default")).unwrap();
    for _ in 0..3 {
        assert!(call(&handle, "head", json!({}))["ok"].is_object());
    }
    let drained = best_effort.audit_drain().unwrap();
    assert_eq!(drained["events"].as_array().unwrap().len(), 1);
    assert_eq!(drained["dropped"], 2);
}
