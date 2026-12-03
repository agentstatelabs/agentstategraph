//! A binding's guarded repository judging by stored Cedar policies, with
//! the registry `registry()` gives (DESIGN.md Plan F, "checked handles in
//! the bindings").

use std::sync::Arc;

use agentstategraph::{Repository, ScopedRepo, ops};
use agentstategraph_policy::{
    EvaluatorSource, ExternalEvaluatorRef, Guarded, Policy, PolicyStore, Selector, Severity,
};
use agentstategraph_storage::MemoryStorage;
use chrono::Utc;
use serde_json::{Value, json};

const TEAMS: &str = r#"
    @id("members")
    permit(principal, action in [Action::"read", Action::"write"], resource)
        when { principal in Group::"team-a" && context.situation.namespace == "team-a" };
"#;

fn cedar_policy() -> Policy {
    Policy {
        path: "scoped/cedar".into(),
        version: 0,
        situation: "scoped calls".into(),
        situation_selector: Selector::Always,
        allow: vec![],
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
        external_evaluator: Some(ExternalEvaluatorRef::Cedar {
            source: EvaluatorSource::Inline { body: TEAMS.into() },
        }),
    }
}

fn handle(guarded: &Guarded, name: &str, groups: &[&str]) -> ScopedRepo {
    guarded
        .scoped_json(&json!({
            "agent_id": format!("agent/{name}"),
            "namespace": "team-a",
            "groups": groups,
        }))
        .unwrap()
}

fn write(handle: &ScopedRepo) -> Value {
    ops::reply(ops::call(
        handle,
        "set",
        &json!({ "path": "/x", "value": 1, "description": "write" }),
    ))
}

#[test]
fn stored_cedar_policies_judge_a_guarded_repositorys_handles() {
    let repo = Arc::new(Repository::new(Box::new(MemoryStorage::new())));
    repo.init().unwrap();
    repo.scoped(
        agentstategraph::CallContext::new("host")
            .with_namespace(agentstategraph_core::Namespace::new("team-a").unwrap()),
    )
    .unwrap()
    .init()
    .unwrap();
    let store = PolicyStore::new(Arc::clone(&repo), "/policies", "host")
        .with_external_evaluators(agentstategraph_policy_cedar::registry());
    store.propose("main", cedar_policy()).unwrap();
    store
        .ratify("main", "scoped/cedar", "human/root", "for the test")
        .unwrap();

    let options = json!({ "authorizer": "policy" });
    let guarded = Guarded::from_json(
        &repo,
        &options,
        Some(agentstategraph_policy_cedar::registry()),
    )
    .unwrap();
    assert!(write(&handle(&guarded, "alice", &["team-a"]))["ok"]["commit"].is_string());
    let refused = write(&handle(&guarded, "mallory", &["team-b"]));
    assert_eq!(refused["code"], "denied", "{refused}");

    // Without Cedar registered, the Cedar policy is skipped as not
    // matching, and nothing else allows the write.
    let without = Guarded::from_json(&repo, &options, None).unwrap();
    assert_eq!(
        write(&handle(&without, "alice", &["team-a"]))["code"],
        "denied"
    );
}
