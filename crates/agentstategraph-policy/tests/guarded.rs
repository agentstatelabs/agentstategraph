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
    allowing("scoped/team-a", "team-a", &["read", "write", "branch"])
}

/// A policy at `path` that allows `actions` in `namespace`.
fn allowing(path: &str, namespace: &str, actions: &[&str]) -> Policy {
    Policy {
        path: path.into(),
        version: 0,
        situation: format!("{namespace}'s own namespace"),
        situation_selector: Selector::Eq {
            key: "namespace".into(),
            value: namespace.into(),
        },
        allow: actions
            .iter()
            .map(|action| AuthorizedAction {
                action: (*action).into(),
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
    ratify_on(repo, "main", policy);
}

fn ratify_on(repo: &Arc<Repository>, ref_name: &str, policy: Policy) {
    let store = PolicyStore::new(Arc::clone(repo), "/policies", "host");
    let path = policy.path.clone();
    store.propose(ref_name, policy).unwrap();
    store
        .ratify(ref_name, &path, "human/root", "for the test")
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

/// With a `policy_ref` other than `main`, a handle in the namespace the
/// policies are read from can't delete that ref or create a branch by its
/// name, even where the policies allow both: it can't rewind the policies
/// it's judged by to an older commit. Other branches work as the policies
/// say, and so does a branch of that name in another namespace.
#[test]
fn handles_cant_move_the_policy_ref() {
    let repo = repo();
    plain_team(&repo, "team-a");
    repo.branch("policies", "main").unwrap();
    // Callers in the default namespace may read, write, branch and delete
    // branches. A later policy lets team-a do the same in its own.
    let everything = ["read", "write", "branch", "delete_ref"];
    ratify_on(
        &repo,
        "policies",
        allowing("scoped/default", "default", &everything),
    );
    let older = repo.head("policies").unwrap();
    ratify_on(
        &repo,
        "policies",
        allowing("scoped/team-a", "team-a", &everything),
    );
    let current = repo.head("policies").unwrap();

    let guarded = Guarded::from_json(
        &repo,
        &json!({ "authorizer": "policy", "policy_ref": "policies" }),
        None,
    )
    .unwrap();
    // No namespace: the default one, where the policies are read from.
    let caller = ops::context_from_json(&json!({
        "agent_id": "agent/caller",
        "principal": "human/caller",
    }))
    .unwrap();
    let handle = guarded.scoped(caller).unwrap();

    let refused = |reply: Value| {
        assert_eq!(reply["code"], "denied", "{reply}");
        assert!(
            reply["error"]
                .as_str()
                .unwrap()
                .contains("'policies' holds the policies"),
            "{reply}"
        );
    };
    refused(call(
        &handle,
        "branch.delete",
        json!({ "name": "policies" }),
    ));
    refused(call(
        &handle,
        "branch.create",
        json!({ "name": "policies", "from": older.to_string() }),
    ));
    assert_eq!(repo.head("policies").unwrap(), current);

    // Other branches work, one made from the policy ref included, and the
    // policy ref takes writes outside /policies like any branch.
    let made = call(
        &handle,
        "branch.create",
        json!({ "name": "feature", "from": "policies" }),
    );
    assert_eq!(made["ok"]["commit"], current.to_string(), "{made}");
    assert_eq!(
        call(&handle, "branch.delete", json!({ "name": "feature" }))["ok"]["deleted"],
        true
    );
    let written = call(
        &handle,
        "set",
        json!({ "ref": "policies", "path": "/x", "value": 1, "description": "write" }),
    );
    assert!(written["ok"]["commit"].is_string(), "{written}");

    // team-a's own `policies` branch isn't the one the policies are read
    // from, so its handles may delete and re-create it.
    let a = guarded.scoped(team("team-a")).unwrap();
    let made = call(
        &a,
        "branch.create",
        json!({ "name": "policies", "from": "main" }),
    );
    assert!(made["ok"]["commit"].is_string(), "{made}");
    assert_eq!(
        call(&a, "branch.delete", json!({ "name": "policies" }))["ok"]["deleted"],
        true
    );
    assert!(call(&a, "branch.create", json!({ "name": "policies" }))["ok"]["commit"].is_string());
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
