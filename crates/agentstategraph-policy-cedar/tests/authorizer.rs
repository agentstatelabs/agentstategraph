//! A repository guarded by a `PolicyAuthorizer` over the policy store, with
//! Cedar evaluated in-process (DESIGN.md Plan F t-004): each scoped call is
//! judged by the ratified policies on the store's ref, from the caller's
//! groups, principal and attributes and the call's namespace, ref and path.

use std::sync::Arc;

use agentstategraph::{
    AuditOutcome, AuditSink, CallContext, CommitOptions, GuardedRepository, MemoryAuditSink,
    RepoError, Repository,
};
use agentstategraph_core::{IntentCategory, Namespace};
use agentstategraph_policy::{
    ApprovalRule, AuthorizedAction, EvaluatorSource, ExternalEvaluatorRef,
    ExternalEvaluatorRegistry, FallbackAction, Policy, PolicyAuthorizer, PolicyStore, Selector,
    Severity,
};
use agentstategraph_policy_cedar::CedarEvaluator;
use agentstategraph_storage::{MemoryStorage, Storage};
use chrono::Utc;
use serde_json::json;

const POLICY_REF: &str = "main";

/// Members of a namespace's group may read and write in it; anyone in
/// `readers` may read anywhere; `admin` needs `admins`.
const TEAMS: &str = r#"
    @id("members")
    permit(principal, action in [Action::"read", Action::"write", Action::"branch"], resource)
        when { principal in Group::"team-a" && context.situation.namespace == "team-a" };
    @id("readers")
    permit(principal in Group::"readers", action == Action::"read", resource);
    @id("admins-only")
    forbid(principal, action == Action::"admin", resource)
        unless { principal in Group::"admins" };
    @id("admins")
    permit(principal in Group::"admins", action == Action::"admin", resource);
"#;

struct Fixture {
    policies: PolicyStore,
    guarded: GuardedRepository,
    sink: Arc<MemoryAuditSink>,
}

fn cedar(path: &str, body: &str) -> Policy {
    Policy {
        external_evaluator: Some(ExternalEvaluatorRef::Cedar {
            source: EvaluatorSource::Inline { body: body.into() },
        }),
        ..local(path)
    }
}

fn local(path: &str) -> Policy {
    Policy {
        path: path.into(),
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
        external_evaluator: None,
    }
}

impl Fixture {
    fn new() -> Self {
        Self::with(|authorizer| authorizer)
    }

    fn with(configure: impl FnOnce(PolicyAuthorizer) -> PolicyAuthorizer) -> Self {
        let storage: Arc<dyn Storage + Send + Sync> = Arc::new(MemoryStorage::new());
        let plain = Arc::new(Repository::from_shared(Arc::clone(&storage)));
        plain.init().unwrap();
        for team in ["team-a", "team-b"] {
            plain.create_namespace(team).unwrap();
            plain
                .fork_namespace(Namespace::new(team).unwrap())
                .init()
                .unwrap();
        }
        let mut registry = ExternalEvaluatorRegistry::new();
        registry.register(Arc::new(CedarEvaluator::new()));
        let registry = Arc::new(registry);
        // The host's store, on a plain repository: one to change the
        // policies, one for the authorizer to read them.
        let store = || {
            PolicyStore::new(Arc::clone(&plain), "/policies", "host")
                .with_external_evaluators(Arc::clone(&registry))
        };
        let sink = Arc::new(MemoryAuditSink::new());
        let authorizer = configure(PolicyAuthorizer::new(store(), POLICY_REF));
        let guarded = Repository::from_shared(storage)
            .guarded(Arc::new(authorizer))
            .with_audit_sink(Arc::clone(&sink) as Arc<dyn AuditSink>);
        Self {
            policies: store(),
            guarded,
            sink,
        }
    }

    /// Propose and ratify `policy`, as the host does.
    fn ratify(&self, policy: Policy) {
        let path = policy.path.clone();
        self.policies.propose(POLICY_REF, policy).unwrap();
        self.policies
            .ratify(POLICY_REF, &path, "human/root", "for the test")
            .unwrap();
    }
}

fn caller(agent: &str, groups: &[&str], namespace: &str) -> CallContext {
    CallContext::new(agent)
        .with_principal(format!("human/{agent}"))
        .with_groups(groups.iter().copied())
        .with_namespace(Namespace::new(namespace).unwrap())
}

fn opts(d: &str) -> CommitOptions {
    CommitOptions::new("agent", IntentCategory::Refine, d)
}

fn denied<T: std::fmt::Debug>(r: Result<T, RepoError>, needle: &str) {
    match r {
        Err(RepoError::Denied { reason, .. }) => {
            assert!(reason.contains(needle), "{reason:?} doesn't say {needle:?}")
        }
        other => panic!("expected Denied ({needle}), got {other:?}"),
    }
}

#[test]
fn groups_and_namespaces_decide_each_call() {
    let f = Fixture::new();
    f.ratify(cedar("authz/teams", TEAMS));

    // A member of team-a works in team-a.
    let alice = f
        .guarded
        .scoped(caller("alice", &["team-a"], "team-a"))
        .unwrap();
    alice.set_json("main", "/x", &json!(1), opts("x")).unwrap();
    assert_eq!(alice.get_json("main", "/x").unwrap(), json!(1));
    alice.branch("feature", "main").unwrap();
    denied(
        alice.merge("feature", "main", opts("m")),
        "no policy allows merge",
    );

    // Not in team-b, and not a reader.
    let in_b = f
        .guarded
        .scoped(caller("alice", &["team-a"], "team-b"))
        .unwrap();
    denied(in_b.get_json("main", "/"), "no policy allows read");
    denied(
        in_b.set_json("main", "/x", &json!(2), opts("x")),
        "no policy allows write",
    );

    // A reader reads anywhere, and writes nowhere.
    let carol = f
        .guarded
        .scoped(caller("carol", &["readers"], "team-a"))
        .unwrap();
    assert_eq!(carol.get_json("main", "/x").unwrap(), json!(1));
    denied(
        carol.set_json("main", "/y", &json!(1), opts("y")),
        "no policy allows write",
    );

    // Admin work needs admins: the forbid names itself.
    denied(alice.list_namespaces(), "admins-only");
    let root = f
        .guarded
        .scoped(caller("root", &["admins"], "team-a"))
        .unwrap();
    assert!(root.list_namespaces().unwrap().len() >= 3);

    let refusals = f
        .sink
        .drain()
        .into_iter()
        .filter(|e| matches!(e.outcome, AuditOutcome::Denied { .. }))
        .count();
    assert_eq!(refusals, 5);
}

#[test]
fn attributes_and_paths_reach_cedar() {
    let f = Fixture::new();
    f.ratify(cedar(
        "authz/editors",
        r#"
        permit(principal, action, resource) when { principal.role == "editor" };
        forbid(principal, action == Action::"write", resource)
            when { context.situation has path && context.situation.path like "/frozen*" };
        "#,
    ));
    let editor = f
        .guarded
        .scoped(caller("dana", &[], "team-a").with_attribute("role", json!("editor")))
        .unwrap();
    editor
        .set_json("main", "/open", &json!(1), opts("ok"))
        .unwrap();
    denied(
        editor.set_json("main", "/frozen/k", &json!(1), opts("no")),
        "forbidden by cedar policy",
    );
    let viewer = f
        .guarded
        .scoped(caller("erin", &[], "team-a").with_attribute("role", json!("viewer")))
        .unwrap();
    denied(viewer.get_json("main", "/"), "no policy allows read");
}

#[test]
fn local_policies_decide_beside_cedar() {
    let f = Fixture::new();
    f.ratify(cedar(
        "authz/all",
        r#"permit(principal, action, resource);"#,
    ));
    // A local policy: merges need an approval, which an authorizer can't wait for.
    f.ratify(Policy {
        require_approval: vec![ApprovalRule {
            action: "merge".into(),
            approvers: vec!["human/lead".into()],
            timeout: None,
            fallback: FallbackAction::Block,
        }],
        deny: vec![AuthorizedAction {
            action: "delete_ref".into(),
            condition: Some("branches are kept".into()),
            preconditions: vec![],
        }],
        ..local("authz/merges")
    });
    let h = f.guarded.scoped(caller("frank", &[], "team-a")).unwrap();
    h.branch("b", "main").unwrap();
    denied(
        h.merge("b", "main", opts("m")),
        "needs approval from human/lead",
    );
    denied(h.delete_branch("b"), "branches are kept");
    h.set_json("main", "/x", &json!(1), opts("x")).unwrap();
}

#[test]
fn nothing_matching_refuses_unless_the_host_says_otherwise() {
    let strict = Fixture::new();
    let h = strict.guarded.scoped(caller("gus", &[], "team-a")).unwrap();
    denied(h.head("main"), "no policy allows read");

    let lenient = Fixture::with(PolicyAuthorizer::allow_when_no_policy_matches);
    let h = lenient
        .guarded
        .scoped(caller("gus", &[], "team-a"))
        .unwrap();
    h.head("main").unwrap();
    // A forbid still forbids.
    lenient.ratify(cedar(
        "authz/no-writes",
        r#"forbid(principal, action == Action::"write", resource);"#,
    ));
    denied(
        h.set_json("main", "/x", &json!(1), opts("x")),
        "forbidden by cedar policy",
    );
}

#[test]
fn a_policy_that_cant_be_evaluated_refuses() {
    let f = Fixture::new();
    f.ratify(cedar(
        "authz/all",
        r#"permit(principal, action, resource);"#,
    ));
    let h = f.guarded.scoped(caller("hal", &[], "team-a")).unwrap();
    h.head("main").unwrap();

    // A forbid reading an attribute nobody has: skipped, it couldn't forbid.
    f.ratify(cedar(
        "authz/broken-forbid",
        r#"forbid(principal, action, resource) when { principal.clearance < 3 };"#,
    ));
    denied(h.head("main"), "cedar evaluator failed");

    // Source that doesn't parse refuses as well.
    let g = Fixture::new();
    g.ratify(cedar(
        "authz/all",
        r#"permit(principal, action, resource);"#,
    ));
    g.ratify(cedar("authz/garbled", "permit(principal,"));
    denied(
        g.guarded
            .scoped(caller("ivy", &[], "team-a"))
            .unwrap()
            .head("main"),
        "cedar evaluator failed",
    );
}

#[test]
fn a_new_policy_applies_from_the_next_call() {
    let f = Fixture::new();
    f.ratify(cedar(
        "authz/all",
        r#"permit(principal, action, resource);"#,
    ));
    let h = f.guarded.scoped(caller("jo", &[], "team-a")).unwrap();
    h.set_json("main", "/x", &json!(1), opts("x")).unwrap();

    // A proposal isn't in force until it's ratified.
    let forbid = cedar(
        "authz/freeze",
        r#"forbid(principal, action == Action::"write", resource);"#,
    );
    f.policies.propose(POLICY_REF, forbid).unwrap();
    h.set_json("main", "/x", &json!(2), opts("x")).unwrap();
    f.policies
        .ratify(POLICY_REF, "authz/freeze", "human/root", "freeze")
        .unwrap();
    denied(
        h.set_json("main", "/x", &json!(3), opts("x")),
        "forbidden by cedar policy",
    );
    assert_eq!(h.get_json("main", "/x").unwrap(), json!(2));
}

#[test]
fn a_handle_cant_change_the_policies_it_is_judged_by() {
    let f = Fixture::new();
    f.ratify(cedar(
        "authz/all",
        r#"permit(principal, action, resource);"#,
    ));
    let h = f
        .guarded
        .scoped(caller("kim", &["admins"], "default"))
        .unwrap();
    // Reading them is fine.
    assert!(h.get_json("main", "/policies").unwrap().is_object());
    let reserved = |r: Result<_, RepoError>, what: &str| {
        assert!(
            matches!(r, Err(RepoError::ReservedPath(_))),
            "{what}: {r:?}"
        )
    };
    let freeze = json!({ "_meta": { "path": "authz/all" } });
    reserved(
        h.set_json("main", "/policies/authz/all", &freeze, opts("rewrite")),
        "a write under /policies",
    );
    reserved(
        h.set_json(
            "main",
            "/policies/authz/all",
            &freeze,
            CommitOptions::new("agent", IntentCategory::PolicyRatify, "claims to ratify"),
        ),
        "a policy intent doesn't help",
    );
    reserved(h.delete("main", "/policies", opts("drop")), "a delete");
    reserved(
        h.set_json("main", "/", &json!({ "policies": {} }), opts("root")),
        "a write at the root",
    );
    assert!(
        f.policies.get(POLICY_REF, "authz/all", None).is_ok(),
        "the policy is still there"
    );
}
