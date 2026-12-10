//! AgentStateGraph MCP Server — exposes AgentStateGraph operations as MCP tools.

mod policy;
mod reminders;
mod taint;
mod tasks;

use std::sync::Arc;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use agentstategraph::session::CreateSessionParams;
use agentstategraph::speculation::SpecHandle;
use agentstategraph::{CallContext, CommitOptions, Repository, RetentionPolicy, ScopedRepo};
use agentstategraph_core::{DiffOp, IntentCategory, Namespace, QueryFilters, ToolCall};
use agentstategraph_policy::{
    ChangeProposal, Decision, ExternalEvaluator, ExternalEvaluatorRegistry, PolicyStore,
    SignatureVerifier,
};
use agentstategraph_policy_sign::PolicySigner;
use agentstategraph_reminders::ReminderManager;
use agentstategraph_tasks::TaskStore;
use chrono::{DateTime, Utc};

/// A tool's error text: `Error [code]: message`, with the error's stable
/// code (DESIGN.md Plan H t-004) when it has one, such as `write_conflict`.
/// It still starts with `Error`, as callers check.
pub(crate) fn tool_error<E: std::fmt::Display + 'static>(e: &E) -> String {
    let any = e as &dyn std::any::Any;
    let code = any
        .downcast_ref::<agentstategraph::RepoError>()
        .map(agentstategraph::RepoError::code)
        .or_else(|| {
            any.downcast_ref::<agentstategraph_storage::StorageError>()
                .map(agentstategraph_storage::StorageError::code)
        });
    match code {
        Some(code) => format!("Error [{code}]: {e}"),
        None => format!("Error: {e}"),
    }
}

/// The agent the server's tool calls act as, unless a tool names one.
const MCP_AGENT: &str = "mcp-agent";

/// Threshold above which a change is tagged `large` in token inference.
pub const LARGE_CHANGE_THRESHOLD: usize = 50;

/// The AgentStateGraph MCP server.
#[derive(Clone)]
pub struct AgentStateGraphServer {
    repo: Arc<Repository>,
    /// The namespace each speculation was made in, by handle id, until it
    /// is committed or discarded. The calls that take a handle don't name a
    /// namespace, and a speculation is reachable only from its own. Shared
    /// by clones of the server, as the server's own repository is.
    spec_namespaces: Arc<std::sync::Mutex<std::collections::HashMap<u64, String>>>,
    tasks: Arc<TaskStore>,
    policies: Arc<PolicyStore>,
    /// Fail-safe translation for `Decision::NoPolicyMatch`. "deny" (default)
    /// flips NoPolicyMatch to Deny at the MCP layer; "allow" passes through.
    /// `commit_spec` applies it to flagged changes only (see there).
    /// Configured via `AgentStateGraphServer::with_fail_safe`.
    policy_fail_safe: String,
    /// Optional policy signer — when set, the `policy_sign` tool uses it
    /// to produce signatures for policies at rest. Defaults to `None`:
    /// `policy_sign` returns `{"error": "no signer registered"}`.
    signer: Option<Arc<dyn PolicySigner>>,
    /// Optional signature verifier wired through to the internal
    /// `PolicyStore`. When set, `policy_verify` dispatches to it and
    /// the store gates on `require_signed_policies`.
    verifier: Option<Arc<dyn SignatureVerifier>>,
    /// When true (and a verifier is registered), unsigned policies are
    /// filtered from `active()` in the store — `evaluate` /
    /// `evaluate_change` therefore treat them as not-currently-active.
    /// §2c of the 0.7.5 plan.
    require_signed_policies: bool,
    /// Optional external-evaluator registry wired through to the internal
    /// `PolicyStore` (0.7.5 §4c). When set, policies carrying an
    /// `external_evaluator` whose kind matches a registered runner are
    /// dispatched through it. `None` means no external runners — every
    /// policy goes through the local evaluator.
    external_evaluators: Option<Arc<ExternalEvaluatorRegistry>>,
    reminders: Arc<ReminderManager>,
    tool_router: ToolRouter<Self>,
}

// -- Parameter types for each tool --

#[derive(Deserialize, JsonSchema)]
pub struct GetParams {
    /// Branch, tag, or commit ID (default: "main").
    #[serde(default = "default_ref")]
    pub r#ref: String,
    /// JSON path (e.g., "/nodes/0/status"). Use "/" for entire state.
    pub path: String,
    /// Optional namespace override. When set, this operation runs against
    /// the specified namespace instead of the server's configured default.
    #[serde(default)]
    pub namespace: Option<String>,
}

/// Input form of a [`ToolCall`] provenance record. `timestamp` defaults to now
/// when omitted, so agents need not supply one.
#[derive(Deserialize, JsonSchema)]
pub struct ToolCallInput {
    /// Name of the tool (e.g. "kubectl_apply", "agentstategraph_set").
    pub tool_name: String,
    /// Input arguments (any JSON).
    #[serde(default)]
    pub arguments: serde_json::Value,
    /// Short summary of the result — not the full output.
    #[serde(default)]
    pub result: Option<String>,
    /// When the tool was called (RFC3339). Defaults to now if omitted.
    #[serde(default)]
    pub timestamp: Option<DateTime<Utc>>,
}

impl ToolCallInput {
    pub(crate) fn into_tool_call(self) -> ToolCall {
        ToolCall {
            tool_name: self.tool_name,
            arguments: self.arguments,
            result: self.result,
            timestamp: self.timestamp.unwrap_or_else(Utc::now),
        }
    }
}

/// Convert an optional list of tool-call inputs into core `ToolCall`s.
pub(crate) fn tool_calls_from(inputs: Option<Vec<ToolCallInput>>) -> Vec<ToolCall> {
    inputs
        .unwrap_or_default()
        .into_iter()
        .map(ToolCallInput::into_tool_call)
        .collect()
}

#[derive(Deserialize, JsonSchema)]
pub struct GcParams {}

#[derive(Deserialize, JsonSchema)]
pub struct GcSweepParams {
    /// Keep the N most-recent commits' state in full (default 100).
    #[serde(default)]
    pub keep_recent: Option<usize>,
    /// Keep every Kth older commit as a sparse checkpoint (default 100; 0
    /// disables checkpointing).
    #[serde(default)]
    pub checkpoint_every: Option<usize>,
    /// Keep milestone snapshots (default true).
    #[serde(default)]
    pub keep_milestones: Option<bool>,
    /// Must be explicitly true to DELETE. Omitted/false previews (dry-run).
    #[serde(default)]
    pub mutate: bool,
    /// Run VACUUM after a mutating sweep to shrink the file (default false).
    #[serde(default)]
    pub vacuum: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct SetParams {
    /// Branch to commit to (default: "main").
    #[serde(default = "default_ref")]
    pub r#ref: String,
    /// JSON path to set.
    pub path: String,
    /// JSON value to write.
    pub value: serde_json::Value,
    /// Intent category: Explore, Refine, Fix, Rollback, Checkpoint, Merge, Migrate.
    pub intent_category: String,
    /// Why this change is being made.
    pub intent_description: String,
    /// Optional reasoning for this approach.
    pub reasoning: Option<String>,
    /// Optional confidence (0.0-1.0).
    pub confidence: Option<f64>,
    /// Optional queryable tags.
    pub tags: Option<Vec<String>>,
    /// Optional tool calls that contributed to this change (provenance).
    #[serde(default)]
    pub tool_calls: Option<Vec<ToolCallInput>>,
    /// Optional namespace override. When set, this operation runs against
    /// the specified namespace instead of the server's configured default.
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct DeleteParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    pub path: String,
    pub intent_category: String,
    pub intent_description: String,
    /// Optional namespace override. When set, this operation runs against
    /// the specified namespace instead of the server's configured default.
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct BranchParams {
    /// Branch name (supports "/" namespacing).
    pub name: String,
    /// Ref to branch from (default: "main").
    #[serde(default = "default_ref")]
    pub from: String,
    /// Optional namespace override. When set, this operation runs against
    /// the specified namespace instead of the server's configured default.
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ListBranchesParams {
    /// Optional namespace prefix filter.
    pub prefix: Option<String>,
    /// Optional namespace override. When set, this operation runs against
    /// the specified namespace instead of the server's configured default.
    #[serde(default)]
    pub namespace: Option<String>,
}

fn default_store() -> String {
    "default".to_string()
}

#[derive(Deserialize, JsonSchema)]
pub struct RemoteAddParams {
    /// The remote's name, as fetch, push and pull call it: letters, digits,
    /// `-`, `_` or `.`.
    pub name: String,
    /// The hub's base URL, such as `https://hub.example.com`.
    pub url: String,
    /// The store on the hub (default: "default").
    #[serde(default = "default_store")]
    pub store: String,
    /// The environment variable holding the hub's API key, which this
    /// server reads when it syncs. The key itself is never stored.
    #[serde(default)]
    pub token_env: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct RemoteNameParams {
    /// The remote's name.
    pub name: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct FetchParams {
    /// The remote's name (see agentstategraph_remote_add).
    pub remote: String,
    /// Branches to fetch (default: every branch the remote has in this
    /// namespace). The remote's taints, reminders and epochs always come.
    #[serde(default)]
    pub refs: Vec<String>,
    /// Optional namespace override.
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct PushOverrideParam {
    /// A finding's id, from a blocked push's error.
    pub finding: String,
    /// Why it may go anyway: recorded in the remote's push log.
    pub reason: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct PushParams {
    /// The remote's name (see agentstategraph_remote_add).
    pub remote: String,
    /// The branch to push (default: "main").
    #[serde(default = "default_ref", rename = "ref")]
    pub r#ref: String,
    /// Findings of a blocked push to let through, each with a reason.
    #[serde(default)]
    pub overrides: Vec<PushOverrideParam>,
    /// Optional namespace override.
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct PullParams {
    /// The remote's name (see agentstategraph_remote_add).
    pub remote: String,
    /// The branch to pull (default: "main").
    #[serde(default = "default_ref", rename = "ref")]
    pub r#ref: String,
    /// Why, for a merge commit if one is made (default: "pull from <remote>").
    #[serde(default)]
    pub intent_description: Option<String>,
    /// Join a local branch whose history shares no commit with the
    /// remote's, merging the two against an empty base, as git's
    /// --allow-unrelated-histories does (default: false). Two stores that
    /// each began on their own need this the first time one pulls the
    /// other's.
    #[serde(default)]
    pub allow_unrelated: bool,
    /// Optional namespace override.
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct MergeParams {
    /// Branch with changes to merge from.
    pub source: String,
    /// Branch to merge into (default: "main").
    #[serde(default = "default_ref")]
    pub target: String,
    /// Why this merge is being done.
    pub intent_description: String,
    /// Optional reasoning.
    pub reasoning: Option<String>,
    /// Optional namespace override. When set, this operation runs against
    /// the specified namespace instead of the server's configured default.
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct CreateNamespaceParams {
    /// Namespace name (alphanumeric, `-`, `_`, max 64 chars).
    pub name: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct DeleteNamespaceParams {
    /// Namespace to delete. The "default" namespace cannot be deleted.
    pub name: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct CrossNamespaceMergeParams {
    /// Source namespace.
    pub source_namespace: String,
    /// Branch in the source namespace to merge from.
    pub source_branch: String,
    /// Branch in the active namespace to merge into (default: "main").
    #[serde(default = "default_ref")]
    pub target_branch: String,
    /// Why this cross-namespace merge is being done.
    pub intent_description: String,
    /// Optional reasoning.
    pub reasoning: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct LogParams {
    /// Branch or ref (default: "main").
    #[serde(default = "default_ref")]
    pub r#ref: String,
    /// Max commits to return (default: 10).
    #[serde(default = "default_limit")]
    pub limit: usize,
    /// Optional namespace override. When set, this operation runs against
    /// the specified namespace instead of the server's configured default.
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct DiffParams {
    /// First ref.
    pub ref_a: String,
    /// Second ref to compare against.
    pub ref_b: String,
    /// Optional namespace override. When set, this operation runs against
    /// the specified namespace instead of the server's configured default.
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct SpeculateParams {
    /// Ref to speculate from (default: "main").
    #[serde(default = "default_ref")]
    pub from: String,
    /// Human-readable label.
    pub label: Option<String>,
    /// Optional namespace override. When set, this operation runs against
    /// the specified namespace instead of the server's configured default.
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct SpecModifyParams {
    /// Speculation handle ID.
    pub handle_id: u64,
    /// Operations: [{"op": "set", "path": "/x", "value": 42}]
    pub operations: Vec<SpecOp>,
}

#[derive(Deserialize, JsonSchema)]
pub struct SpecOp {
    /// "set" or "delete".
    pub op: String,
    /// Path to modify.
    pub path: String,
    /// Value (required for "set").
    pub value: Option<serde_json::Value>,
}

#[derive(Deserialize, JsonSchema)]
pub struct CompareParams {
    /// Speculation handle IDs to compare.
    pub handle_ids: Vec<u64>,
}

#[derive(Deserialize, JsonSchema)]
pub struct CommitSpecParams {
    /// Speculation handle ID.
    pub handle_id: u64,
    pub intent_category: String,
    pub intent_description: String,
    pub reasoning: Option<String>,
    pub confidence: Option<f64>,
    /// Optional fields attached to the implicit `ChangeProposal` that is
    /// evaluated against policy before the speculation is promoted.
    /// Caller uses these to satisfy `required_fields` on change-cost
    /// policies (POLICY_V1.md §22.2.1), e.g. `{"estimated_downtime":
    /// "5m", "rollback_plan": "T-007"}`.
    #[serde(default)]
    pub attached_fields: Option<std::collections::HashMap<String, String>>,
    /// Optional base-ref override. If omitted, the speculation's own
    /// base_ref (captured when `agentstategraph_speculate` was called)
    /// is used to compute the diff for token inference.
    #[serde(default)]
    pub base_ref: Option<String>,
    /// Optional sibling handle IDs passed through as the proposal's
    /// `alternatives`. Purely metadata for audit — does not affect the
    /// evaluation result.
    #[serde(default)]
    pub alternatives: Option<Vec<u64>>,
}

#[derive(Deserialize, JsonSchema)]
pub struct DiscardParams {
    /// Speculation handle ID.
    pub handle_id: u64,
}

#[derive(Deserialize, JsonSchema)]
pub struct QueryParams {
    /// Branch to query (default: "main").
    pub r#ref: Option<String>,
    /// Filter by agent ID.
    pub agent_id: Option<String>,
    /// Filter by intent category.
    pub intent_category: Option<String>,
    /// Filter by tags (all must match).
    pub tags: Option<Vec<String>>,
    /// Filter by authority principal.
    pub authority_principal: Option<String>,
    /// Full-text search in reasoning traces.
    pub reasoning_contains: Option<String>,
    /// Minimum confidence (used with confidence_max for range).
    pub confidence_min: Option<f64>,
    /// Maximum confidence.
    pub confidence_max: Option<f64>,
    /// Only results with deviations from plan.
    pub has_deviations: Option<bool>,
    /// Max results (default: 20).
    pub limit: Option<usize>,
    /// Optional namespace override. When set, this operation runs against
    /// the specified namespace instead of the server's configured default.
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct BlameParams {
    /// Branch (default: "main").
    pub r#ref: Option<String>,
    /// Path to blame (e.g., "/nodes/2/status").
    pub path: String,
    /// Optional namespace override. When set, this operation runs against
    /// the specified namespace instead of the server's configured default.
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct CreateEpochParams {
    /// Epoch ID (e.g., "2026-04-incident-node3").
    pub id: String,
    /// Description.
    pub description: String,
    /// Root intent IDs that define this epoch.
    pub root_intents: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct SealEpochParams {
    /// Epoch ID.
    pub id: String,
    /// Final summary of the epoch's work.
    pub summary: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct ArchiveEpochParams {
    /// ID of the sealed epoch to archive.
    pub id: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct ExportEpochParams {
    /// ID of the sealed or archived epoch to export.
    pub id: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct SessionListParams {
    /// Optional agent filter.
    pub agent_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct CreateSessionMcpParams {
    /// Agent identifier for the new session (e.g. "agent/planner").
    pub agent_id: String,
    /// Working branch for the session (e.g. "agents/planner/workspace").
    pub working_branch: String,
    /// Optional namespace to scope this session to. When set, the session's
    /// Repository will use this namespace for all ref operations.
    pub namespace_id: Option<String>,
    /// Optional parent session id.
    pub parent_session: Option<String>,
    /// Optional delegated intent id.
    pub delegated_intent: Option<String>,
    /// Optional path scope restriction.
    pub path_scope: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct EnterEpochParams {
    /// Id of an existing epoch (create it first via create_epoch).
    /// Subsequent commits will land with commits.epoch_id set to this id
    /// until exit_epoch is called. A sealed epoch cannot be entered.
    pub epoch_id: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct EnterSessionParams {
    /// Id of an existing session. Subsequent commits will land with
    /// commits.session_id set to this id until exit_session is called.
    /// A session that has ended cannot be entered.
    pub session_id: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct ListPathsParams {
    /// Branch or ref (default: "main").
    #[serde(default = "default_ref")]
    pub r#ref: String,
    /// Path prefix to list under (default: "/").
    #[serde(default = "default_root")]
    pub prefix: String,
    /// Max tree depth to traverse (default: 50).
    pub max_depth: Option<usize>,
    /// Optional namespace override. When set, this operation runs against
    /// the specified namespace instead of the server's configured default.
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct GetTreeParams {
    /// Branch or ref (default: "main").
    #[serde(default = "default_ref")]
    pub r#ref: String,
    /// Path prefix to get subtree for (default: "/").
    #[serde(default = "default_root")]
    pub prefix: String,
    /// Optional namespace override. When set, this operation runs against
    /// the specified namespace instead of the server's configured default.
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct SearchValuesParams {
    /// Branch or ref (default: "main").
    #[serde(default = "default_ref")]
    pub r#ref: String,
    /// Search query string (case-insensitive, matches values and key names).
    pub query: String,
    /// Max results (default: 50).
    pub max_results: Option<usize>,
    /// Optional namespace override. When set, this operation runs against
    /// the specified namespace instead of the server's configured default.
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct StatsParams {
    /// Branch or ref (default: "main").
    #[serde(default = "default_ref")]
    pub r#ref: String,
    /// Optional namespace override. When set, this operation runs against
    /// the specified namespace instead of the server's configured default.
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct CommitGraphParams {
    /// Branch or ref (default: "main").
    #[serde(default = "default_ref")]
    pub r#ref: String,
    /// Max commits to include (default: 50).
    #[serde(default = "default_graph_depth")]
    pub depth: usize,
    /// Optional namespace override. When set, this operation runs against
    /// the specified namespace instead of the server's configured default.
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct HistoryParams {
    /// Roll commit velocity up by "day" (default) or "week".
    #[serde(default = "default_history_by")]
    pub by: String,
    /// Max milestones on the timeline (default: 50).
    #[serde(default = "default_history_milestones")]
    pub milestones: usize,
    /// Re-run the extractor before reporting so the numbers reflect the latest
    /// commits (default: true). Set false for a pure read of the current tables.
    #[serde(default = "default_history_refresh")]
    pub refresh: bool,
    /// Attach the physical store-shape block (objects/commits/bytes/amplification)
    /// — the evidence surface for GC retention (default: false).
    #[serde(default)]
    pub store: bool,
    /// Restrict every view to one namespace. Omit for the whole store.
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct IntentTreeParams {
    /// Branch or ref (default: "main").
    #[serde(default = "default_ref")]
    pub r#ref: String,
    /// Optional root commit ID to start from.
    pub root_commit_id: Option<String>,
    /// Optional namespace override. When set, this operation runs against
    /// the specified namespace instead of the server's configured default.
    #[serde(default)]
    pub namespace: Option<String>,
}

fn default_ref() -> String {
    "main".to_string()
}
fn default_root() -> String {
    "/".to_string()
}
fn default_limit() -> usize {
    10
}
fn default_graph_depth() -> usize {
    50
}
fn default_history_by() -> String {
    "day".to_string()
}
fn default_history_milestones() -> usize {
    50
}
fn default_history_refresh() -> bool {
    true
}

// -- Policy parameter types --

#[derive(Deserialize, JsonSchema)]
pub struct PolicyProposeParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    /// Full `Policy` JSON — POLICY_V1.md §2.1 + §22.2.1.
    pub policy: serde_json::Value,
}

#[derive(Deserialize, JsonSchema)]
pub struct PolicyRatifyParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    pub path: String,
    pub ratifier: String,
    pub reasoning: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct PolicySupersedeParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    pub old_path: String,
    /// Full new `Policy` JSON.
    pub new_policy: serde_json::Value,
}

#[derive(Deserialize, JsonSchema)]
pub struct PolicyListParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    pub prefix: Option<String>,
    /// One of `"active"`, `"proposed"`, `"all"`. Default: `"active"`.
    pub status: Option<String>,
    /// Optional tenant scope (0.7.5 §3b). `None` returns every policy
    /// regardless of `tenant_id`; `Some(tid)` returns only policies with
    /// `tenant_id == Some(tid)` or `tenant_id == None` (globals always
    /// apply).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_filter: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct PolicyShowParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    pub path: String,
    pub version: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
pub struct PolicyHistoryParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    pub path: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct PolicyEvaluateParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    /// Situation facts as a flat string map.
    pub situation: std::collections::HashMap<String, String>,
    pub action: String,
    pub agent_id: String,
    /// Optional tenant scope (0.7.5 §3b). `None` is no filter;
    /// `Some(tid)` consults only policies with `tenant_id == Some(tid)`
    /// or `tenant_id == None` (globals always apply).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_filter: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct PolicyEvaluateChangeParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    /// Full `ChangeProposal` JSON — POLICY_V1.md §22.2.2.
    pub proposal: serde_json::Value,
    /// Optional tenant scope (0.7.5 §3b). `None` is no filter;
    /// `Some(tid)` consults only policies with `tenant_id == Some(tid)`
    /// or `tenant_id == None` (globals always apply).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_filter: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct PolicyEvaluateChangeWithTaintsParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    /// Full `ChangeProposal` JSON — POLICY_V1.md §22.2.2.
    // Without a description this field's schema is the bare `true`, which
    // Claude Code refuses, and then it loads none of the server's tools.
    pub proposal: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_filter: Option<String>,
    /// Paths that the proposal would affect. Each is passed through
    /// `check_taint` and the aggregated status is returned alongside
    /// the policy decision.
    #[serde(default)]
    pub affected_paths: Vec<String>,
    /// Agent id used for the taint-check authorization pass.
    /// Falls back to `proposal.agent_id` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Commit confidence for the review-effect gate. Default 1.0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    /// Namespace the change would be in (default: the server's): its taints
    /// and the store-wide ones apply (DESIGN.md Plan F t-011).
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct PolicySignParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    pub path: String,
    /// Optional hint passed through to the signer. `Ed25519Signer` uses
    /// its configured `key_id` and ignores this; multi-key signers may
    /// use it to pick which key to sign with.
    pub signer_key_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct PolicyVerifyParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    pub path: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct PolicyCheckTokensParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    pub tokens: Vec<String>,
}

// -- Taint / Quarantine / Watch parameter types (0.7.75 §6) --

#[derive(Deserialize, JsonSchema)]
pub struct TaintApplyParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    pub path: String,
    pub name: String,
    /// "warn" | "block" | "review" | "isolate"
    pub effect: String,
    pub reason: String,
    /// "low" | "medium" | "high" | "critical". Default: "medium".
    #[serde(default)]
    pub severity: Option<String>,
    /// RFC3339; null = permanent.
    #[serde(default)]
    pub expires: Option<String>,
    /// Default: true.
    #[serde(default)]
    pub propagate: Option<bool>,
    pub agent_id: String,
    /// Namespace the taint is in (default: the server's). A taint applies
    /// to writes in its namespace (DESIGN.md Plan F t-011).
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct TaintRemoveParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    pub path: String,
    pub name: String,
    pub reason: String,
    #[serde(default)]
    pub proof: Option<String>,
    pub agent_id: String,
    /// Namespace the taint is in (default: the server's). A taint applies
    /// to writes in its namespace (DESIGN.md Plan F t-011).
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct QuarantineApplyParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    pub path: String,
    pub name: String,
    pub reason: String,
    /// Default: "high".
    #[serde(default)]
    pub severity: Option<String>,
    pub authorized_agents: Vec<String>,
    #[serde(default)]
    pub expires: Option<String>,
    #[serde(default)]
    pub propagate: Option<bool>,
    pub agent_id: String,
    /// Namespace the taint is in (default: the server's). A taint applies
    /// to writes in its namespace (DESIGN.md Plan F t-011).
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct WatchApplyParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    pub path: String,
    pub name: String,
    pub reason: String,
    #[serde(default)]
    pub metric: Option<String>,
    #[serde(default)]
    pub threshold: Option<f64>,
    /// "above" | "below". Default: "above".
    #[serde(default)]
    pub direction: Option<String>,
    #[serde(default)]
    pub check_interval_secs: Option<u64>,
    #[serde(default)]
    pub expires: Option<String>,
    #[serde(default)]
    pub severity: Option<String>,
    #[serde(default)]
    pub propagate: Option<bool>,
    pub agent_id: String,
    /// Namespace the taint is in (default: the server's). A taint applies
    /// to writes in its namespace (DESIGN.md Plan F t-011).
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct WatchRemoveParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    pub path: String,
    pub name: String,
    #[serde(default)]
    pub reason: Option<String>,
    pub agent_id: String,
    /// Namespace the taint is in (default: the server's). A taint applies
    /// to writes in its namespace (DESIGN.md Plan F t-011).
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ListTaintsParams {
    #[serde(default)]
    pub path: Option<String>,
    /// "taint" | "quarantine" | "watch". Default: all.
    #[serde(default)]
    pub kind: Option<String>,
    /// "warn" | "block" | "review" | "isolate". Informational filter
    /// applied client-side on the result list.
    #[serde(default)]
    pub effect: Option<String>,
    #[serde(default)]
    pub include_expired: Option<bool>,
    /// Namespace to list in (default: the server's): its taints and the
    /// store-wide ones (DESIGN.md Plan F t-011).
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct CheckTaintParams {
    pub path: String,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub confidence: Option<f64>,
    /// Namespace the write would be in (default: the server's): its taints
    /// and the store-wide ones apply (DESIGN.md Plan F t-011).
    #[serde(default)]
    pub namespace: Option<String>,
}

// -- Plan/Task parameter types --

#[derive(Deserialize, JsonSchema)]
pub struct CreatePlanParams {
    /// Branch (default: "main").
    #[serde(default = "default_ref")]
    pub r#ref: String,
    /// Plan name (e.g., "cluster-drift-reconciliation").
    pub name: String,
    /// Optional description.
    pub description: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ListPlansParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    /// Optional status filter: Active, Completed, Archived.
    pub status: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct GetPlanParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    pub name: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct AddTaskParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    /// Plan name.
    pub plan: String,
    /// Task title.
    pub title: String,
    /// Priority: Low, Medium, High, Critical (default: Medium).
    pub priority: Option<String>,
    /// Parent task ID for subtasks (e.g., "t-001").
    pub parent_id: Option<String>,
    /// Task IDs this task is blocked by.
    pub blocked_by: Option<Vec<String>>,
    /// Agent this task is assigned to.
    pub assigned_to: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ListTasksParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    pub plan: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct TaskActionParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    pub plan: String,
    /// Task ID (e.g., "t-001").
    pub task_id: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct CompleteTaskParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    pub plan: String,
    pub task_id: String,
    /// Proof kind: Commit, File, Test, or Text.
    pub proof_kind: String,
    /// Proof value (commit hash, file path, test name, or text).
    pub proof_value: String,
    /// Optional proof note.
    pub proof_note: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct AbandonTaskParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    pub plan: String,
    pub task_id: String,
    /// Reason for abandoning.
    pub reason: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct AssignTaskParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    pub plan: String,
    pub task_id: String,
    /// Agent to assign to.
    pub agent: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct NextTaskParams {
    #[serde(default = "default_ref")]
    pub r#ref: String,
    pub plan: String,
    /// Optional agent filter — get next task for a specific agent.
    pub agent: Option<String>,
}

// -- Reminder parameter types --

/// Input ref for a soft reminder reference.
#[derive(Deserialize, JsonSchema)]
pub struct ReminderRefInput {
    /// Kind: branch, memory, plan, task, state_path, or any scheme for external.
    pub kind: String,
    /// Stable identifier (branch name, task ID, path, URL…).
    pub id: String,
    /// Optional human-readable label captured at creation time.
    pub label: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ReminderCreateParams {
    /// Short descriptive title.
    pub title: String,
    /// Full instructions for the agent at execution time.
    pub instructions: String,
    /// RFC3339 datetime when the reminder should fire.
    pub due_at: String,
    /// Who is creating this reminder (agent ID or "user").
    pub created_by: String,
    /// Priority: critical, high, medium (default), low, minimal.
    pub priority: Option<String>,
    /// Schedule: "once" (default), "interval:<secs>", "daily:HH:MM", "weekly:Weekday:HH:MM".
    pub schedule: Option<String>,
    /// If false, agent must call reminder_approve before executing. Default: true.
    pub autonomous: Option<bool>,
    /// Optional shell/tool commands to run at execution time.
    pub commands: Option<Vec<String>>,
    /// Soft references to branches, memories, plans, tasks, or external resources.
    pub refs: Option<Vec<ReminderRefInput>>,
    /// Queryable tags.
    pub tags: Option<Vec<String>>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ReminderListParams {
    /// Filter by status: pending, due, awaiting_permission, in_progress, completed, snoozed, cancelled.
    pub status: Option<String>,
    /// Filter by creator agent ID.
    pub created_by: Option<String>,
    /// Return only reminders that reference this object ID.
    pub ref_id: Option<String>,
    /// Tags that must all be present.
    pub tags: Option<Vec<String>>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ReminderSnoozeParams {
    /// Reminder ID.
    pub id: String,
    /// RFC3339 datetime to wake the reminder.
    pub until: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct ReminderApproveParams {
    /// Reminder ID.
    pub id: String,
    /// Who is approving (e.g., "human/alice").
    pub approved_by: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct ReminderCancelParams {
    /// Reminder ID.
    pub id: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct ReminderRecordParams {
    /// Reminder ID.
    pub id: String,
    /// Agent that executed the reminder.
    pub agent_id: String,
    /// Execution result: success, failed, deferred, snoozed, cancelled.
    pub result: String,
    /// Who approved (if non-autonomous).
    pub approved_by: Option<String>,
    /// Free-form notes about what happened.
    pub notes: Option<Vec<String>>,
    /// Task ID created during this execution, if any.
    pub task_id: Option<String>,
}

// -- Tool implementations --

#[tool_router]
impl AgentStateGraphServer {
    pub fn new(repo: Arc<Repository>) -> Self {
        let tasks = Arc::new(TaskStore::new(repo.clone(), "/plans", "mcp-agent"));
        let policies = Arc::new(PolicyStore::new(repo.clone(), "/policies", "mcp-agent"));
        // Reminders live in the store, like everything else, so they survive
        // a restart.
        let reminders = Arc::new(ReminderManager::new(repo.clone()));
        Self {
            repo,
            spec_namespaces: Default::default(),
            tasks,
            policies,
            reminders,
            policy_fail_safe: "deny".to_string(),
            signer: None,
            verifier: None,
            require_signed_policies: false,
            external_evaluators: None,
            tool_router: Self::tool_router(),
        }
    }

    /// Install a `PolicySigner` used by the `policy_sign` tool. Without
    /// this, the tool returns `{"error": "no signer registered"}`.
    pub fn with_signer(mut self, signer: Arc<dyn PolicySigner>) -> Self {
        self.signer = Some(signer);
        self
    }

    /// Install a `SignatureVerifier` used by the `policy_verify` tool
    /// and wired through to the internal `PolicyStore` so `evaluate` /
    /// `evaluate_change` can gate on signature validity. The store is
    /// rebuilt with the verifier and the current `require_signed_policies`
    /// setting.
    pub fn with_policy_verifier(mut self, verifier: Arc<dyn SignatureVerifier>) -> Self {
        self.verifier = Some(verifier);
        self.rebuild_policy_store();
        self
    }

    /// Toggle `require_signed_policies` on the internal `PolicyStore`.
    /// Only meaningful when a verifier is also registered; with no
    /// verifier the store is in pass-through mode.
    pub fn with_require_signed_policies(mut self, require: bool) -> Self {
        self.require_signed_policies = require;
        self.rebuild_policy_store();
        self
    }

    /// Register an externally-constructed runner (0.7.5 §4c). May be
    /// called multiple times to register multiple runners; the last
    /// registration for a given `kind()` wins. The internal
    /// `PolicyStore` is rebuilt with a registry that contains every
    /// runner registered so far plus the current verifier /
    /// `require_signed_policies` state.
    pub fn with_external_evaluator(mut self, eval: Arc<dyn ExternalEvaluator>) -> Self {
        let mut registry = match self.external_evaluators.take() {
            Some(arc) => Arc::try_unwrap(arc).unwrap_or_else(|shared| {
                // Another holder exists (shouldn't happen during the
                // builder chain, but be defensive): clone its entries
                // into a fresh registry.
                let mut copy = ExternalEvaluatorRegistry::new();
                for kind in shared.kinds() {
                    if let Some(runner) = shared.get(kind) {
                        copy.register(runner.clone());
                    }
                }
                copy
            }),
            None => ExternalEvaluatorRegistry::new(),
        };
        registry.register(eval);
        self.external_evaluators = Some(Arc::new(registry));
        self.rebuild_policy_store();
        self
    }

    /// Convenience: construct + register the stock WASM runner
    /// (`agentstategraph-policy-wasm`). Equivalent to
    /// `self.with_external_evaluator(Arc::new(WasmEvaluator::default()))`.
    /// Gated on the `policy-wasm` feature.
    #[cfg(feature = "policy-wasm")]
    pub fn with_wasm_evaluator(self) -> Self {
        self.with_external_evaluator(Arc::new(
            agentstategraph_policy_wasm::WasmEvaluator::default(),
        ))
    }

    /// Convenience: construct + register the stock Rego runner
    /// (`agentstategraph-policy-rego`). The runner shells out to an
    /// `opa` binary on `$PATH` at evaluation time. Gated on the
    /// `policy-rego` feature.
    #[cfg(feature = "policy-rego")]
    pub fn with_rego_evaluator(self) -> Self {
        self.with_external_evaluator(Arc::new(
            agentstategraph_policy_rego::RegoEvaluator::default(),
        ))
    }

    /// Convenience: construct + register the stock Cedar runner
    /// (`agentstategraph-policy-cedar`), which evaluates Cedar in-process.
    /// Gated on the `policy-cedar` feature.
    #[cfg(feature = "policy-cedar")]
    pub fn with_cedar_evaluator(self) -> Self {
        self.with_external_evaluator(Arc::new(
            agentstategraph_policy_cedar::CedarEvaluator::default(),
        ))
    }

    /// Rebuild `self.policies` to reflect the current verifier +
    /// `require_signed_policies` + external-evaluator state. Called by
    /// every builder that mutates one of those three inputs so the
    /// store always observes the full configuration regardless of the
    /// order the builders were chained in.
    fn rebuild_policy_store(&mut self) {
        let mut store = PolicyStore::new(self.repo.clone(), "/policies", "mcp-agent");
        if let Some(verifier) = self.verifier.clone() {
            store = store
                .with_verifier(verifier)
                .with_require_signed(self.require_signed_policies);
        }
        if let Some(registry) = self.external_evaluators.clone() {
            store = store.with_external_evaluators(registry);
        }
        self.policies = Arc::new(store);
    }

    /// Override the fail-safe translation applied to `Decision::NoPolicyMatch`
    /// in the `policy_evaluate` / `policy_evaluate_change` tools, and in
    /// `commit_spec` for changes that carry tokens. Accepts `"deny"`
    /// (default) or `"allow"`. Unknown values are coerced to `"deny"`.
    pub fn with_fail_safe(mut self, mode: impl Into<String>) -> Self {
        let m = mode.into();
        self.policy_fail_safe = if m == "allow" {
            "allow".to_string()
        } else {
            "deny".to_string()
        };
        self
    }

    /// Read-only accessor for tests.
    pub fn policies(&self) -> &PolicyStore {
        &self.policies
    }

    /// Read-only accessor for tests and taint-surface callers that
    /// need to exercise the Repository methods directly.
    pub fn repo(&self) -> &Repository {
        &self.repo
    }

    /// The handle a tool call acts through (DESIGN.md Plan F t-007): a
    /// [`ScopedRepo`] for the server's agent, in `namespace` when the call
    /// names one. `Err` is the tool's error text.
    fn handle(&self, namespace: Option<&str>) -> Result<ScopedRepo, String> {
        self.handle_as(namespace, MCP_AGENT)
    }

    /// [`Self::handle`], acting as `agent`: the tools that name the agent
    /// they act for (taints, quarantines, watches, taint checks) pass it.
    ///
    /// The handle works in `namespace`, else the active session's, else the
    /// server's, and joins the server's active session and epoch
    /// (`agentstategraph_enter_session`, `agentstategraph_enter_epoch`). A
    /// namespace other than the active session's is refused. The principal
    /// is the agent: the server has no other identity to give it.
    fn handle_as(&self, namespace: Option<&str>, agent: &str) -> Result<ScopedRepo, String> {
        let mut context = CallContext::new(agent);
        if let Some(name) = namespace {
            let ns = Namespace::new(name)
                .map_err(|e| tool_error(&format!("Invalid namespace '{name}': {e}")))?;
            context = context.with_namespace(ns);
        }
        if let Some(session) = self.repo.active_session().map_err(|e| tool_error(&e))? {
            context = context.with_session(session);
        }
        if let Some(epoch) = self.repo.active_epoch().map_err(|e| tool_error(&e))? {
            context = context.with_epoch(epoch);
        }
        self.repo.scoped(context).map_err(|e| tool_error(&e))
    }

    /// The handle for speculation `handle_id`: in the namespace it was made
    /// in. A speculation belongs to its principal and namespace, so a call
    /// in another namespace wouldn't find it.
    fn spec_handle(&self, handle_id: u64) -> Result<ScopedRepo, String> {
        let namespace = self
            .spec_namespaces
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&handle_id)
            .cloned();
        self.handle(namespace.as_deref())
    }

    /// Forget the namespace of a speculation that no longer exists.
    fn forget_spec(&self, handle_id: u64) {
        self.spec_namespaces
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&handle_id);
    }

    #[tool(
        description = "Read a value from state at any branch, tag, or commit. Use JSON-path addressing (e.g., '/nodes/0/hostname'). Use '/' for entire state."
    )]
    async fn agentstategraph_get(&self, params: Parameters<GetParams>) -> String {
        let p = params.0;
        let repo = match self.handle(p.namespace.as_deref()) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.get_json(&p.r#ref, &p.path) {
            Ok(value) => {
                serde_json::to_string_pretty(&value).unwrap_or_else(|_| "null".to_string())
            }
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Write a value to state, creating a new commit. Every write is atomic. Requires intent metadata explaining why this change is being made."
    )]
    async fn agentstategraph_set(&self, params: Parameters<SetParams>) -> String {
        let p = params.0;
        let repo = match self.handle(p.namespace.as_deref()) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        let category = parse_category(&p.intent_category);
        let mut opts = CommitOptions::new("mcp-agent", category, &p.intent_description);
        if let Some(r) = p.reasoning {
            opts = opts.with_reasoning(r);
        }
        if let Some(c) = p.confidence {
            opts = opts.with_confidence(c);
        }
        if let Some(t) = p.tags {
            opts = opts.with_tags(t);
        }
        let tool_calls = tool_calls_from(p.tool_calls);
        if !tool_calls.is_empty() {
            opts = opts.with_tool_calls(tool_calls);
        }

        match repo.set_json(&p.r#ref, &p.path, &p.value, opts) {
            Ok(commit_id) => format!("Committed: {}", commit_id),
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(description = "Remove a value from state, creating a new commit.")]
    async fn agentstategraph_delete(&self, params: Parameters<DeleteParams>) -> String {
        let p = params.0;
        let repo = match self.handle(p.namespace.as_deref()) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        let category = parse_category(&p.intent_category);
        let opts = CommitOptions::new("mcp-agent", category, &p.intent_description);
        match repo.delete(&p.r#ref, &p.path, opts) {
            Ok(commit_id) => format!("Deleted and committed: {}", commit_id),
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Create a new branch from any ref. Use namespaced names like 'agents/my-agent/workspace' or 'explore/approach-a'."
    )]
    async fn agentstategraph_branch(&self, params: Parameters<BranchParams>) -> String {
        let p = params.0;
        let repo = match self.handle(p.namespace.as_deref()) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.branch(&p.name, &p.from) {
            Ok(id) => format!("Branch '{}' created at {}", p.name, id.short()),
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(description = "List all branches, optionally filtered by namespace prefix.")]
    async fn agentstategraph_list_branches(
        &self,
        params: Parameters<ListBranchesParams>,
    ) -> String {
        let p = params.0;
        let repo = match self.handle(p.namespace.as_deref()) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.list_branches(p.prefix.as_deref()) {
            Ok(branches) => {
                let lines: Vec<String> = branches
                    .iter()
                    .map(|(name, id)| format!("  {} -> {}", name, id.short()))
                    .collect();
                format!("{} branches:\n{}", branches.len(), lines.join("\n"))
            }
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Create a namespace. Each namespace has its own set of branches; namespaces share the store's commits. Returns success even if the namespace already exists."
    )]
    async fn agentstategraph_create_namespace(
        &self,
        params: Parameters<CreateNamespaceParams>,
    ) -> String {
        let repo = match self.handle(None) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.create_namespace(&params.0.name) {
            Ok(()) => format!("Namespace '{}' ready.", params.0.name),
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(description = "List all namespaces known to this repository.")]
    async fn agentstategraph_list_namespaces(&self) -> String {
        let repo = match self.handle(None) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.list_namespaces() {
            Ok(namespaces) => {
                if namespaces.is_empty() {
                    "No namespaces found.".to_string()
                } else {
                    let names: Vec<&str> = namespaces.iter().map(|n| n.as_str()).collect();
                    names.join("\n")
                }
            }
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Delete a namespace and all its refs. Irreversible. The 'default' namespace cannot be deleted."
    )]
    async fn agentstategraph_delete_namespace(
        &self,
        params: Parameters<DeleteNamespaceParams>,
    ) -> String {
        let repo = match self.handle(None) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.delete_namespace(&params.0.name) {
            Ok(true) => format!("Namespace '{}' deleted.", params.0.name),
            Ok(false) => format!("Namespace '{}' not found.", params.0.name),
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Merge a branch from another namespace into a branch in the active namespace. Always refused for now: the policy check that would allow it isn't built yet."
    )]
    async fn agentstategraph_cross_namespace_merge(
        &self,
        params: Parameters<CrossNamespaceMergeParams>,
    ) -> String {
        let p = params.0;
        let mut opts =
            CommitOptions::new("mcp-agent", IntentCategory::Merge, &p.intent_description);
        if let Some(r) = p.reasoning {
            opts = opts.with_reasoning(r);
        }
        match self.repo.cross_namespace_merge(
            &p.source_namespace,
            &p.source_branch,
            &p.target_branch,
            opts,
        ) {
            Ok(commit_id) => format!(
                "Merged '{}/{}' into '{}': {}",
                p.source_namespace, p.source_branch, p.target_branch, commit_id
            ),
            Err(agentstategraph::RepoError::MergeConflicts(conflicts)) => {
                format!(
                    "CONFLICTS ({}):\n{}",
                    conflicts.len(),
                    serde_json::to_string_pretty(&conflicts).unwrap_or_default()
                )
            }
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Merge source branch into target. Uses schema-aware merge. Returns conflicts if auto-resolution fails."
    )]
    async fn agentstategraph_merge(&self, params: Parameters<MergeParams>) -> String {
        let p = params.0;
        let repo = match self.handle(p.namespace.as_deref()) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        let mut opts =
            CommitOptions::new("mcp-agent", IntentCategory::Merge, &p.intent_description);
        if let Some(r) = p.reasoning {
            opts = opts.with_reasoning(r);
        }
        match repo.merge(&p.source, &p.target, opts) {
            Ok(commit_id) => format!("Merged '{}' into '{}': {}", p.source, p.target, commit_id),
            Err(agentstategraph::RepoError::MergeConflicts(conflicts)) => {
                format!(
                    "CONFLICTS ({}):\n{}",
                    conflicts.len(),
                    serde_json::to_string_pretty(&conflicts).unwrap_or_default()
                )
            }
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "List commits with full intent, reasoning, and metadata. Use to understand history of state changes."
    )]
    async fn agentstategraph_log(&self, params: Parameters<LogParams>) -> String {
        let p = params.0;
        let repo = match self.handle(p.namespace.as_deref()) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.log(&p.r#ref, p.limit) {
            Ok(commits) => {
                let entries: Vec<serde_json::Value> = commits
                    .iter()
                    .map(|c| {
                        let entry = serde_json::json!({
                            "id": c.id.short(),
                            "agent": c.agent_id,
                            "device": c.device,
                            "intent": {
                                "category": format!("{:?}", c.intent.category),
                                "description": c.intent.description,
                                "tags": c.intent.tags,
                            },
                            "reasoning": c.reasoning,
                            "confidence": c.confidence,
                            "parents": c.parents.len(),
                            "timestamp": c.timestamp.to_rfc3339(),
                        });
                        crate::http::with_commit_trace(&repo, &c.id, entry)
                    })
                    .collect();
                serde_json::to_string_pretty(&entries).unwrap_or_default()
            }
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Structured diff between two refs. Returns typed DiffOps (SetValue, AddKey, RemoveKey, etc.), not text diffs."
    )]
    async fn agentstategraph_diff(&self, params: Parameters<DiffParams>) -> String {
        let p = params.0;
        let repo = match self.handle(p.namespace.as_deref()) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.diff(&p.ref_a, &p.ref_b) {
            Ok(ops) if ops.is_empty() => "No differences.".to_string(),
            Ok(ops) => {
                format!(
                    "{} changes:\n{}",
                    ops.len(),
                    serde_json::to_string_pretty(&ops).unwrap_or_default()
                )
            }
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Create a lightweight speculation from a ref. Returns a numeric handle_id (e.g. 1, 2, 3) that you MUST use with spec_modify, compare, commit_spec, and discard. Speculations are in-memory — do NOT use agentstategraph_set with a spec ref. Instead, use agentstategraph_spec_modify with the handle_id to make changes within the speculation."
    )]
    async fn agentstategraph_speculate(&self, params: Parameters<SpeculateParams>) -> String {
        let p = params.0;
        let repo = match self.handle(p.namespace.as_deref()) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.speculate(&p.from, p.label.clone()) {
            Ok(handle) => {
                self.spec_namespaces
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(handle.id(), repo.namespace().as_str().to_string());
                format!(
                    "Speculation created: handle_id={} (from '{}', label: {:?})",
                    handle.id(),
                    p.from,
                    p.label
                )
            }
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Modify state within a speculation using its numeric handle_id (from agentstategraph_speculate). Pass operations as [{\"op\": \"set\", \"path\": \"/my/path\", \"value\": \"myvalue\"}]. Changes are isolated until you call commit_spec. Do NOT use agentstategraph_set for speculation changes — use this tool instead."
    )]
    async fn agentstategraph_spec_modify(&self, params: Parameters<SpecModifyParams>) -> String {
        let p = params.0;
        let handle = SpecHandle::from_id(p.handle_id);
        let repo = match self.spec_handle(p.handle_id) {
            Ok(repo) => repo,
            Err(e) => return e,
        };

        for op in &p.operations {
            match op.op.as_str() {
                "set" => {
                    // Store the JSON as JSON. Converting atoms by hand turned
                    // every object or array into a string of its text.
                    let Some(value) = &op.value else {
                        return "Error: 'set' op requires a 'value'".to_string();
                    };
                    if let Err(e) = repo.spec_set_json(handle, &op.path, value) {
                        return crate::server::tool_error(&e);
                    }
                }
                "delete" => {
                    if let Err(e) = repo.spec_delete(handle, &op.path) {
                        return crate::server::tool_error(&e);
                    }
                }
                other => return format!("Error: unknown op '{}'", other),
            }
        }

        format!(
            "Applied {} operations to speculation {}",
            p.operations.len(),
            p.handle_id
        )
    }

    #[tool(
        description = "Compare multiple speculations side-by-side using their numeric handle_ids (from agentstategraph_speculate). Returns, per handle, the diff from base plus the inferred change tokens (destructive, schema-change, ref-rewrite, large, reindex, migration) that commit_spec would evaluate against the policy engine. Use to pre-flight policy gates before promoting a winner."
    )]
    async fn agentstategraph_compare(&self, params: Parameters<CompareParams>) -> String {
        let p = params.0;
        // Each handle is compared in the repository that holds it, so one
        // call can cover speculations from different namespaces.
        let mut entries = Vec::with_capacity(p.handle_ids.len());
        for &id in &p.handle_ids {
            let repo = match self.spec_handle(id) {
                Ok(repo) => repo,
                Err(e) => return e,
            };
            let comparison = match repo.compare_speculations(&[SpecHandle::from_id(id)]) {
                Ok(comparison) => comparison,
                Err(e) => return crate::server::tool_error(&e),
            };
            entries.extend(comparison.entries.iter().map(|e| {
                // Policy pre-flight: emit the same tokens that
                // commit_spec would infer, so an agent can see
                // which handles will hit which policies before
                // it commits to a promotion.
                let tokens = infer_tokens_from_diff(&e.diff_from_base);
                serde_json::json!({
                    "handle": e.handle.id(),
                    "label": e.label,
                    "changes": e.diff_from_base.len(),
                    "tokens": tokens,
                    "diff": e.diff_from_base,
                })
            }));
        }
        serde_json::to_string_pretty(&entries).unwrap_or_default()
    }

    #[tool(
        description = "Promote a speculation to a real commit on its base branch using its numeric handle_id. Before promoting, the speculation's diff is turned into a ChangeProposal (with inferred tokens: destructive, schema-change, ref-rewrite, large, reindex, migration) and evaluated against the policy engine. If the decision is Deny or RequireApproval the speculation is NOT promoted and the Decision JSON is returned, as an error result, so the caller can apply the fallback branch. If the change carries tokens and no policy covers them, the server's fail-safe decides (default: deny, not promoted). A change with no tokens is promoted when no policy matches. The speculation is consumed only when promoted."
    )]
    async fn agentstategraph_commit_spec(
        &self,
        params: Parameters<CommitSpecParams>,
    ) -> Result<String, String> {
        let p = params.0;
        let handle = SpecHandle::from_id(p.handle_id);
        let repo = self.spec_handle(p.handle_id)?;

        // Infer the ChangeProposal from the live speculation diff.
        let tokens = match speculation_tokens(&repo, handle) {
            Ok(t) => t,
            Err(e) => return Err(crate::server::tool_error(&e)),
        };
        let intent = p.intent_description.clone();
        let mut proposal = ChangeProposal::new(
            "promote_speculation",
            "mcp-agent",
            &intent,
            p.handle_id.to_string(),
        );
        proposal.tokens = tokens;
        proposal.alternatives = p
            .alternatives
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(|id| id.to_string())
            .collect();
        if let Some(af) = p.attached_fields.clone() {
            proposal.attached_fields = af;
        }

        // Ref to evaluate policies against (same ref we will commit back to).
        let eval_ref = p.base_ref.clone().unwrap_or_else(|| "main".to_string());

        // A refusal is an error result (`isError`): the speculation wasn't
        // promoted, and the Decision JSON says why.
        match self.policies.evaluate_change(&eval_ref, &proposal) {
            // A flagged change that no policy covers: the fail-safe decides.
            // An unflagged change can't match any policy (policies match
            // changes by token), so the fail-safe would refuse every
            // ordinary promotion; it is promoted.
            Ok(Decision::NoPolicyMatch)
                if self.policy_fail_safe == "deny" && !proposal.tokens.is_empty() =>
            {
                log_fail_safe("deny");
                Err(serde_json::to_string_pretty(&serde_json::json!({
                    "original": { "kind": "no_policy_match" },
                    "translated": {
                        "kind": "deny",
                        "matched_policy": "<fail-safe:deny>",
                        "reason": format!(
                            "no policy covers this change's tokens ({}); fail-safe deny applied at MCP layer",
                            proposal.tokens.join(", ")
                        ),
                    },
                    "fail_safe": "deny",
                    "tokens": proposal.tokens,
                }))
                .unwrap_or_else(|_| "null".to_string()))
            }
            Ok(decision @ (Decision::Allow { .. } | Decision::NoPolicyMatch)) => {
                if decision == Decision::NoPolicyMatch && !proposal.tokens.is_empty() {
                    log_fail_safe("allow");
                }
                // Allowed — run the existing promotion path.
                let category = parse_category(&p.intent_category);
                let mut opts = CommitOptions::new("mcp-agent", category, &p.intent_description);
                if let Some(r) = p.reasoning {
                    opts = opts.with_reasoning(r);
                }
                if let Some(c) = p.confidence {
                    opts = opts.with_confidence(c);
                }
                match repo.commit_speculation(handle, opts) {
                    Ok(commit_id) => {
                        self.forget_spec(p.handle_id);
                        Ok(format!("Speculation committed: {}", commit_id))
                    }
                    Err(e) => Err(crate::server::tool_error(&e)),
                }
            }
            Ok(decision @ (Decision::Deny { .. } | Decision::RequireApproval { .. })) => {
                Err(serde_json::to_string_pretty(&decision).unwrap_or_else(|_| "null".to_string()))
            }
            Err(e) => Err(crate::server::tool_error(&e)),
        }
    }

    #[tool(
        description = "Discard a speculation by its numeric handle_id. All changes freed immediately. Use this for the 'losers' after promoting a winner with commit_spec."
    )]
    async fn agentstategraph_discard(&self, params: Parameters<DiscardParams>) -> String {
        let p = params.0;
        let handle = SpecHandle::from_id(p.handle_id);
        let repo = match self.spec_handle(p.handle_id) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.discard_speculation(handle) {
            Ok(()) => {
                self.forget_spec(p.handle_id);
                format!("Speculation {} discarded", p.handle_id)
            }
            Err(e) => crate::server::tool_error(&e),
        }
    }

    // -- Query tools --

    #[tool(
        description = "Query commits with composable filters. Filter by agent, intent category, tags, reasoning text, confidence range, date range, and more. All filters are AND-combined."
    )]
    async fn agentstategraph_query(&self, params: Parameters<QueryParams>) -> String {
        let p = params.0;
        let repo = match self.handle(p.namespace.as_deref()) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        let filters = QueryFilters {
            agent_id: p.agent_id,
            intent_category: p.intent_category,
            tags: p.tags,
            reasoning_contains: p.reasoning_contains,
            confidence_range: p.confidence_min.zip(p.confidence_max),
            authority_principal: p.authority_principal,
            has_deviations: p.has_deviations,
            ..Default::default()
        };
        let limit = p.limit.unwrap_or(20);
        let ref_name = p.r#ref.unwrap_or_else(|| "main".to_string());

        match repo.query_commits(&ref_name, &filters, limit) {
            Ok(commits) => {
                let entries: Vec<serde_json::Value> = commits
                    .iter()
                    .map(|c| {
                        serde_json::json!({
                            "id": c.id.short(),
                            "agent": c.agent_id,
                            "device": c.device,
                            "intent": {
                                "category": format!("{:?}", c.intent.category),
                                "description": c.intent.description,
                                "tags": c.intent.tags,
                            },
                            "reasoning": c.reasoning,
                            "confidence": c.confidence,
                            "timestamp": c.timestamp.to_rfc3339(),
                        })
                    })
                    .collect();
                serde_json::to_string_pretty(&entries).unwrap_or_default()
            }
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Blame — find which commit last modified a value at a path and why. Returns the agent, intent, reasoning, and timestamp."
    )]
    async fn agentstategraph_blame(&self, params: Parameters<BlameParams>) -> String {
        let p = params.0;
        let repo = match self.handle(p.namespace.as_deref()) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        let ref_name = p.r#ref.unwrap_or_else(|| "main".to_string());
        match repo.blame_with_trace(&ref_name, &p.path) {
            Ok((entry, trace)) => {
                let mut entry = serde_json::to_value(&entry).unwrap_or_default();
                if let Some(trace) = trace {
                    entry["trace_id"] = trace.trace_id.into();
                    entry["span_id"] = trace.span_id.into();
                }
                serde_json::to_string_pretty(&entry).unwrap_or_default()
            }
            Err(e) => crate::server::tool_error(&e),
        }
    }

    // -- Epoch tools --

    #[tool(
        description = "Create a new epoch to group related work. Commits are associated by intent lineage."
    )]
    async fn agentstategraph_create_epoch(&self, params: Parameters<CreateEpochParams>) -> String {
        let p = params.0;
        let repo = match self.handle(None) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.create_epoch(&p.id, &p.description, p.root_intents) {
            Ok(epoch) => format!("Epoch '{}' created (status: {:?})", epoch.id, epoch.status),
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Seal an epoch, making it read-only and tamper-evident. Cannot be undone."
    )]
    async fn agentstategraph_seal_epoch(&self, params: Parameters<SealEpochParams>) -> String {
        let p = params.0;
        let repo = match self.handle(None) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.seal_epoch(&p.id, &p.summary) {
            Ok(()) => format!("Epoch '{}' sealed", p.id),
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Archive a sealed epoch, transitioning it from Sealed to Archived. An archived epoch is considered in cold storage: it remains queryable but signals that its state is finalized and no longer actively referenced. Only Sealed epochs can be archived."
    )]
    async fn agentstategraph_archive_epoch(
        &self,
        params: Parameters<ArchiveEpochParams>,
    ) -> String {
        let p = params.0;
        let repo = match self.handle(None) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.archive_epoch(&p.id) {
            Ok(()) => format!("Epoch '{}' archived", p.id),
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Export a sealed or archived epoch as a self-contained JSON audit bundle. The bundle contains the epoch metadata and the full Commit records for every commit associated with the epoch, making it independently verifiable without access to the live store."
    )]
    async fn agentstategraph_export_epoch(&self, params: Parameters<ExportEpochParams>) -> String {
        let p = params.0;
        let repo = match self.handle(None) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.export_epoch(&p.id) {
            Ok(bundle) => bundle.to_string(),
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Set the active epoch for this server. Subsequent commits through this process will be associated with this epoch via commits.epoch_id, enabling audit rollup by epoch. The epoch must already exist (call create_epoch first) and must not be sealed. Returns the previous active epoch id, if any."
    )]
    async fn agentstategraph_enter_epoch(&self, params: Parameters<EnterEpochParams>) -> String {
        let p = params.0;
        // Validate: epoch exists and is not sealed.
        let repo = match self.handle(None) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        let epoch = match repo.get_epoch(&p.epoch_id) {
            Ok(e) => e,
            Err(e) => return crate::server::tool_error(&e),
        };
        if matches!(
            epoch.status,
            agentstategraph_core::EpochStatus::Sealed | agentstategraph_core::EpochStatus::Archived
        ) {
            return format!("Error: epoch '{}' is sealed or archived", p.epoch_id);
        }
        let prev = match self.repo.active_epoch() {
            Ok(p) => p,
            Err(e) => return crate::server::tool_error(&e),
        };
        match self.repo.set_active_epoch(Some(p.epoch_id.clone())) {
            Ok(()) => serde_json::json!({
                "entered": p.epoch_id,
                "previous": prev,
            })
            .to_string(),
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Clear the active epoch for this server. Subsequent commits will not be associated with any epoch (commits.epoch_id = NULL). Returns the epoch id that was active, if any."
    )]
    async fn agentstategraph_exit_epoch(&self) -> String {
        let prev = match self.repo.active_epoch() {
            Ok(p) => p,
            Err(e) => return crate::server::tool_error(&e),
        };
        match self.repo.set_active_epoch(None) {
            Ok(()) => serde_json::json!({ "exited": prev }).to_string(),
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Set the active session for this server. Subsequent commits will be associated with this session via commits.session_id. The session must exist and must not have ended. Returns the previous active session id, if any."
    )]
    async fn agentstategraph_enter_session(
        &self,
        params: Parameters<EnterSessionParams>,
    ) -> String {
        let p = params.0;
        let session = match self.repo.sessions().get(&p.session_id) {
            Ok(opt) => match opt {
                Some(s) => s,
                None => return format!("Error: session '{}' not found", p.session_id),
            },
            Err(e) => return crate::server::tool_error(&e),
        };
        if !matches!(session.status, agentstategraph_core::SessionStatus::Active) {
            return format!(
                "Error: session '{}' is not Active (status: {:?})",
                p.session_id, session.status
            );
        }
        let prev = match self.repo.active_session() {
            Ok(p) => p,
            Err(e) => return crate::server::tool_error(&e),
        };
        match self.repo.set_active_session(Some(p.session_id.clone())) {
            Ok(()) => serde_json::json!({
                "entered": p.session_id,
                "previous": prev,
            })
            .to_string(),
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Clear the active session for this server. Subsequent commits will not be associated with any session."
    )]
    async fn agentstategraph_exit_session(&self) -> String {
        let prev = match self.repo.active_session() {
            Ok(p) => p,
            Err(e) => return crate::server::tool_error(&e),
        };
        match self.repo.set_active_session(None) {
            Ok(()) => serde_json::json!({ "exited": prev }).to_string(),
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(description = "List all epochs with their status, dates, and commit counts.")]
    async fn agentstategraph_list_epochs(&self) -> String {
        let repo = match self.handle(None) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.list_epochs() {
            Ok(entries) => {
                let json: Vec<serde_json::Value> = entries
                    .iter()
                    .map(|e| {
                        serde_json::json!({
                            "id": e.id,
                            "description": e.description,
                            "status": format!("{:?}", e.status),
                            "commits": e.commit_count,
                            "agents": e.agents,
                            "tags": e.tags,
                            "created": e.created_at.to_rfc3339(),
                            "sealed": e.sealed_at.map(|t| t.to_rfc3339()),
                        })
                    })
                    .collect();
                serde_json::to_string_pretty(&json).unwrap_or_default()
            }
            Err(e) => crate::server::tool_error(&e),
        }
    }

    // -- Session tools --

    #[tool(
        description = "Create a new agent session. Returns the session id. Pass namespace_id to scope the session to a specific namespace."
    )]
    async fn agentstategraph_create_session(
        &self,
        params: Parameters<CreateSessionMcpParams>,
    ) -> String {
        let p = params.0;
        let scope_namespace = match p
            .namespace_id
            .as_deref()
            .map(|s| Namespace::new(s))
            .transpose()
        {
            Ok(ns) => ns,
            Err(e) => return crate::server::tool_error(&e),
        };
        let head = match self.repo.head(&p.working_branch) {
            Ok(id) => id,
            Err(e) => return crate::server::tool_error(&e),
        };
        let create_params = CreateSessionParams {
            parent_session: p.parent_session,
            delegated_intent: p.delegated_intent,
            report_to: None,
            path_scope: p.path_scope,
            scope_namespace,
        };
        match self
            .repo
            .sessions()
            .create(&p.agent_id, &p.working_branch, head, create_params)
        {
            Ok(session) => serde_json::json!({
                "id": session.id,
                "agent": session.agent_id,
                "branch": session.working_branch,
                "namespace": session.scope_namespace.as_ref().map(|n| n.as_str()),
                "status": "Active",
            })
            .to_string(),
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "List active agent sessions. Shows parent-child relationships and path scoping."
    )]
    async fn agentstategraph_sessions(&self, params: Parameters<SessionListParams>) -> String {
        let sessions = match self.repo.sessions().list(params.0.agent_id.as_deref()) {
            Ok(s) => s,
            Err(e) => return crate::server::tool_error(&e),
        };
        let json: Vec<serde_json::Value> = sessions
            .iter()
            .map(|s| {
                serde_json::json!({
                    "id": s.id,
                    "agent": s.agent_id,
                    "branch": s.working_branch,
                    "parent_session": s.parent_session,
                    "delegated_intent": s.delegated_intent,
                    "report_to": s.report_to,
                    "path_scope": s.path_scope,
                    "created": s.created_at.to_rfc3339(),
                })
            })
            .collect();
        serde_json::to_string_pretty(&json).unwrap_or_default()
    }

    // -- Explorer tools (0.4.0) --

    #[tool(
        description = "List all paths in the state tree under a prefix. Use to explore what data exists. Returns leaf paths (values, not intermediate maps)."
    )]
    async fn agentstategraph_list_paths(&self, params: Parameters<ListPathsParams>) -> String {
        let p = params.0;
        let repo = match self.handle(p.namespace.as_deref()) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.list_paths(&p.r#ref, &p.prefix, p.max_depth) {
            Ok(paths) => format!("{} paths:\n{}", paths.len(), paths.join("\n")),
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Get an entire subtree as nested JSON. Efficient batch alternative to reading individual paths."
    )]
    async fn agentstategraph_get_tree(&self, params: Parameters<GetTreeParams>) -> String {
        let p = params.0;
        let repo = match self.handle(p.namespace.as_deref()) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.get_tree(&p.r#ref, &p.prefix) {
            Ok(json) => serde_json::to_string_pretty(&json).unwrap_or_default(),
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Search state values and key names for a query string. Case-insensitive. Returns matching paths and values."
    )]
    async fn agentstategraph_search(&self, params: Parameters<SearchValuesParams>) -> String {
        let p = params.0;
        let repo = match self.handle(p.namespace.as_deref()) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.search_values(&p.r#ref, &p.query, p.max_results) {
            Ok(results) if results.is_empty() => "No matches found.".to_string(),
            Ok(results) => {
                let entries: Vec<serde_json::Value> = results
                    .iter()
                    .map(|(path, value)| serde_json::json!({"path": path, "value": value}))
                    .collect();
                serde_json::to_string_pretty(&entries).unwrap_or_default()
            }
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Get summary statistics: commit count, branch count, path count, epoch count, agent list, and latest commit."
    )]
    async fn agentstategraph_stats(&self, params: Parameters<StatsParams>) -> String {
        let p = params.0;
        let repo = match self.handle(p.namespace.as_deref()) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.stats(&p.r#ref) {
            Ok(json) => serde_json::to_string_pretty(&json).unwrap_or_default(),
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Get the commit DAG for visualization. Returns nodes with parents, agent, category, and timestamps."
    )]
    async fn agentstategraph_commit_graph(&self, params: Parameters<CommitGraphParams>) -> String {
        let p = params.0;
        let repo = match self.handle(p.namespace.as_deref()) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.commit_graph(&p.r#ref, p.depth) {
            Ok(nodes) => serde_json::to_string_pretty(&nodes).unwrap_or_default(),
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Project-history metrics from the distilled history tables: commit velocity (by day or week), intent mix, authorship, and the milestone timeline. Refreshes from the commit chain by default; pass a namespace to scope it."
    )]
    async fn agentstategraph_history(&self, params: Parameters<HistoryParams>) -> String {
        let p = params.0;
        match self.repo.history_report(
            p.namespace.as_deref(),
            &p.by,
            p.milestones,
            p.refresh,
            p.store,
        ) {
            Ok(json) => serde_json::to_string_pretty(&json).unwrap_or_default(),
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "GC dry-run: report what a garbage collection would reclaim (live/reclaimable objects, estimated reclaimable bytes, estimated post-vacuum size) WITHOUT mutating anything. Refuses to recommend a sweep if history isn't fully distilled."
    )]
    async fn agentstategraph_gc_dry_run(&self, _params: Parameters<GcParams>) -> String {
        let repo = match self.handle(None) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.gc_dry_run() {
            Ok(json) => serde_json::to_string_pretty(&json).unwrap_or_default(),
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "GC sweep under a retention policy (keep_recent / checkpoint_every / keep_milestones). DESTRUCTIVE when mutate=true: DELETES object versions no longer reachable from the kept commits (ref tips, sealed epochs, milestones, and the kept history are always preserved and stay fully materializable). Refuses to mutate unless every commit is distilled. mutate defaults to false (preview)."
    )]
    async fn agentstategraph_gc_sweep(&self, params: Parameters<GcSweepParams>) -> String {
        let p = params.0;
        let default = RetentionPolicy::default();
        let policy = RetentionPolicy {
            keep_recent: p.keep_recent.unwrap_or(default.keep_recent),
            checkpoint_every: p.checkpoint_every.unwrap_or(default.checkpoint_every),
            keep_milestones: p.keep_milestones.unwrap_or(default.keep_milestones),
        };
        let repo = match self.handle(None) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.gc_sweep(policy, p.mutate, p.vacuum) {
            Ok(json) => serde_json::to_string_pretty(&json).unwrap_or_default(),
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Compact the store, returning freed pages to the OS (VACUUM). Run after a sweep to actually shrink the file. Reports bytes before/after/reclaimed."
    )]
    async fn agentstategraph_gc_vacuum(&self, _params: Parameters<GcParams>) -> String {
        let repo = match self.handle(None) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.gc_vacuum() {
            Ok(json) => serde_json::to_string_pretty(&json).unwrap_or_default(),
            Err(e) => crate::server::tool_error(&e),
        }
    }

    #[tool(
        description = "Get the intent decomposition tree. Shows how intents are broken down into sub-tasks across agents."
    )]
    async fn agentstategraph_intent_tree(&self, params: Parameters<IntentTreeParams>) -> String {
        let p = params.0;
        let repo = match self.handle(p.namespace.as_deref()) {
            Ok(repo) => repo,
            Err(e) => return e,
        };
        match repo.intent_tree(&p.r#ref, p.root_commit_id.as_deref()) {
            Ok(json) => serde_json::to_string_pretty(&json).unwrap_or_default(),
            Err(e) => crate::server::tool_error(&e),
        }
    }

    // -- Plan & Task tools --

    #[tool(
        description = "Create a new plan — a named container for tasks with a state machine. Plans track structured work: drift reconciliation, upgrades, incident response."
    )]
    async fn agentstategraph_create_plan(&self, params: Parameters<CreatePlanParams>) -> String {
        self.impl_create_plan(params.0)
    }

    #[tool(
        description = "List all plans, optionally filtered by status (Active, Completed, Archived)."
    )]
    async fn agentstategraph_list_plans(&self, params: Parameters<ListPlansParams>) -> String {
        self.impl_list_plans(params.0)
    }

    #[tool(description = "Get a plan's details including status and task summary.")]
    async fn agentstategraph_get_plan(&self, params: Parameters<GetPlanParams>) -> String {
        self.impl_get_plan(params.0)
    }

    #[tool(
        description = "Add a task to a plan. Tasks have a strict state machine: pending → in_progress → done. Supports priority, blockers, parent tasks, and agent assignment."
    )]
    async fn agentstategraph_add_task(&self, params: Parameters<AddTaskParams>) -> String {
        self.impl_add_task(params.0)
    }

    #[tool(
        description = "List all tasks in a plan with their status, priority, assignment, and proof."
    )]
    async fn agentstategraph_list_tasks(&self, params: Parameters<ListTasksParams>) -> String {
        self.impl_list_tasks(params.0)
    }

    #[tool(
        description = "Start a task — transition from pending to in_progress. Validates that all blockers are resolved."
    )]
    async fn agentstategraph_start_task(&self, params: Parameters<TaskActionParams>) -> String {
        self.impl_start_task(params.0)
    }

    #[tool(
        description = "Complete a task with proof. Proof documents what was accomplished: a commit hash, file path, test name, or text description. Auto-completes the plan when the last task finishes."
    )]
    async fn agentstategraph_complete_task(
        &self,
        params: Parameters<CompleteTaskParams>,
    ) -> String {
        self.impl_complete_task(params.0)
    }

    #[tool(description = "Abandon a task with a reason. Terminal state — cannot be restarted.")]
    async fn agentstategraph_abandon_task(&self, params: Parameters<AbandonTaskParams>) -> String {
        self.impl_abandon_task(params.0)
    }

    #[tool(
        description = "Assign a task to an agent. The agent can then query for their next task."
    )]
    async fn agentstategraph_assign_task(&self, params: Parameters<AssignTaskParams>) -> String {
        self.impl_assign_task(params.0)
    }

    #[tool(
        description = "Get the next pending task in a plan, optionally filtered by assigned agent. Returns the highest-priority unblocked task."
    )]
    async fn agentstategraph_next_task(&self, params: Parameters<NextTaskParams>) -> String {
        self.impl_next_task(params.0)
    }

    // -- Policy tools (POLICY_V1.md §6 + §22.5) --

    #[tool(
        description = "Propose a new policy. Writes an unratified policy node at /policies/<path>. Body is a full Policy JSON (path, situation, situation_selector, allow/deny/require_approval, triggers, required_fields, severity, etc.). Returns path@version."
    )]
    async fn agentstategraph_policy_propose(
        &self,
        params: Parameters<PolicyProposeParams>,
    ) -> String {
        self.impl_policy_propose(params.0)
    }

    #[tool(
        description = "Ratify an unratified policy proposal. The ratifier string (human or agent id) and free-form reasoning are recorded on the policy node."
    )]
    async fn agentstategraph_policy_ratify(
        &self,
        params: Parameters<PolicyRatifyParams>,
    ) -> String {
        self.impl_policy_ratify(params.0)
    }

    #[tool(
        description = "Supersede an active policy with a new version. The prior version is moved to /policies/<path>/history/<n>; the new policy is written at the active path with version+1 and supersedes: <old>@<old_version>. Returns new path@version."
    )]
    async fn agentstategraph_policy_supersede(
        &self,
        params: Parameters<PolicySupersedeParams>,
    ) -> String {
        self.impl_policy_supersede(params.0)
    }

    #[tool(
        description = "List policies. Filter by path prefix and status (\"active\", \"proposed\", or \"all\" — default \"active\"). Optional `tenant_filter` (0.7.5 §3b): when set, only policies with tenant_id matching or tenant_id=None (globals) are returned; when omitted, all policies are visible."
    )]
    async fn agentstategraph_policy_list(&self, params: Parameters<PolicyListParams>) -> String {
        self.impl_policy_list(params.0)
    }

    #[tool(
        description = "Read a policy. Returns the active version by default; pass `version` to pin a historical read."
    )]
    async fn agentstategraph_policy_show(&self, params: Parameters<PolicyShowParams>) -> String {
        self.impl_policy_show(params.0)
    }

    #[tool(
        description = "Walk the supersedes chain for a policy path. Returns the full version history oldest-first."
    )]
    async fn agentstategraph_policy_history(
        &self,
        params: Parameters<PolicyHistoryParams>,
    ) -> String {
        self.impl_policy_history(params.0)
    }

    #[tool(
        description = "Authorization evaluation. Given a situation (flat string map), a proposed action, and the agent id, returns a Decision (Allow / Deny / RequireApproval / NoPolicyMatch). NoPolicyMatch is translated per the server's fail-safe config (default: deny); the original kind is surfaced in the response. Optional `tenant_filter` (0.7.5 §3b): when set, only policies with tenant_id matching or tenant_id=None (globals) contribute to the decision."
    )]
    async fn agentstategraph_policy_evaluate(
        &self,
        params: Parameters<PolicyEvaluateParams>,
    ) -> String {
        self.impl_policy_evaluate(params.0)
    }

    #[tool(
        description = "Change-proposal evaluation. Takes a full ChangeProposal (action, agent_id, intent, preferred_option, alternatives, tokens, attached_fields) and returns a Decision with a fallback when RequireApproval. NoPolicyMatch is translated per the server's fail-safe config (default: deny). Optional `tenant_filter` (0.7.5 §3b): when set, only policies with tenant_id matching or tenant_id=None (globals) are consulted."
    )]
    async fn agentstategraph_policy_evaluate_change(
        &self,
        params: Parameters<PolicyEvaluateChangeParams>,
    ) -> String {
        self.impl_policy_evaluate_change(params.0)
    }

    #[tool(
        description = "Pre-flight: given a set of change tokens, list every active policy whose triggers would match. Lets agents surface which policies a change will hit before committing to a proposal."
    )]
    async fn agentstategraph_policy_check_tokens(
        &self,
        params: Parameters<PolicyCheckTokensParams>,
    ) -> String {
        self.impl_policy_check_tokens(params.0)
    }

    #[tool(
        description = "Sign the active policy at `path` using the server's registered PolicySigner. Canonicalizes the policy (excluding the `signature` field), signs the canonical bytes, and writes the policy back with the signature attached. Returns {\"ok\": true, \"signature\": {...}} on success or {\"error\": \"...\"} when no signer is registered or the policy doesn't exist."
    )]
    async fn agentstategraph_policy_sign(&self, params: Parameters<PolicySignParams>) -> String {
        self.impl_policy_sign(params.0)
    }

    #[tool(
        description = "Verify the signature on the active policy at `path` using the server's registered SignatureVerifier. Returns {\"valid\": true} on success, {\"valid\": false, \"reason\": \"...\"} on rejection, or {\"valid\": null, \"reason\": \"no verifier registered\"} when no verifier is wired."
    )]
    async fn agentstategraph_policy_verify(
        &self,
        params: Parameters<PolicyVerifyParams>,
    ) -> String {
        self.impl_policy_verify(params.0)
    }

    // -- Taint / Quarantine / Watch tools (0.7.75 §6) --

    #[tool(
        description = "Apply a taint to `path` with an effect that changes how agents interact with it. Effects: 'warn' (advisory), 'block' (rejects writes), 'review' (requires confidence >= 0.9), 'isolate' (excludes from query/search)."
    )]
    async fn agentstategraph_taint(&self, params: Parameters<TaintApplyParams>) -> String {
        self.impl_taint(params.0)
    }

    #[tool(
        description = "Remove a taint by name from `path`. Requires a reason; optional proof (commit id) for audit."
    )]
    async fn agentstategraph_untaint(&self, params: Parameters<TaintRemoveParams>) -> String {
        self.impl_untaint(params.0)
    }

    #[tool(
        description = "Quarantine `path` — restricts reads and writes to the supplied `authorized_agents` list. Stronger than taint; all rejected access attempts are logged as commits."
    )]
    async fn agentstategraph_quarantine(
        &self,
        params: Parameters<QuarantineApplyParams>,
    ) -> String {
        self.impl_quarantine(params.0)
    }

    #[tool(
        description = "Release a quarantine. Caller should supply evidence the issue is resolved via the `proof` field."
    )]
    async fn agentstategraph_unquarantine(&self, params: Parameters<TaintRemoveParams>) -> String {
        self.impl_unquarantine(params.0)
    }

    #[tool(
        description = "Apply an advisory watch to `path`. Lighter than taint — purely advisory, does not restrict access. Watches with a numeric `threshold` auto-escalate to a Warn-effect taint when a subsequent set_json crosses the threshold."
    )]
    async fn agentstategraph_watch(&self, params: Parameters<WatchApplyParams>) -> String {
        self.impl_watch(params.0)
    }

    #[tool(description = "Remove a watch by name.")]
    async fn agentstategraph_unwatch(&self, params: Parameters<WatchRemoveParams>) -> String {
        self.impl_unwatch(params.0)
    }

    #[tool(
        description = "List active taints / quarantines / watches. Optional filters: `path` prefix, `kind` (taint|quarantine|watch), `effect`, `include_expired`."
    )]
    async fn agentstategraph_list_taints(&self, params: Parameters<ListTaintsParams>) -> String {
        self.impl_list_taints(params.0)
    }

    #[tool(
        description = "Check the full taint status for `path`, including ancestor taints. Returns whether a write is allowed for the given agent at the given confidence, plus aggregated taint / quarantine / watch lists."
    )]
    async fn agentstategraph_check_taint(&self, params: Parameters<CheckTaintParams>) -> String {
        self.impl_check_taint(params.0)
    }

    #[tool(
        description = "Policy × Taint composition (0.7.75 §8). Evaluates a ChangeProposal against the policy store AND checks each `affected_paths` entry for taints / quarantines. Returns `{decision: {...}, taint_status: [...], can_proceed: bool}` where `can_proceed` is the conjunction of `decision.kind != deny` and all taint checks' `can_write`."
    )]
    async fn agentstategraph_policy_evaluate_change_with_taints(
        &self,
        params: Parameters<PolicyEvaluateChangeWithTaintsParams>,
    ) -> String {
        self.impl_policy_evaluate_change_with_taints(params.0)
    }

    // -- Reminder tools --

    #[tool(
        description = "Create a new reminder. Reminders are pull-based: agents call reminder_remind_me at checkpoints to retrieve due items. Use `schedule` for repeating reminders (once/interval:<secs>/daily:HH:MM/weekly:Weekday:HH:MM). Set `autonomous: false` to require user approval before execution."
    )]
    async fn agentstategraph_reminder_create(
        &self,
        params: Parameters<ReminderCreateParams>,
    ) -> String {
        self.impl_reminder_create(params.0)
    }

    #[tool(
        description = "List reminders with optional filters. Filter by status (pending/due/awaiting_permission/in_progress/completed/snoozed/cancelled), creator, ref_id (returns reminders referencing that object), or tags."
    )]
    async fn agentstategraph_reminder_list(
        &self,
        params: Parameters<ReminderListParams>,
    ) -> String {
        self.impl_reminder_list(params.0)
    }

    #[tool(
        description = "Get all currently due reminders ordered by priority. Automatically promotes past-due pending reminders and wakes expired snoozed reminders. Call this at the start of each session or after completing major tasks."
    )]
    async fn agentstategraph_reminder_remind_me(&self) -> String {
        self.impl_reminder_remind_me()
    }

    #[tool(
        description = "Snooze a reminder until a later time (RFC3339). The reminder will re-appear in remind_me after that time."
    )]
    async fn agentstategraph_reminder_snooze(
        &self,
        params: Parameters<ReminderSnoozeParams>,
    ) -> String {
        self.impl_reminder_snooze(params.0)
    }

    #[tool(
        description = "Approve a non-autonomous reminder for execution. Required for reminders created with autonomous=false. Records who approved."
    )]
    async fn agentstategraph_reminder_approve(
        &self,
        params: Parameters<ReminderApproveParams>,
    ) -> String {
        self.impl_reminder_approve(params.0)
    }

    #[tool(
        description = "Cancel a reminder permanently. Use this when a reminder is no longer relevant (e.g., the task it referenced is already done)."
    )]
    async fn agentstategraph_reminder_cancel(
        &self,
        params: Parameters<ReminderCancelParams>,
    ) -> String {
        self.impl_reminder_cancel(params.0)
    }

    #[tool(
        description = "Record the result of executing a reminder. Result must be one of: success, failed, deferred, snoozed, cancelled. On success, repeating reminders are automatically rescheduled. Optionally attach the task_id created for this execution."
    )]
    async fn agentstategraph_reminder_record_execution(
        &self,
        params: Parameters<ReminderRecordParams>,
    ) -> String {
        self.impl_reminder_record(params.0)
    }

    // -- Sync (DESIGN.md Plan G t-008) ------------------------------------

    /// The repository a sync tool works in, shared for the blocking pool.
    /// Sync moves refs, commits and objects for the whole store, so it stays
    /// on `Repository` (DESIGN.md Plan F t-001): a namespace gets a fork.
    fn sync_repo(&self, namespace: Option<&str>) -> Result<Arc<Repository>, String> {
        Ok(match namespace {
            Some(name) => {
                let ns =
                    Namespace::new(name).map_err(|e| format!("Invalid namespace '{name}': {e}"))?;
                Arc::new(self.repo.fork_namespace(ns))
            }
            None => Arc::clone(&self.repo),
        })
    }

    #[tool(
        description = "Add a sync remote, or change where it is: a hub this store can fetch from, push to and pull from by name. Give the environment variable that holds the hub's API key, never the key."
    )]
    async fn agentstategraph_remote_add(&self, params: Parameters<RemoteAddParams>) -> String {
        let p = params.0;
        match crate::sync_ops::add_remote(&self.repo, &p.name, &p.url, &p.store, p.token_env) {
            Ok(v) => serde_json::to_string_pretty(&v).unwrap_or_default(),
            Err(e) => e.to_tool_text(),
        }
    }

    #[tool(
        description = "List the sync remotes, with where each of their branches was at the last fetch or push."
    )]
    async fn agentstategraph_remote_list(&self) -> String {
        match crate::sync_ops::remotes(&self.repo) {
            Ok(v) => serde_json::to_string_pretty(&v).unwrap_or_default(),
            Err(e) => e.to_tool_text(),
        }
    }

    #[tool(description = "Remove a sync remote and where its branches were last seen.")]
    async fn agentstategraph_remote_remove(&self, params: Parameters<RemoteNameParams>) -> String {
        match crate::sync_ops::remove_remote(&self.repo, &params.0.name) {
            Ok(v) => serde_json::to_string_pretty(&v).unwrap_or_default(),
            Err(e) => e.to_tool_text(),
        }
    }

    #[tool(
        description = "Fetch branches from a sync remote, recording where they are as remotes/<remote>/<branch>, without changing local branches. The remote's taints, reminders and epochs are merged in."
    )]
    async fn agentstategraph_fetch(&self, params: Parameters<FetchParams>) -> String {
        let p = params.0;
        let repo = match self.sync_repo(p.namespace.as_deref()) {
            Ok(r) => r,
            Err(e) => return format!("Error: {e}"),
        };
        let done =
            tokio::task::spawn_blocking(move || crate::sync_ops::fetch(&repo, &p.remote, &p.refs))
                .await;
        match done {
            Ok(Ok(v)) => serde_json::to_string_pretty(&v).unwrap_or_default(),
            Ok(Err(e)) => e.to_tool_text(),
            Err(e) => format!("Error: the fetch stopped: {e}"),
        }
    }

    #[tool(
        description = "Push a branch to a sync remote. Only moves the remote forward: if another store pushed first, pull and push again. Refuses anything under /_meta/_secret, local-only branches, and credential-like values unless each finding is overridden with a reason."
    )]
    async fn agentstategraph_push(&self, params: Parameters<PushParams>) -> String {
        let p = params.0;
        let repo = match self.sync_repo(p.namespace.as_deref()) {
            Ok(r) => r,
            Err(e) => return format!("Error: {e}"),
        };
        let overrides = p
            .overrides
            .into_iter()
            .map(|o| agentstategraph::sync::PushOverride {
                finding: o.finding,
                reason: o.reason,
            })
            .collect();
        let done = tokio::task::spawn_blocking(move || {
            crate::sync_ops::push(&repo, &p.remote, &p.r#ref, overrides)
        })
        .await;
        match done {
            Ok(Ok(v)) => serde_json::to_string_pretty(&v).unwrap_or_default(),
            Ok(Err(e)) => e.to_tool_text(),
            Err(e) => format!("Error: the push stopped: {e}"),
        }
    }

    #[tool(
        description = "Pull a branch from a sync remote: fetch it, renumber local tasks whose ids the remote also used, and merge it into the local branch. A store that began on its own shares no history with the remote; pass allow_unrelated to join the two histories the first time."
    )]
    async fn agentstategraph_pull(&self, params: Parameters<PullParams>) -> String {
        let p = params.0;
        let repo = match self.sync_repo(p.namespace.as_deref()) {
            Ok(r) => r,
            Err(e) => return format!("Error: {e}"),
        };
        let description = p
            .intent_description
            .unwrap_or_else(|| format!("pull from {}", p.remote));
        let options = CommitOptions::new("mcp-agent", IntentCategory::Merge, description);
        let done = tokio::task::spawn_blocking(move || {
            crate::sync_ops::pull(repo, &p.remote, &p.r#ref, options, p.allow_unrelated)
        })
        .await;
        match done {
            Ok(Ok(v)) => serde_json::to_string_pretty(&v).unwrap_or_default(),
            Ok(Err(e)) => e.to_tool_text(),
            Err(e) => format!("Error: the pull stopped: {e}"),
        }
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for AgentStateGraphServer {
    /// Run the tool, and mark a result that reports an error as one
    /// (`isError`), as MCP asks, so clients and telemetry see the failure.
    /// Tools report errors as text: see [`reports_error`].
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, rmcp::ErrorData> {
        let call = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        let mut response = self.tool_router.call(call).await?;
        // The tools all complete at once; rmcp 3's other answers (input
        // required, a task) pass through untouched.
        if let rmcp::model::CallToolResponse::Complete(result) = &mut response {
            let text = result
                .content
                .first()
                .and_then(|content| content.as_text())
                .map(|text| text.text.as_str());
            if text.is_some_and(reports_error) {
                result.is_error = Some(true);
            }
        }
        Ok(response)
    }
}

/// Whether a tool's text reports an error. Tools write `Error [code]: …`
/// through [`tool_error`], or `Error: …` for a bad argument; the taint tools
/// answer `{"error": …}`.
pub fn reports_error(text: &str) -> bool {
    text.starts_with("Error [") || text.starts_with("Error: ") || text.starts_with(r#"{"error":"#)
}

// -- Helpers --

fn parse_category(s: &str) -> IntentCategory {
    match s.to_lowercase().as_str() {
        "explore" => IntentCategory::Explore,
        "refine" => IntentCategory::Refine,
        "fix" => IntentCategory::Fix,
        "rollback" => IntentCategory::Rollback,
        "checkpoint" => IntentCategory::Checkpoint,
        "merge" => IntentCategory::Merge,
        // SECURITY (threat model v2, finding C3): the MCP stdio transport
        // has no capability layer comparable to HTTP's `can_migrate`, so a
        // caller here must NOT be able to obtain `IntentCategory::Migrate`
        // by string. Map the literal "migrate" to a Custom category so
        // `/_meta/*` writes are rejected by the substrate's reserved-path
        // guard. Real migrations go through the `migrate` subcommand,
        // which constructs `IntentCategory::Migrate` directly in Rust.
        "migrate" => IntentCategory::Custom("Migrate-requested".into()),
        "plan" => IntentCategory::Plan,
        other => IntentCategory::Custom(other.to_string()),
    }
}

pub fn parse_taint_effect(s: &str) -> Option<agentstategraph_taint::TaintEffect> {
    match s.to_lowercase().as_str() {
        "warn" => Some(agentstategraph_taint::TaintEffect::Warn),
        "block" => Some(agentstategraph_taint::TaintEffect::Block),
        "review" => Some(agentstategraph_taint::TaintEffect::Review),
        "isolate" => Some(agentstategraph_taint::TaintEffect::Isolate),
        "advisory" => Some(agentstategraph_taint::TaintEffect::Advisory),
        _ => None,
    }
}

pub fn parse_taint_severity(s: Option<&str>) -> agentstategraph_taint::TaintSeverity {
    match s.unwrap_or("medium").to_lowercase().as_str() {
        "low" => agentstategraph_taint::TaintSeverity::Low,
        "high" => agentstategraph_taint::TaintSeverity::High,
        "critical" => agentstategraph_taint::TaintSeverity::Critical,
        _ => agentstategraph_taint::TaintSeverity::Medium,
    }
}

pub fn parse_optional_rfc3339(s: Option<&str>) -> Option<chrono::DateTime<chrono::Utc>> {
    s.and_then(|raw| {
        chrono::DateTime::parse_from_rfc3339(raw)
            .ok()
            .map(|dt| dt.with_timezone(&chrono::Utc))
    })
}

/// No policy matched, so the fail-safe decided: `deny` or `allow`.
fn log_fail_safe(decided: &'static str) {
    tracing::info!(
        asg.policy.decision = "no_policy_match",
        asg.policy.fail_safe = decided,
        "no policy matched, so the fail-safe decided"
    );
}

/// Translate `Decision::NoPolicyMatch` per the MCP fail-safe config.
///
/// The engine never rewrites its result — translation happens only at
/// this layer. The returned JSON always surfaces the original
/// `no_policy_match` kind alongside the translated decision so callers
/// can distinguish "authorized by an explicit allow" from "nothing
/// matched; default policy applied."
pub fn render_decision_with_fail_safe(decision: &Decision, fail_safe: &str) -> String {
    match decision {
        Decision::NoPolicyMatch => {
            log_fail_safe(if fail_safe == "allow" {
                "allow"
            } else {
                "deny"
            });
            let translated = if fail_safe == "allow" {
                serde_json::json!({
                    "kind": "allow",
                    "matched_policy": "<fail-safe:allow>",
                    "preconditions": [],
                })
            } else {
                serde_json::json!({
                    "kind": "deny",
                    "matched_policy": "<fail-safe:deny>",
                    "reason": "no policy matched; fail-safe deny applied at MCP layer",
                })
            };
            serde_json::to_string_pretty(&serde_json::json!({
                "original": { "kind": "no_policy_match" },
                "translated": translated,
                "fail_safe": fail_safe,
            }))
            .unwrap_or_else(|_| "null".to_string())
        }
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| "null".to_string()),
    }
}

/// Infer change tokens from the diff between a speculation and its base
/// ref. Implementation of POLICY_V1.md §22.2.2 + implementation plan
/// §4.3. Token rules (heuristics — documented as such):
///
/// - `destructive` — any `RemoveKey` / `RemoveElement` / `RemoveFromSet` op
/// - `schema-change` — any path touched under `/_meta/schema_version`
/// - `ref-rewrite` — any `ChangeType` op (a path's node shape was
///   rewritten; the closest proxy for a ref rename the engine currently
///   emits)
/// - `large` — total count of diff ops > `LARGE_CHANGE_THRESHOLD` (50)
/// - `reindex` — any path under `/index/` or containing a `"reindexed":
///   true` marker (heuristic)
/// - `migration` — any path under `/_meta/migrations/`
pub fn infer_change_tokens(
    repo: &Repository,
    handle: SpecHandle,
) -> Result<Vec<String>, agentstategraph::RepoError> {
    let comparison = repo.compare_speculations(&[handle])?;
    let diff = comparison
        .entries
        .into_iter()
        .next()
        .map(|e| e.diff_from_base)
        .unwrap_or_default();
    Ok(infer_tokens_from_diff(&diff))
}

/// [`infer_change_tokens`], for a speculation of a handle's.
fn speculation_tokens(
    repo: &ScopedRepo,
    handle: SpecHandle,
) -> Result<Vec<String>, agentstategraph::RepoError> {
    let comparison = repo.compare_speculations(&[handle])?;
    let diff = comparison
        .entries
        .into_iter()
        .next()
        .map(|e| e.diff_from_base)
        .unwrap_or_default();
    Ok(infer_tokens_from_diff(&diff))
}

/// Pure token-inference helper, extracted for testability. See
/// `infer_change_tokens` for the rule set.
pub fn infer_tokens_from_diff(diff: &[DiffOp]) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let push = |t: &str, tokens: &mut Vec<String>| {
        if !tokens.iter().any(|x| x == t) {
            tokens.push(t.to_string());
        }
    };

    let mut destructive = false;
    let mut ref_rewrite = false;
    let mut schema_change = false;
    let mut migration = false;
    let mut reindex = false;

    for op in diff {
        let path_ref = diff_op_path(op);
        match op {
            DiffOp::RemoveKey { .. }
            | DiffOp::RemoveElement { .. }
            | DiffOp::RemoveFromSet { .. } => {
                destructive = true;
            }
            DiffOp::ChangeType { .. } => {
                ref_rewrite = true;
            }
            _ => {}
        }
        let path = path_ref.unwrap_or("");
        if path.starts_with("/_meta/schema_version") || path == "/_meta/schema_version" {
            schema_change = true;
        }
        if path.starts_with("/_meta/migrations/") || path == "/_meta/migrations" {
            migration = true;
        }
        if path.starts_with("/index/") || path == "/index" {
            reindex = true;
        }
        // Heuristic: a "reindexed": true marker anywhere in the diff.
        if let DiffOp::AddKey { key, value, .. } = op
            && key == "reindexed"
            && matches!(value, agentstategraph_core::DiffValue::Bool(true))
        {
            reindex = true;
        }
    }

    if destructive {
        push("destructive", &mut tokens);
    }
    if schema_change {
        push("schema-change", &mut tokens);
    }
    if ref_rewrite {
        push("ref-rewrite", &mut tokens);
    }
    if reindex {
        push("reindex", &mut tokens);
    }
    if migration {
        push("migration", &mut tokens);
    }
    if diff.len() > LARGE_CHANGE_THRESHOLD {
        push("large", &mut tokens);
    }
    tokens
}

fn diff_op_path(op: &DiffOp) -> Option<&str> {
    match op {
        DiffOp::SetValue { path, .. }
        | DiffOp::AddKey { path, .. }
        | DiffOp::RemoveKey { path, .. }
        | DiffOp::AddElement { path, .. }
        | DiffOp::RemoveElement { path, .. }
        | DiffOp::AddToSet { path, .. }
        | DiffOp::RemoveFromSet { path, .. }
        | DiffOp::ChangeType { path, .. } => Some(path.as_str()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentstategraph::{CommitOptions, RepoError, Repository};
    use agentstategraph_storage::SqliteStorage;

    #[test]
    fn tool_errors_carry_the_code() {
        let conflict = agentstategraph::RepoError::WriteConflict;
        assert_eq!(
            super::tool_error(&conflict),
            format!("Error [write_conflict]: {conflict}")
        );
        let storage = agentstategraph_storage::StorageError::SessionEnded { id: "s1".into() };
        assert!(super::tool_error(&storage).starts_with("Error [session_ended]: "));
        // An error without a code reads as before.
        assert_eq!(
            super::tool_error(&"no such tool".to_string()),
            "Error: no such tool"
        );
    }

    fn handle_from(out: &str) -> u64 {
        out.split("handle_id=")
            .nth(1)
            .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|id| id.parse().ok())
            .unwrap_or_else(|| panic!("no handle in {out:?}"))
    }

    fn set_op(path: &str, value: serde_json::Value) -> SpecOp {
        SpecOp {
            op: "set".into(),
            path: path.into(),
            value: Some(value),
        }
    }

    /// A speculation in another namespace was made on a forked repository
    /// that was dropped when the tool call ended, and the other speculation
    /// tools looked only at the server's own repository, so its handle was
    /// never found (DESIGN.md Plan E finding 10).
    #[tokio::test]
    async fn namespaced_speculations_can_be_used_and_committed_in_place() {
        let repo = Arc::new(Repository::new(Box::new(
            SqliteStorage::in_memory().expect("in-memory sqlite"),
        )));
        repo.init().unwrap();
        repo.create_namespace("team-a").unwrap();
        let team = repo.fork_namespace(Namespace::new("team-a").unwrap());
        team.init().unwrap();
        let server = AgentStateGraphServer::new(Arc::clone(&repo));
        let speculate = |namespace: Option<&str>| {
            server.agentstategraph_speculate(Parameters(SpeculateParams {
                from: "main".into(),
                label: None,
                namespace: namespace.map(str::to_string),
            }))
        };
        let modify = |handle_id: u64, path: &str| {
            server.agentstategraph_spec_modify(Parameters(SpecModifyParams {
                handle_id,
                operations: vec![set_op(path, serde_json::json!("from a speculation"))],
            }))
        };

        let in_team = handle_from(&speculate(Some("team-a")).await);
        let in_default = handle_from(&speculate(None).await);
        let out = modify(in_team, "/team").await;
        assert!(out.starts_with("Applied"), "{out}");
        assert!(modify(in_default, "/default").await.starts_with("Applied"));

        // One compare can cover speculations from different namespaces.
        let compared = server
            .agentstategraph_compare(Parameters(CompareParams {
                handle_ids: vec![in_team, in_default],
            }))
            .await;
        let entries: serde_json::Value =
            serde_json::from_str(&compared).unwrap_or_else(|_| panic!("{compared}"));
        assert_eq!(entries[0]["handle"], in_team);
        assert_eq!(entries[0]["changes"], 1);
        assert_eq!(entries[1]["handle"], in_default);

        let committed = server
            .agentstategraph_commit_spec(Parameters(CommitSpecParams {
                handle_id: in_team,
                intent_category: "Refine".into(),
                intent_description: "promote".into(),
                reasoning: None,
                confidence: None,
                alternatives: None,
                attached_fields: None,
                base_ref: None,
            }))
            .await
            .unwrap_or_else(|refusal| panic!("refused: {refusal}"));
        assert!(
            committed.starts_with("Speculation committed"),
            "{committed}"
        );
        assert_eq!(
            team.get_json("main", "/team").unwrap(),
            serde_json::json!("from a speculation")
        );
        assert!(
            repo.get_json("main", "/team").is_err(),
            "the commit landed in the default namespace"
        );

        // A committed or discarded speculation is gone.
        assert!(modify(in_team, "/again").await.starts_with("Error"));
        let discarded = server
            .agentstategraph_discard(Parameters(DiscardParams {
                handle_id: in_default,
            }))
            .await;
        assert!(discarded.contains("discarded"), "{discarded}");
        assert!(modify(in_default, "/again").await.starts_with("Error"));
    }

    fn commit_spec_params(handle_id: u64) -> CommitSpecParams {
        CommitSpecParams {
            handle_id,
            intent_category: "Refine".into(),
            intent_description: "promote".into(),
            reasoning: None,
            confidence: None,
            alternatives: None,
            attached_fields: None,
            base_ref: None,
        }
    }

    /// A handle acting as the server's tool calls do: a speculation made
    /// through it is one the speculation tools reach. A plain repository's
    /// speculations belong to no caller, so no handle reaches them.
    fn as_server(repo: &Repository) -> ScopedRepo {
        repo.scoped(CallContext::new(MCP_AGENT)).unwrap()
    }

    /// A repository with `/victim` on main, and a speculation that removes
    /// it: a change carrying the `destructive` token.
    fn destructive_speculation() -> (Arc<Repository>, u64) {
        let repo = Arc::new(Repository::new(Box::new(
            SqliteStorage::in_memory().expect("in-memory sqlite"),
        )));
        repo.init().unwrap();
        repo.set_json(
            "main",
            "/victim",
            &serde_json::json!("still here"),
            CommitOptions::new("seed", IntentCategory::Checkpoint, "seed"),
        )
        .unwrap();
        let server = as_server(&repo);
        let handle = server.speculate("main", None).unwrap();
        server.spec_delete(handle, "/victim").unwrap();
        (repo, handle.id())
    }

    /// `commit_spec` promoted a change no policy matched, whatever the
    /// fail-safe said, while the `policy_evaluate` tools reported the same
    /// result as a deny. Now a flagged change no policy covers follows the
    /// fail-safe: refused by default, and left to try again.
    #[tokio::test]
    async fn commit_spec_refuses_a_flagged_change_no_policy_covers() {
        let (repo, handle) = destructive_speculation();
        let server = AgentStateGraphServer::new(Arc::clone(&repo));

        let out = server
            .agentstategraph_commit_spec(Parameters(commit_spec_params(handle)))
            .await
            .expect_err("the fail-safe refuses it");
        let refusal: serde_json::Value =
            serde_json::from_str(&out).unwrap_or_else(|_| panic!("{out}"));
        assert_eq!(refusal["translated"]["kind"], "deny");
        assert_eq!(refusal["original"]["kind"], "no_policy_match");
        assert_eq!(refusal["tokens"], serde_json::json!(["destructive"]));
        assert_eq!(
            repo.get_json("main", "/victim").unwrap(),
            serde_json::json!("still here")
        );

        // The speculation is still there to retry or discard.
        let discarded = server
            .agentstategraph_discard(Parameters(DiscardParams { handle_id: handle }))
            .await;
        assert!(discarded.contains("discarded"), "{discarded}");
    }

    #[tokio::test]
    async fn commit_spec_promotes_a_flagged_change_under_fail_safe_allow() {
        let (repo, handle) = destructive_speculation();
        let server = AgentStateGraphServer::new(Arc::clone(&repo)).with_fail_safe("allow");
        let out = server
            .agentstategraph_commit_spec(Parameters(commit_spec_params(handle)))
            .await
            .unwrap_or_else(|refusal| panic!("refused: {refusal}"));
        assert!(out.starts_with("Speculation committed"), "{out}");
        assert!(repo.get_json("main", "/victim").is_err());
    }

    /// Policies match changes by token, so no policy can match a change
    /// without one. Refusing it would refuse every ordinary promotion.
    #[tokio::test]
    async fn commit_spec_promotes_an_unflagged_change_when_no_policy_matches() {
        let repo = Arc::new(Repository::new(Box::new(
            SqliteStorage::in_memory().expect("in-memory sqlite"),
        )));
        repo.init().unwrap();
        let server = AgentStateGraphServer::new(Arc::clone(&repo));
        let handle = as_server(&repo).speculate("main", None).unwrap();
        as_server(&repo)
            .spec_set(handle, "/added", &agentstategraph_core::Object::int(1))
            .unwrap();
        let out = server
            .agentstategraph_commit_spec(Parameters(commit_spec_params(handle.id())))
            .await
            .unwrap_or_else(|refusal| panic!("refused: {refusal}"));
        assert!(out.starts_with("Speculation committed"), "{out}");
        assert_eq!(
            repo.get_json("main", "/added").unwrap(),
            serde_json::json!(1)
        );
    }

    /// With the default fail-safe, a policy that allows destructive changes
    /// is how to let them through.
    #[tokio::test]
    async fn commit_spec_promotes_a_flagged_change_a_policy_allows() {
        let (repo, handle) = destructive_speculation();
        let server = AgentStateGraphServer::new(Arc::clone(&repo));
        let now = Utc::now().to_rfc3339();
        let proposed = server
            .agentstategraph_policy_propose(Parameters(PolicyProposeParams {
                r#ref: "main".into(),
                policy: serde_json::json!({
                    "path": "change-control/destructive",
                    "version": 0,
                    "situation": "deletions are reviewed in the speculation",
                    "situation_selector": { "kind": "always" },
                    "allow": [{ "action": "promote_speculation" }],
                    "triggers": ["destructive"],
                    "proposed_by": "alice",
                    "proposed_at": now,
                    "active_from": now,
                }),
            }))
            .await;
        assert!(!proposed.starts_with("Error"), "{proposed}");
        let ratified = server
            .agentstategraph_policy_ratify(Parameters(PolicyRatifyParams {
                r#ref: "main".into(),
                path: "change-control/destructive".into(),
                ratifier: "bob".into(),
                reasoning: "ok".into(),
            }))
            .await;
        assert!(!ratified.starts_with("Error"), "{ratified}");

        let out = server
            .agentstategraph_commit_spec(Parameters(commit_spec_params(handle)))
            .await
            .unwrap_or_else(|refusal| panic!("refused: {refusal}"));
        assert!(out.starts_with("Speculation committed"), "{out}");
    }

    /// The MCP server kept reminders in memory, so a restart lost them
    /// (DESIGN.md Plan E finding 11).
    #[tokio::test]
    async fn reminders_survive_a_restart() {
        let path = std::env::temp_dir().join(format!(
            "asg-mcp-reminders-{}.db",
            uuid::Uuid::new_v4().simple()
        ));
        let open = || {
            Arc::new(Repository::new(Box::new(
                SqliteStorage::open(&path).expect("open sqlite"),
            )))
        };
        let repo = open();
        repo.init().unwrap();
        let created = AgentStateGraphServer::new(repo)
            .agentstategraph_reminder_create(Parameters(ReminderCreateParams {
                title: "check the nightly import".into(),
                instructions: "look at the import log".into(),
                due_at: "2030-01-01T00:00:00Z".into(),
                created_by: "agent/test".into(),
                priority: None,
                schedule: None,
                autonomous: None,
                commands: None,
                refs: None,
                tags: None,
            }))
            .await;
        assert!(created.contains("check the nightly import"), "{created}");

        let listed = AgentStateGraphServer::new(open())
            .agentstategraph_reminder_list(Parameters(ReminderListParams {
                status: None,
                created_by: None,
                ref_id: None,
                tags: None,
            }))
            .await;
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        assert!(
            listed.contains("check the nightly import"),
            "the reminder was lost: {listed}"
        );
    }

    /// `spec_modify` converted values by hand and stored every object or
    /// array as a string of its JSON, and integers above i64::MAX as floats.
    #[tokio::test]
    async fn spec_modify_stores_json_as_json() {
        let repo = Arc::new(Repository::new(Box::new(
            SqliteStorage::in_memory().expect("in-memory sqlite"),
        )));
        repo.init().unwrap();
        let server = AgentStateGraphServer::new(Arc::clone(&repo));
        let handle = as_server(&repo).speculate("main", None).unwrap();
        let doc = serde_json::json!({"ids": [u64::MAX, 7], "nested": {"ok": true}});

        let out = server
            .agentstategraph_spec_modify(Parameters(SpecModifyParams {
                handle_id: handle.id(),
                operations: vec![SpecOp {
                    op: "set".into(),
                    path: "/doc".into(),
                    value: Some(doc.clone()),
                }],
            }))
            .await;
        assert!(out.starts_with("Applied"), "{out}");
        as_server(&repo)
            .commit_speculation(
                handle,
                CommitOptions::new("test", IntentCategory::Refine, "spec"),
            )
            .unwrap();
        assert_eq!(repo.get_json("main", "/doc").unwrap(), doc);
    }

    #[test]
    fn parse_category_migrate_is_custom_not_migrate() {
        // Threat model v2, C3: the MCP stdio boundary must NOT let a string
        // caller obtain IntentCategory::Migrate — that would bypass the
        // reserved-path guard on `/_meta/*`.
        let cat = parse_category("migrate");
        assert!(
            !matches!(cat, IntentCategory::Migrate),
            "parse_category(\"migrate\") must not return Migrate on the MCP stdio boundary"
        );
        assert!(matches!(cat, IntentCategory::Custom(_)));
    }

    #[test]
    fn mcp_set_on_meta_with_migrate_string_is_rejected() {
        // A caller passing intent_category="migrate" must not be able to
        // write under /_meta/* — the substrate should reject it with
        // ReservedPath.
        let repo = Repository::new(Box::new(
            SqliteStorage::in_memory().expect("in-memory sqlite"),
        ));
        repo.init().expect("init repo");
        let opts = CommitOptions::new(
            "test-agent",
            parse_category("migrate"),
            "attempted meta write",
        );
        let err = repo
            .set_json(
                "main",
                "/_meta/schema_version",
                &serde_json::json!("1"),
                opts,
            )
            .expect_err("/_meta/* write with string-derived Migrate must be rejected");
        assert!(
            matches!(err, RepoError::ReservedPath(_)),
            "expected ReservedPath, got {:?}",
            err
        );
    }

    #[test]
    fn direct_migrate_construction_still_works() {
        // The `agentstategraph-mcp migrate` subcommand constructs
        // IntentCategory::Migrate directly (not via parse_category) — that
        // path MUST continue to work, otherwise we've broken legitimate
        // migrations.
        let repo = Repository::new(Box::new(
            SqliteStorage::in_memory().expect("in-memory sqlite"),
        ));
        repo.init().expect("init repo");
        let opts = CommitOptions::new("migrator", IntentCategory::Migrate, "legitimate migration");
        repo.set_json(
            "main",
            "/_meta/schema_version",
            &serde_json::json!("1"),
            opts,
        )
        .expect("direct IntentCategory::Migrate must still be allowed");
    }

    /// The sync tools keep and list remotes with no network. Fetch, push and
    /// pull need the `sync-client` feature, and say so without it; with it,
    /// a remote whose token isn't set says that instead of trying unsigned.
    #[tokio::test]
    async fn sync_tools_keep_remotes_and_say_what_they_need() {
        let repo = Arc::new(Repository::new(Box::new(
            SqliteStorage::in_memory().expect("in-memory sqlite"),
        )));
        repo.init().unwrap();
        let server = AgentStateGraphServer::new(Arc::clone(&repo));
        let add = |url: &str| {
            server.agentstategraph_remote_add(Parameters(RemoteAddParams {
                name: "hub".into(),
                url: url.into(),
                store: "default".into(),
                token_env: Some("ASG_SYNC_TOOL_TEST_TOKEN_UNSET".into()),
            }))
        };
        let added = add("https://hub.example.com").await;
        assert!(added.contains("hub.example.com"), "{added}");
        let bad = add("ftp://hub.example.com").await;
        assert!(bad.starts_with("Error [invalid_operation]"), "{bad}");

        let listed: serde_json::Value =
            serde_json::from_str(&server.agentstategraph_remote_list().await).unwrap();
        assert_eq!(listed[0]["name"], "hub");
        assert_eq!(listed[0]["token_env"], "ASG_SYNC_TOOL_TEST_TOKEN_UNSET");

        let fetched = server
            .agentstategraph_fetch(Parameters(FetchParams {
                remote: "hub".into(),
                refs: vec![],
                namespace: None,
            }))
            .await;
        #[cfg(not(feature = "sync-client"))]
        assert!(fetched.starts_with("Error [sync_unavailable]"), "{fetched}");
        #[cfg(feature = "sync-client")]
        assert!(
            fetched.contains("set ASG_SYNC_TOOL_TEST_TOKEN_UNSET"),
            "{fetched}"
        );

        let removed = server
            .agentstategraph_remote_remove(Parameters(RemoteNameParams { name: "hub".into() }))
            .await;
        assert!(removed.contains("\"removed\": true"), "{removed}");
    }

    // -- Each call through its own handle (DESIGN.md Plan F t-007) --------

    /// A tool's parameters from JSON.
    fn params<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> Parameters<T> {
        Parameters(serde_json::from_value(value).expect("tool parameters"))
    }

    /// A server over a fresh store with the namespaces `team-a` and `team-b`
    /// initialized.
    fn server_with_teams() -> (Arc<Repository>, AgentStateGraphServer) {
        let repo = Arc::new(Repository::new(Box::new(
            SqliteStorage::in_memory().expect("in-memory sqlite"),
        )));
        repo.init().unwrap();
        for team in ["team-a", "team-b"] {
            repo.create_namespace(team).unwrap();
            repo.fork_namespace(Namespace::new(team).unwrap())
                .init()
                .unwrap();
        }
        let server = AgentStateGraphServer::new(Arc::clone(&repo));
        (repo, server)
    }

    fn team(repo: &Repository, name: &str) -> Repository {
        repo.fork_namespace(Namespace::new(name).unwrap())
    }

    /// A write naming a namespace lands there, and its commit records the
    /// server's agent as its agent and principal.
    #[tokio::test]
    async fn a_tool_call_acts_in_the_namespace_it_names() {
        let (repo, server) = server_with_teams();
        let out = server
            .agentstategraph_set(params(serde_json::json!({
                "path": "/x",
                "value": 1,
                "intent_category": "Refine",
                "intent_description": "write in team-a",
                "namespace": "team-a",
            })))
            .await;
        assert!(out.starts_with("Committed"), "{out}");
        let team_a = team(&repo, "team-a");
        assert_eq!(team_a.get_json("main", "/x").unwrap(), serde_json::json!(1));
        assert!(repo.get_json("main", "/x").is_err());
        let commit = &team_a.log("main", 1).unwrap()[0];
        assert_eq!(commit.agent_id, MCP_AGENT);
        assert_eq!(commit.authority.principal, MCP_AGENT);

        let bad = server
            .agentstategraph_get(params(serde_json::json!({
                "path": "/x",
                "namespace": "not a namespace",
            })))
            .await;
        assert!(bad.starts_with("Error: Invalid namespace"), "{bad}");
    }

    /// A speculation made in a namespace is found by the calls that take
    /// only its handle, and commits there. Each call used to fork the
    /// repository, and the server kept the fork to find it again.
    #[tokio::test]
    async fn a_speculation_stays_in_its_namespace() {
        let (repo, server) = server_with_teams();
        let made = server
            .agentstategraph_speculate(params(serde_json::json!({
                "from": "main",
                "namespace": "team-a",
            })))
            .await;
        let handle_id: u64 = made
            .split("handle_id=")
            .nth(1)
            .and_then(|rest| rest.split(' ').next())
            .and_then(|id| id.parse().ok())
            .unwrap_or_else(|| panic!("{made}"));
        let modified = server
            .agentstategraph_spec_modify(params(serde_json::json!({
                "handle_id": handle_id,
                "operations": [{ "op": "set", "path": "/y", "value": "speculated" }],
            })))
            .await;
        assert!(modified.starts_with("Applied"), "{modified}");
        let compared = server
            .agentstategraph_compare(params(serde_json::json!({ "handle_ids": [handle_id] })))
            .await;
        assert!(compared.contains("\"changes\": 1"), "{compared}");
        let committed = server
            .agentstategraph_commit_spec(Parameters(commit_spec_params(handle_id)))
            .await
            .unwrap_or_else(|refusal| panic!("refused: {refusal}"));
        assert!(
            committed.starts_with("Speculation committed"),
            "{committed}"
        );
        assert_eq!(
            team(&repo, "team-a").get_json("main", "/y").unwrap(),
            serde_json::json!("speculated")
        );
        assert!(repo.get_json("main", "/y").is_err());

        // It's gone, and the server forgot where it was.
        let discarded = server
            .agentstategraph_discard(Parameters(DiscardParams { handle_id }))
            .await;
        assert!(discarded.starts_with("Error"), "{discarded}");
        assert!(server.spec_namespaces.lock().unwrap().is_empty());
    }

    /// With a session scoped to one namespace active, a call naming another
    /// is refused. A fork acted in the session's namespace whatever the
    /// call named.
    #[tokio::test]
    async fn a_call_outside_the_active_sessions_namespace_is_refused() {
        let (repo, server) = server_with_teams();
        let created: serde_json::Value = serde_json::from_str(
            &server
                .agentstategraph_create_session(params(serde_json::json!({
                    "agent_id": "agent/session",
                    "working_branch": "main",
                    "namespace_id": "team-a",
                })))
                .await,
        )
        .unwrap();
        let session = created["id"].as_str().unwrap().to_string();
        let entered = server
            .agentstategraph_enter_session(params(serde_json::json!({ "session_id": session })))
            .await;
        assert!(entered.contains("entered"), "{entered}");

        let write = |namespace: Option<&str>| {
            let mut args = serde_json::json!({
                "path": "/z",
                "value": "in the session",
                "intent_category": "Refine",
                "intent_description": "write",
            });
            if let Some(ns) = namespace {
                args["namespace"] = ns.into();
            }
            server.agentstategraph_set(params(args))
        };
        let refused = write(Some("team-b")).await;
        assert!(refused.starts_with("Error [invalid_context]"), "{refused}");
        assert!(team(&repo, "team-b").get_json("main", "/z").is_err());

        // Naming none, or the session's, works in the session's namespace.
        let out = write(None).await;
        assert!(out.starts_with("Committed"), "{out}");
        assert_eq!(
            team(&repo, "team-a").get_json("main", "/z").unwrap(),
            serde_json::json!("in the session")
        );
        assert!(write(Some("team-a")).await.starts_with("Committed"));
    }

    /// A call joins the epoch the server entered, as plain calls did: once
    /// that epoch is sealed, a write that would join it is refused.
    #[tokio::test]
    async fn a_call_joins_the_active_epoch() {
        let (_repo, server) = server_with_teams();
        let created = server
            .agentstategraph_create_epoch(params(serde_json::json!({
                "id": "e-1",
                "description": "the import",
                "root_intents": [],
            })))
            .await;
        assert!(created.contains("created"), "{created}");
        let entered = server
            .agentstategraph_enter_epoch(params(serde_json::json!({ "epoch_id": "e-1" })))
            .await;
        assert!(entered.contains("entered"), "{entered}");
        let write = || {
            server.agentstategraph_set(params(serde_json::json!({
                "path": "/imported",
                "value": true,
                "intent_category": "Refine",
                "intent_description": "import",
            })))
        };
        let out = write().await;
        assert!(out.starts_with("Committed"), "{out}");
        let sealed = server
            .agentstategraph_seal_epoch(params(serde_json::json!({
                "id": "e-1",
                "summary": "done",
            })))
            .await;
        assert!(sealed.contains("sealed"), "{sealed}");
        let refused = write().await;
        assert!(refused.starts_with("Error"), "{refused}");
    }

    /// `/policies` is the policy store's (DESIGN.md Plan F t-004): the
    /// write tools can't change it, and the policy tools still can.
    #[tokio::test]
    async fn the_write_tools_cant_change_policies() {
        let (_repo, server) = server_with_teams();
        let refused = server
            .agentstategraph_set(params(serde_json::json!({
                "path": "/policies/forged",
                "value": { "allow": "everything" },
                "intent_category": "Refine",
                "intent_description": "rewrite the rules",
            })))
            .await;
        assert!(refused.starts_with("Error [reserved_path]"), "{refused}");
        let now = Utc::now().to_rfc3339();
        let proposed = server
            .agentstategraph_policy_propose(Parameters(PolicyProposeParams {
                r#ref: "main".into(),
                policy: serde_json::json!({
                    "path": "change-control/reviewed",
                    "version": 0,
                    "situation": "a reviewed change",
                    "situation_selector": { "kind": "always" },
                    "allow": [{ "action": "promote_speculation" }],
                    "proposed_by": "alice",
                    "proposed_at": now,
                    "active_from": now,
                }),
            }))
            .await;
        assert!(!proposed.starts_with("Error"), "{proposed}");
    }

    /// A taint is in the namespace the tool names, and applies to writes
    /// there only (DESIGN.md Plan F t-011).
    #[tokio::test]
    async fn a_taint_tool_taints_in_the_namespace_it_names() {
        let (_repo, server) = server_with_teams();
        let out = server
            .agentstategraph_taint(params(serde_json::json!({
                "path": "/apps",
                "name": "frozen",
                "effect": "block",
                "reason": "the import is running",
                "agent_id": "agent/auditor",
                "namespace": "team-a",
            })))
            .await;
        assert!(out.contains("\"ok\":true"), "{out}");
        let write = |namespace: &str| {
            server.agentstategraph_set(params(serde_json::json!({
                "path": "/apps/web",
                "value": 1,
                "intent_category": "Refine",
                "intent_description": "write",
                "namespace": namespace,
            })))
        };
        assert!(write("team-a").await.starts_with("Error [taint_blocked]"));
        assert!(write("team-b").await.starts_with("Committed"));
        let listed = |namespace: &str| {
            server.agentstategraph_list_taints(params(serde_json::json!({
                "namespace": namespace,
            })))
        };
        let in_a: serde_json::Value = serde_json::from_str(&listed("team-a").await).unwrap();
        let in_b: serde_json::Value = serde_json::from_str(&listed("team-b").await).unwrap();
        assert_eq!(in_a["taints"][0]["namespace"], "team-a");
        assert_eq!(in_b["taints"], serde_json::json!([]));
    }

    /// The taint tools act as the agent they name: the taint and its
    /// commits carry it.
    #[tokio::test]
    async fn a_taint_tool_acts_as_the_agent_it_names() {
        let (repo, server) = server_with_teams();
        let out = server
            .agentstategraph_taint(params(serde_json::json!({
                "path": "/apps",
                "name": "stale",
                "effect": "warn",
                "reason": "the import failed",
                "agent_id": "agent/auditor",
            })))
            .await;
        assert!(out.contains("\"ok\":true"), "{out}");
        let listed: serde_json::Value = serde_json::from_str(
            &server
                .agentstategraph_list_taints(params(serde_json::json!({})))
                .await,
        )
        .unwrap();
        assert_eq!(listed["taints"][0]["agent_id"], "agent/auditor");
        assert_eq!(repo.log("main", 1).unwrap()[0].agent_id, "agent/auditor");
    }
}
