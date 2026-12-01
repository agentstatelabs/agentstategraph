//! Each HTTP request acts through a handle built from its key (DESIGN.md
//! Plan F t-007): the key's id is the principal its commits record, the
//! key's agent (else the body's) is the agent, and a key bound to a
//! namespace works in it.

use std::net::SocketAddr;
use std::sync::Arc;

use agentstategraph::Repository;
use agentstategraph_core::Namespace;
use agentstategraph_mcp::auth::{ApiKey, TenantManager};
use agentstategraph_mcp::http;
use agentstategraph_storage::SqliteStorage;
use serde_json::json;

fn key(raw: &str, namespace: Option<&str>, agent: Option<&str>) -> ApiKey {
    ApiKey {
        id: String::new(),
        key: raw.to_string(),
        tenant_id: "default".into(),
        name: raw.to_string(),
        plan: "free".into(),
        enabled: true,
        created_at: chrono::Utc::now().to_rfc3339(),
        commit_agent_id: agent.map(str::to_string),
        namespace_id: namespace.map(str::to_string),
        can_migrate: false,
        is_admin: false,
        expires_at: None,
        last_used_at: None,
    }
}

fn store() -> Arc<Repository> {
    let repo = Arc::new(Repository::new(Box::new(
        SqliteStorage::in_memory().expect("in-memory sqlite"),
    )));
    repo.init().unwrap();
    repo.create_namespace("team-a").unwrap();
    repo.fork_namespace(Namespace::new("team-a").unwrap())
        .init()
        .unwrap();
    repo
}

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    format!("http://{addr}")
}

/// Set `path` on main as `key` (if any), naming `agent` in the body.
async fn set(base: &str, key: Option<&str>, path: &str, agent: &str) {
    let mut request = reqwest::Client::new()
        .post(format!("{base}/api/state/main/set"))
        .json(&json!({
            "path": path,
            "value": "v",
            "intent_category": "Refine",
            "intent_description": "write",
            "agent": agent,
        }));
    if let Some(key) = key {
        request = request.bearer_auth(key);
    }
    let response = request.send().await.unwrap();
    let status = response.status();
    assert!(
        status.is_success(),
        "{status}: {}",
        response.text().await.unwrap()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_keys_commits_record_its_id_as_the_principal() {
    let repo = store();
    let mgr = TenantManager::multi_tenant(Arc::clone(&repo), None).unwrap();
    let plain_id = mgr
        .register_key(key("asg_scoped_plain", None, None))
        .unwrap();
    let bound_agent_id = mgr
        .register_key(key("asg_scoped_agent", None, Some("agent/bound")))
        .unwrap();
    let team_id = mgr
        .register_key(key("asg_scoped_team", Some("team-a"), None))
        .unwrap();
    let base = serve(http::build_router_for_test(Arc::clone(&repo), mgr, 0)).await;

    // A key with no agent of its own acts as the agent the body names.
    set(&base, Some("asg_scoped_plain"), "/a", "agent/body").await;
    let commit = &repo.log("main", 1).unwrap()[0];
    assert_eq!(commit.agent_id, "agent/body");
    assert_eq!(commit.authority.principal, plain_id);

    // A key's own agent wins over the body's.
    set(&base, Some("asg_scoped_agent"), "/b", "agent/spoofed").await;
    let commit = &repo.log("main", 1).unwrap()[0];
    assert_eq!(commit.agent_id, "agent/bound");
    assert_eq!(commit.authority.principal, bound_agent_id);

    // A key bound to a namespace writes there, as itself.
    set(&base, Some("asg_scoped_team"), "/c", "agent/team").await;
    let team = repo.fork_namespace(Namespace::new("team-a").unwrap());
    assert_eq!(team.get_json("main", "/c").unwrap(), json!("v"));
    let commit = &team.log("main", 1).unwrap()[0];
    assert_eq!(commit.agent_id, "agent/team");
    assert_eq!(commit.authority.principal, team_id);
}

/// With auth off there's no key, and the principal is the agent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_auth_the_principal_is_the_agent() {
    let repo = store();
    let base = serve(http::router(Arc::clone(&repo))).await;
    set(&base, None, "/a", "agent/local").await;
    let commit = &repo.log("main", 1).unwrap()[0];
    assert_eq!(commit.agent_id, "agent/local");
    assert_eq!(commit.authority.principal, "agent/local");
}

/// A key bound to a namespace reads its commits by id, and another
/// namespace's read as not found, whichever endpoint names them: a diff's
/// other side, a merge's source, a branch's base.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_namespace_bound_key_cant_reach_other_namespaces_commits() {
    let repo = store();
    let default_head = repo.head("main").unwrap().to_hex();
    let mgr = TenantManager::multi_tenant(Arc::clone(&repo), None).unwrap();
    mgr.register_key(key("asg_scoped_team", Some("team-a"), None))
        .unwrap();
    let base = serve(http::build_router_for_test(Arc::clone(&repo), mgr, 0)).await;
    let client = reqwest::Client::new();

    let diff = client
        .get(format!(
            "{base}/api/diff?ref_a=main&ref_b={}",
            &default_head[..12]
        ))
        .bearer_auth("asg_scoped_team")
        .send()
        .await
        .unwrap();
    assert_eq!(
        diff.status().as_u16(),
        404,
        "{}",
        diff.text().await.unwrap()
    );

    let branch = client
        .post(format!("{base}/api/branches"))
        .bearer_auth("asg_scoped_team")
        .json(&json!({ "name": "copy", "from": default_head }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        branch.status().as_u16(),
        404,
        "{}",
        branch.text().await.unwrap()
    );
    let team = repo.fork_namespace(Namespace::new("team-a").unwrap());
    assert!(team.head("copy").is_err());

    // Its own namespace's commits work.
    let team_head = team.head("main").unwrap().to_hex();
    let branch = client
        .post(format!("{base}/api/branches"))
        .bearer_auth("asg_scoped_team")
        .json(&json!({ "name": "copy", "from": team_head }))
        .send()
        .await
        .unwrap();
    assert!(
        branch.status().is_success(),
        "{}",
        branch.text().await.unwrap()
    );
    assert_eq!(team.head("copy").unwrap().to_hex(), team_head);
}
