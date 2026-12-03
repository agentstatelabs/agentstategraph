//! WASM bindings for AgentStateGraph — runs in browsers, Deno, and Node.
//!
//! Usage (browser/Deno):
//!   import init, { WasmAgentStateGraph } from './agentstategraph_wasm.js'
//!   await init()
//!   const asg = new WasmAgentStateGraph()
//!   asg.set("/name", "my-cluster", "Checkpoint", "init")
//!   asg.get("/name")  // → '"my-cluster"'

// Binding glue: exported wasm-bindgen functions mirror the JS-side
// call shape which has no natural way to collapse into fewer args.
#![allow(clippy::too_many_arguments)]

use std::sync::Arc;

use wasm_bindgen::prelude::*;

// Session + SessionStatus moved to agentstategraph-core in 0.6.5;
// import from the canonical location rather than the facade re-export.
use agentstategraph::speculation::SpecHandle;
use agentstategraph::{CommitOptions, Repository, SCHEMA_VERSION};
use agentstategraph_core::SessionStatus;
use agentstategraph_core::{IntentCategory, Object};
use agentstategraph_migrate::{CheckResult, Registry, RunMode, StepStatus};
use agentstategraph_policy::{ChangeProposal, Policy, PolicyStore as PolicyBackend, Situation};
use agentstategraph_storage::IndexedDbStorage;
use agentstategraph_taint::{
    QuarantineParams, TaintEffect, TaintKind, TaintMetadata, TaintParams, TaintSeverity,
    UntaintParams, UnwatchParams, WatchDirection, WatchParams,
};
use agentstategraph_tasks::{
    AddTaskOptions, OnCompleteHook, Priority, Proof, ProofKind, TaskId, TaskStore,
};
use semver::Version;

fn parse_category(s: &str) -> IntentCategory {
    match s.to_lowercase().as_str() {
        "explore" => IntentCategory::Explore,
        "refine" => IntentCategory::Refine,
        "fix" => IntentCategory::Fix,
        "rollback" => IntentCategory::Rollback,
        "checkpoint" => IntentCategory::Checkpoint,
        "merge" => IntentCategory::Merge,
        // SECURITY (threat model v2, finding C3): the WASM boundary runs
        // untrusted browser/Deno code with no capability check. Map
        // "migrate" to a Custom category so `/_meta/*` writes are rejected
        // by the substrate's reserved-path guard. Migration tooling lives
        // outside WASM.
        "migrate" => IntentCategory::Custom("Migrate-requested".into()),
        "plan" => IntentCategory::Plan,
        other => IntentCategory::Custom(other.to_string()),
    }
}

fn make_opts(
    description: &str,
    category: &str,
    reasoning: Option<String>,
    confidence: Option<f64>,
) -> CommitOptions {
    let cat = parse_category(category);
    let mut opts = CommitOptions::new("wasm", cat, description);
    if let Some(r) = reasoning {
        opts = opts.with_reasoning(r);
    }
    if let Some(c) = confidence {
        opts = opts.with_confidence(c);
    }
    opts
}

/// AgentStateGraph for WASM — uses IndexedDB for persistent browser storage.
///
/// Architecture: in-memory cache with write-through to IndexedDB.
/// - All reads are instant (from memory)
/// - All writes queue changes for IndexedDB flush
/// - Call `drain_pending()` from JS to get queued writes, then persist to IndexedDB
/// - Call `load_data()` on startup to hydrate from IndexedDB
#[wasm_bindgen]
pub struct WasmAgentStateGraph {
    repo: Arc<Repository>,
    storage: std::sync::Arc<IndexedDbStorage>,
    /// The namespace each speculation made in one was made in, by handle id:
    /// the speculation calls take only the id, and a speculation is
    /// reachable only from its namespace's handles.
    spec_namespaces: std::sync::Mutex<std::collections::HashMap<u64, String>>,
}

/// The agent the methods that name a namespace act as.
const WASM_AGENT: &str = "wasm";

/// Run `$body` with `$r` bound to the handle for namespace `$ns` (DESIGN.md
/// Plan F t-012), or to the plain repository when `$ns` is `None`.
macro_rules! in_namespace {
    ($self:ident, $ns:expr, |$r:ident| $body:expr) => {
        match $self.handle_in($ns)? {
            Some($r) => $body,
            None => {
                let $r = &*$self.repo;
                $body
            }
        }
    };
}

#[wasm_bindgen]
impl WasmAgentStateGraph {
    /// Create a new AgentStateGraph with IndexedDB-backed storage.
    /// After construction, call `load_data()` with data from IndexedDB to restore state.
    #[wasm_bindgen(constructor)]
    pub fn new(db_name: Option<String>) -> Result<WasmAgentStateGraph, JsValue> {
        let name = db_name.unwrap_or_else(|| "agentstategraph".to_string());
        // One storage for the repository and for the load/drain bridge. They
        // were two separate instances, so loads never reached the repository
        // and its writes never reached the drains: nothing persisted.
        let storage = std::sync::Arc::new(IndexedDbStorage::new(&name));
        let repo = Repository::from_shared(storage.clone());
        repo.init()
            .map_err(|e| JsValue::from_str(&format!("{}", e)))?;

        Ok(Self {
            repo: Arc::new(repo),
            storage,
            spec_namespaces: Default::default(),
        })
    }

    /// The handle a call naming `namespace` acts through: one for the `wasm`
    /// agent in that namespace, which shares the repository's storage and
    /// speculations. A namespace used to get a fork of the repository per
    /// call, and a speculation made in one was lost with the fork.
    fn handle_in(
        &self,
        namespace: Option<String>,
    ) -> Result<Option<agentstategraph::ScopedRepo>, JsValue> {
        let Some(name) = namespace else {
            return Ok(None);
        };
        let ns = agentstategraph_core::Namespace::new(&name)
            .map_err(|e| JsValue::from_str(&format!("Invalid namespace: {}", e)))?;
        self.repo
            .scoped(agentstategraph::CallContext::new(WASM_AGENT).with_namespace(ns))
            .map(Some)
            .map_err(|e| JsValue::from_str(&format!("{}", e)))
    }

    /// The namespace speculation `handle_id` was made in, if one.
    fn spec_namespace(&self, handle_id: u64) -> Option<String> {
        self.spec_namespaces
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&handle_id)
            .cloned()
    }

    fn forget_spec(&self, handle_id: u64) {
        self.spec_namespaces
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&handle_id);
    }

    /// A handle for the caller `context_json` describes (DESIGN.md Plan F
    /// t-012): a JSON object with `agent_id`, and optionally `principal`,
    /// `namespace`, `session`, `epoch`, `device`, `request_id`, `groups`,
    /// `attributes` and `delegation`. The host vouches for every field.
    /// Throws when the context doesn't hold.
    pub fn scoped(&self, context_json: &str) -> Result<WasmScopedRepository, JsValue> {
        let context: serde_json::Value = serde_json::from_str(context_json)
            .map_err(|e| JsValue::from_str(&format!("JSON error: {}", e)))?;
        let context = agentstategraph::ops::context_from_json(&context)
            .map_err(|e| JsValue::from_str(&format!("{}", e)))?;
        let handle = self
            .repo
            .scoped(context)
            .map_err(|e| JsValue::from_str(&format!("{}", e)))?;
        Ok(WasmScopedRepository { handle })
    }

    /// A guarded repository over this repository's storage, whose handles
    /// are checked (DESIGN.md Plan F, "checked handles in the bindings").
    /// `options_json` is a JSON object with `authorizer` (`own_namespace`
    /// or `policy`) and optionally `policy_ref`, `policy_prefix`, `tenant`,
    /// `allow_unmatched`, `audit`, `audit_capacity` and `audit_mode`. Cedar
    /// policies are evaluated in process. Throws on an unknown or
    /// ill-matched option.
    pub fn guarded(&self, options_json: &str) -> Result<WasmGuardedRepository, JsValue> {
        let options: serde_json::Value = serde_json::from_str(options_json)
            .map_err(|e| JsValue::from_str(&format!("JSON error: {}", e)))?;
        let inner = agentstategraph_policy::Guarded::from_json(
            &self.repo,
            &options,
            Some(agentstategraph_policy_cedar::registry()),
        )
        .map_err(|e| JsValue::from_str(&format!("{}", e)))?;
        Ok(WasmGuardedRepository { inner })
    }

    /// Load objects from IndexedDB dump. Call on startup.
    /// Pass a JSON string: [["hex_id", "json"], ...]
    pub fn load_objects(&self, json_pairs: &str) -> Result<(), JsValue> {
        let pairs: Vec<(String, String)> = serde_json::from_str(json_pairs)
            .map_err(|e| JsValue::from_str(&format!("parse error: {}", e)))?;
        self.storage
            .load_objects(&pairs)
            .map_err(|e| JsValue::from_str(&format!("{}", e)))
    }

    /// Load commits from IndexedDB dump.
    pub fn load_commits(&self, json_pairs: &str) -> Result<(), JsValue> {
        let pairs: Vec<(String, String)> = serde_json::from_str(json_pairs)
            .map_err(|e| JsValue::from_str(&format!("parse error: {}", e)))?;
        self.storage
            .load_commits(&pairs)
            .map_err(|e| JsValue::from_str(&format!("{}", e)))
    }

    /// Load refs from IndexedDB dump.
    pub fn load_refs(&self, json_pairs: &str) -> Result<(), JsValue> {
        let pairs: Vec<(String, String)> = serde_json::from_str(json_pairs)
            .map_err(|e| JsValue::from_str(&format!("parse error: {}", e)))?;
        self.storage
            .load_refs(&pairs)
            .map_err(|e| JsValue::from_str(&format!("{}", e)))
    }

    /// Get pending object writes for flushing to IndexedDB. Returns JSON.
    pub fn drain_pending_objects(&self) -> String {
        let pending = self.storage.drain_pending_objects();
        serde_json::to_string(&pending).unwrap_or_else(|_| "[]".to_string())
    }

    /// Get pending commit writes.
    pub fn drain_pending_commits(&self) -> String {
        let pending = self.storage.drain_pending_commits();
        serde_json::to_string(&pending).unwrap_or_else(|_| "[]".to_string())
    }

    /// Get pending ref writes.
    pub fn drain_pending_refs(&self) -> String {
        let pending = self.storage.drain_pending_refs();
        serde_json::to_string(&pending).unwrap_or_else(|_| "[]".to_string())
    }

    /// Get pending ref deletions (keys to delete from the refs store), so a
    /// deleted branch does not come back on the next load.
    pub fn drain_deleted_refs(&self) -> String {
        let pending = self.storage.drain_deleted_refs();
        serde_json::to_string(&pending).unwrap_or_else(|_| "[]".to_string())
    }

    /// Get the IndexedDB database name.
    pub fn db_name(&self) -> String {
        self.storage.db_name().to_string()
    }

    /// Get a JSON value at a path.
    pub fn get(
        &self,
        path: &str,
        reference: Option<String>,
        namespace: Option<String>,
    ) -> Result<String, JsValue> {
        let ref_name = reference.unwrap_or_else(|| "main".to_string());
        let val = in_namespace!(self, namespace, |repo| repo
            .get_json(&ref_name, path)
            .map_err(|e| JsValue::from_str(&format!("{}", e)))?);
        Ok(serde_json::to_string(&val).unwrap_or_default())
    }

    /// Set a JSON value at a path.
    pub fn set(
        &self,
        path: &str,
        json_value: &str,
        category: &str,
        description: &str,
        reference: Option<String>,
        reasoning: Option<String>,
        confidence: Option<f64>,
        namespace: Option<String>,
    ) -> Result<String, JsValue> {
        let ref_name = reference.unwrap_or_else(|| "main".to_string());
        let value: serde_json::Value = serde_json::from_str(json_value)
            .map_err(|e| JsValue::from_str(&format!("JSON error: {}", e)))?;
        let opts = make_opts(description, category, reasoning, confidence);
        let id = in_namespace!(self, namespace, |repo| repo
            .set_json(&ref_name, path, &value, opts)
            .map_err(|e| JsValue::from_str(&format!("{}", e)))?);
        Ok(id.to_string())
    }

    /// Delete a value at a path.
    pub fn delete(
        &self,
        path: &str,
        category: &str,
        description: &str,
        reference: Option<String>,
        namespace: Option<String>,
    ) -> Result<String, JsValue> {
        let ref_name = reference.unwrap_or_else(|| "main".to_string());
        let opts = make_opts(description, category, None, None);
        let id = in_namespace!(self, namespace, |repo| repo
            .delete(&ref_name, path, opts)
            .map_err(|e| JsValue::from_str(
            &format!("{}", e)
        ))?);
        Ok(id.to_string())
    }

    /// Create a branch.
    pub fn branch(
        &self,
        name: &str,
        from: Option<String>,
        namespace: Option<String>,
    ) -> Result<String, JsValue> {
        let from_ref = from.unwrap_or_else(|| "main".to_string());
        let id = in_namespace!(self, namespace, |repo| repo
            .branch(name, &from_ref)
            .map_err(|e| JsValue::from_str(&format!("{}", e)))?);
        Ok(id.to_string())
    }

    /// Merge source into target.
    pub fn merge(
        &self,
        source: &str,
        target: Option<String>,
        description: Option<String>,
        namespace: Option<String>,
    ) -> Result<String, JsValue> {
        let target_ref = target.unwrap_or_else(|| "main".to_string());
        let desc = description.unwrap_or_else(|| "merge".to_string());
        let opts = make_opts(&desc, "Merge", None, None);
        let id = in_namespace!(self, namespace, |repo| repo
            .merge(source, &target_ref, opts)
            .map_err(|e| JsValue::from_str(&format!("{}", e)))?);
        Ok(id.to_string())
    }

    /// Structured diff between two refs. Returns JSON.
    pub fn diff(
        &self,
        ref_a: &str,
        ref_b: &str,
        namespace: Option<String>,
    ) -> Result<String, JsValue> {
        let ops = in_namespace!(self, namespace, |repo| repo
            .diff(ref_a, ref_b)
            .map_err(|e| JsValue::from_str(&format!("{}", e)))?);
        Ok(serde_json::to_string(&ops).unwrap_or_default())
    }

    /// Commit log. Returns JSON.
    pub fn log(
        &self,
        reference: Option<String>,
        limit: Option<u32>,
        namespace: Option<String>,
    ) -> Result<String, JsValue> {
        let ref_name = reference.unwrap_or_else(|| "main".to_string());
        let max = limit.unwrap_or(10) as usize;
        let commits = in_namespace!(self, namespace, |repo| repo
            .log(&ref_name, max)
            .map_err(|e| JsValue::from_str(&format!("{}", e)))?);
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
        Ok(serde_json::to_string(&entries).unwrap_or_default())
    }

    /// Blame — who modified a path and why.
    pub fn blame(
        &self,
        path: &str,
        reference: Option<String>,
        namespace: Option<String>,
    ) -> Result<String, JsValue> {
        let ref_name = reference.unwrap_or_else(|| "main".to_string());
        let entry = in_namespace!(self, namespace, |repo| repo
            .blame(&ref_name, path)
            .map_err(|e| JsValue::from_str(&format!("{}", e)))?);
        Ok(serde_json::to_string(&entry).unwrap_or_default())
    }

    /// Create a speculation. Returns handle ID.
    pub fn speculate(
        &self,
        from: Option<String>,
        label: Option<String>,
        namespace: Option<String>,
    ) -> Result<u32, JsValue> {
        let from_ref = from.unwrap_or_else(|| "main".to_string());
        let made_in = namespace.clone();
        let handle = in_namespace!(self, namespace, |repo| repo
            .speculate(&from_ref, label)
            .map_err(|e| JsValue::from_str(&format!("{}", e)))?);
        if let Some(ns) = made_in {
            self.spec_namespaces
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(handle.id(), ns);
        }
        Ok(handle.id() as u32)
    }

    /// Get from a speculation.
    pub fn spec_get(&self, handle_id: u32, path: &str) -> Result<String, JsValue> {
        let handle = SpecHandle::from_id(handle_id as u64);
        let obj = in_namespace!(self, self.spec_namespace(handle.id()), |repo| repo
            .spec_get(handle, path)
            .map_err(|e| JsValue::from_str(&format!("{}", e)))?);
        let val = match &obj {
            Object::Atom(a) => match a {
                agentstategraph_core::Atom::Null => serde_json::Value::Null,
                agentstategraph_core::Atom::Bool(b) => serde_json::json!(b),
                agentstategraph_core::Atom::Int(i) => serde_json::json!(i),
                agentstategraph_core::Atom::UInt(u) => serde_json::json!(u),
                agentstategraph_core::Atom::Float(f) => serde_json::json!(f),
                agentstategraph_core::Atom::String(s) => serde_json::json!(s),
                _ => serde_json::json!(format!("{:?}", obj)),
            },
            _ => serde_json::json!(format!("{:?}", obj)),
        };
        Ok(serde_json::to_string(&val).unwrap_or_default())
    }

    /// Set in a speculation.
    pub fn spec_set(&self, handle_id: u32, path: &str, json_value: &str) -> Result<(), JsValue> {
        let handle = SpecHandle::from_id(handle_id as u64);
        let value: serde_json::Value = serde_json::from_str(json_value)
            .map_err(|e| JsValue::from_str(&format!("JSON: {}", e)))?;
        // As JSON: a hand conversion stored objects and arrays as strings.
        in_namespace!(self, self.spec_namespace(handle.id()), |repo| repo
            .spec_set_json(handle, path, &value)
            .map_err(|e| JsValue::from_str(&format!("{}", e))))
    }

    /// Commit a speculation.
    pub fn commit_speculation(
        &self,
        handle_id: u32,
        category: &str,
        description: &str,
        reasoning: Option<String>,
        confidence: Option<f64>,
    ) -> Result<String, JsValue> {
        let handle = SpecHandle::from_id(handle_id as u64);
        let opts = make_opts(description, category, reasoning, confidence);
        let id = in_namespace!(self, self.spec_namespace(handle.id()), |repo| repo
            .commit_speculation(handle, opts)
            .map_err(|e| JsValue::from_str(&format!("{}", e)))?);
        self.forget_spec(handle.id());
        Ok(id.to_string())
    }

    /// Discard a speculation.
    pub fn discard_speculation(&self, handle_id: u32) -> Result<(), JsValue> {
        let handle = SpecHandle::from_id(handle_id as u64);
        in_namespace!(self, self.spec_namespace(handle.id()), |repo| repo
            .discard_speculation(handle)
            .map_err(|e| JsValue::from_str(&format!("{}", e))))?;
        self.forget_spec(handle.id());
        Ok(())
    }

    /// Create an epoch.
    pub fn create_epoch(&self, id: &str, description: &str) -> Result<String, JsValue> {
        self.repo
            .create_epoch(id, description, vec![])
            .map(|e| format!("Epoch '{}' created", e.id))
            .map_err(|e| JsValue::from_str(&format!("{}", e)))
    }

    /// Seal an epoch.
    pub fn seal_epoch(&self, id: &str, summary: &str) -> Result<(), JsValue> {
        self.repo
            .seal_epoch(id, summary)
            .map_err(|e| JsValue::from_str(&format!("{}", e)))
    }

    // -----------------------------------------------------------------
    // TaskStore surface
    //
    // Plans/tasks cross the boundary as JSON. Consumers deserialize on
    // the JS side. See `agentstategraph-tasks` for schemas.
    // -----------------------------------------------------------------

    /// Create a plan. Returns the Plan as JSON.
    #[wasm_bindgen(js_name = tasksCreatePlan)]
    pub fn tasks_create_plan(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
        name: &str,
        description: Option<String>,
    ) -> Result<String, JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        let plan = store
            .create_plan(ref_name, name, description)
            .map_err(js_err)?;
        serde_json::to_string(&plan).map_err(js_err)
    }

    #[wasm_bindgen(js_name = tasksListPlans)]
    pub fn tasks_list_plans(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
    ) -> Result<String, JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        let plans = store.list_plans(ref_name).map_err(js_err)?;
        serde_json::to_string(&plans).map_err(js_err)
    }

    #[wasm_bindgen(js_name = tasksListPlansByStatus)]
    pub fn tasks_list_plans_by_status(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
        status: Option<String>,
    ) -> Result<String, JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        let parsed = status.as_deref().and_then(parse_plan_status);
        let plans = store
            .list_plans_by_status(ref_name, parsed)
            .map_err(js_err)?;
        serde_json::to_string(&plans).map_err(js_err)
    }

    #[wasm_bindgen(js_name = tasksGetPlan)]
    pub fn tasks_get_plan(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
        name: &str,
    ) -> Result<String, JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        let plan = store.get_plan(ref_name, name).map_err(js_err)?;
        serde_json::to_string(&plan).map_err(js_err)
    }

    #[wasm_bindgen(js_name = tasksArchivePlan)]
    pub fn tasks_archive_plan(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
        name: &str,
    ) -> Result<String, JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        let plan = store.archive_plan(ref_name, name).map_err(js_err)?;
        serde_json::to_string(&plan).map_err(js_err)
    }

    /// Mark a plan `completed` with a summary of what it did. Finishing
    /// the last task doesn't do this. Every task must be done or abandoned
    /// first, and the summary can't be empty. Closing a completed plan
    /// returns it as it is.
    #[wasm_bindgen(js_name = tasksClosePlan)]
    pub fn tasks_close_plan(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
        name: &str,
        summary: &str,
    ) -> Result<String, JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        let plan = store.close_plan(ref_name, name, summary).map_err(js_err)?;
        serde_json::to_string(&plan).map_err(js_err)
    }

    #[wasm_bindgen(js_name = tasksDeletePlan)]
    pub fn tasks_delete_plan(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
        name: &str,
    ) -> Result<(), JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        store.delete_plan(ref_name, name).map_err(js_err)
    }

    /// Add a task. `priority` is "low"|"medium"|"high"|"critical".
    /// `blockers_json` is a JSON array of task id strings (or null).
    #[wasm_bindgen(js_name = tasksAddTask)]
    #[allow(clippy::too_many_arguments)]
    pub fn tasks_add_task(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
        plan: &str,
        title: &str,
        priority: &str,
        parent_id: Option<String>,
        blockers_json: Option<String>,
        assigned_to: Option<String>,
    ) -> Result<String, JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        let prio = parse_priority(priority);
        let parent = parent_id.filter(|s| !s.is_empty()).map(TaskId);
        let blockers: Vec<TaskId> = match blockers_json {
            None => Vec::new(),
            Some(s) if s.is_empty() => Vec::new(),
            Some(s) => serde_json::from_str::<Vec<String>>(&s)
                .map_err(js_err)?
                .into_iter()
                .map(TaskId)
                .collect(),
        };
        let task = store
            .add_task(ref_name, plan, title, prio, parent, blockers, assigned_to)
            .map_err(js_err)?;
        serde_json::to_string(&task).map_err(js_err)
    }

    /// Add a task with the 0.6.0 extension fields (`payload`,
    /// `parent_change`, `on_complete`) and its `notes`. Pass `None` / null
    /// for any that's unset. `payload` is an arbitrary JSON value,
    /// `parent_change` a `"spec-id@version"` handle, `on_complete` a
    /// JSON-serialized `OnCompleteHook`, and `notes` free text (multi-line,
    /// at most 16 KiB of UTF-8; blank is none).
    #[wasm_bindgen(js_name = tasksAddTaskWithExtensions)]
    #[allow(clippy::too_many_arguments)]
    pub fn tasks_add_task_with_extensions(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
        plan: &str,
        title: &str,
        priority: &str,
        parent_id: Option<String>,
        blockers_json: Option<String>,
        assigned_to: Option<String>,
        payload_json: Option<String>,
        parent_change: Option<String>,
        on_complete_json: Option<String>,
        notes: Option<String>,
    ) -> Result<String, JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        let prio = parse_priority(priority);
        let parent = parent_id.filter(|s| !s.is_empty()).map(TaskId);
        let blockers: Vec<TaskId> = match blockers_json {
            None => Vec::new(),
            Some(s) if s.is_empty() => Vec::new(),
            Some(s) => serde_json::from_str::<Vec<String>>(&s)
                .map_err(js_err)?
                .into_iter()
                .map(TaskId)
                .collect(),
        };
        let payload: Option<serde_json::Value> = match payload_json {
            None => None,
            Some(s) if s.is_empty() => None,
            Some(s) => Some(serde_json::from_str(&s).map_err(js_err)?),
        };
        let on_complete: Option<OnCompleteHook> = match on_complete_json {
            None => None,
            Some(s) if s.is_empty() => None,
            Some(s) => Some(serde_json::from_str(&s).map_err(js_err)?),
        };
        let task = store
            .add_task_with_extensions(
                ref_name,
                plan,
                title,
                prio,
                parent,
                blockers,
                assigned_to,
                AddTaskOptions {
                    payload,
                    parent_change,
                    on_complete,
                    notes,
                },
            )
            .map_err(js_err)?;
        serde_json::to_string(&task).map_err(js_err)
    }

    #[wasm_bindgen(js_name = tasksListTasks)]
    pub fn tasks_list_tasks(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
        plan: &str,
    ) -> Result<String, JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        let tasks = store.list_tasks(ref_name, plan).map_err(js_err)?;
        serde_json::to_string(&tasks).map_err(js_err)
    }

    #[wasm_bindgen(js_name = tasksTaskIds)]
    pub fn tasks_task_ids(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
        plan: &str,
    ) -> Result<String, JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        let ids: Vec<String> = store
            .task_ids(ref_name, plan)
            .map_err(js_err)?
            .into_iter()
            .map(|i| i.0)
            .collect();
        serde_json::to_string(&ids).map_err(js_err)
    }

    #[wasm_bindgen(js_name = tasksGetTask)]
    pub fn tasks_get_task(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
        plan: &str,
        task_id: &str,
    ) -> Result<String, JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        let task = store
            .get_task(ref_name, plan, &TaskId(task_id.to_string()))
            .map_err(js_err)?;
        serde_json::to_string(&task).map_err(js_err)
    }

    #[wasm_bindgen(js_name = tasksStartTask)]
    pub fn tasks_start_task(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
        plan: &str,
        task_id: &str,
    ) -> Result<String, JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        let task = store
            .start_task(ref_name, plan, &TaskId(task_id.to_string()))
            .map_err(js_err)?;
        serde_json::to_string(&task).map_err(js_err)
    }

    /// Complete a task. `proof_kind` is "commit"|"file"|"test"|"text".
    #[wasm_bindgen(js_name = tasksCompleteTask)]
    #[allow(clippy::too_many_arguments)]
    pub fn tasks_complete_task(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
        plan: &str,
        task_id: &str,
        proof_kind: &str,
        proof_value: &str,
        proof_note: Option<String>,
    ) -> Result<String, JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        let kind = parse_proof_kind(proof_kind)
            .ok_or_else(|| JsValue::from_str(&format!("invalid proof kind: {proof_kind}")))?;
        let proof = Proof {
            kind,
            value: proof_value.to_string(),
            note: proof_note,
        };
        let task = store
            .complete_task(ref_name, plan, &TaskId(task_id.to_string()), proof)
            .map_err(js_err)?;
        serde_json::to_string(&task).map_err(js_err)
    }

    #[wasm_bindgen(js_name = tasksAbandonTask)]
    pub fn tasks_abandon_task(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
        plan: &str,
        task_id: &str,
        reason: &str,
    ) -> Result<String, JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        let task = store
            .abandon_task(ref_name, plan, &TaskId(task_id.to_string()), reason)
            .map_err(js_err)?;
        serde_json::to_string(&task).map_err(js_err)
    }

    #[wasm_bindgen(js_name = tasksSetPriority)]
    pub fn tasks_set_priority(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
        plan: &str,
        task_id: &str,
        priority: &str,
    ) -> Result<String, JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        let task = store
            .set_priority(
                ref_name,
                plan,
                &TaskId(task_id.to_string()),
                parse_priority(priority),
            )
            .map_err(js_err)?;
        serde_json::to_string(&task).map_err(js_err)
    }

    #[wasm_bindgen(js_name = tasksSetTitle)]
    pub fn tasks_set_title(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
        plan: &str,
        task_id: &str,
        title: &str,
    ) -> Result<String, JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        let task = store
            .set_title(ref_name, plan, &TaskId(task_id.to_string()), title)
            .map_err(js_err)?;
        serde_json::to_string(&task).map_err(js_err)
    }

    /// Replace a task's notes (multi-line, at most 16 KiB of UTF-8); null or
    /// blank text clears them. Works at any status.
    #[wasm_bindgen(js_name = tasksSetNotes)]
    pub fn tasks_set_notes(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
        plan: &str,
        task_id: &str,
        notes: Option<String>,
    ) -> Result<String, JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        let task = store
            .set_notes(
                ref_name,
                plan,
                &TaskId(task_id.to_string()),
                notes.as_deref(),
            )
            .map_err(js_err)?;
        serde_json::to_string(&task).map_err(js_err)
    }

    #[wasm_bindgen(js_name = tasksSetBlockers)]
    pub fn tasks_set_blockers(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
        plan: &str,
        task_id: &str,
        blockers_json: &str,
    ) -> Result<String, JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        let blockers: Vec<TaskId> = if blockers_json.is_empty() {
            Vec::new()
        } else {
            serde_json::from_str::<Vec<String>>(blockers_json)
                .map_err(js_err)?
                .into_iter()
                .map(TaskId)
                .collect()
        };
        let task = store
            .set_blockers(ref_name, plan, &TaskId(task_id.to_string()), blockers)
            .map_err(js_err)?;
        serde_json::to_string(&task).map_err(js_err)
    }

    #[wasm_bindgen(js_name = tasksAssignTask)]
    pub fn tasks_assign_task(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
        plan: &str,
        task_id: &str,
        agent: &str,
    ) -> Result<String, JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        let task = store
            .assign_task(ref_name, plan, &TaskId(task_id.to_string()), agent)
            .map_err(js_err)?;
        serde_json::to_string(&task).map_err(js_err)
    }

    #[wasm_bindgen(js_name = tasksUnassignTask)]
    pub fn tasks_unassign_task(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
        plan: &str,
        task_id: &str,
    ) -> Result<String, JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        let task = store
            .unassign_task(ref_name, plan, &TaskId(task_id.to_string()))
            .map_err(js_err)?;
        serde_json::to_string(&task).map_err(js_err)
    }

    #[wasm_bindgen(js_name = tasksNextTask)]
    pub fn tasks_next_task(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
        plan: &str,
    ) -> Result<String, JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        let task = store.next_task(ref_name, plan).map_err(js_err)?;
        serde_json::to_string(&task).map_err(js_err)
    }

    #[wasm_bindgen(js_name = tasksNextTaskFor)]
    pub fn tasks_next_task_for(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
        plan: &str,
        agent: Option<String>,
        include_unassigned: bool,
    ) -> Result<String, JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        let task = store
            .next_task_for(ref_name, plan, agent.as_deref(), include_unassigned)
            .map_err(js_err)?;
        serde_json::to_string(&task).map_err(js_err)
    }

    #[wasm_bindgen(js_name = tasksDerivedStatus)]
    pub fn tasks_derived_status(
        &self,
        prefix: &str,
        agent_id: &str,
        ref_name: &str,
        plan: &str,
        parent_id: &str,
    ) -> Result<String, JsValue> {
        let store = TaskStore::new(self.repo.clone(), prefix, agent_id);
        let status = store
            .derived_status(ref_name, plan, &TaskId(parent_id.to_string()))
            .map_err(js_err)?;
        serde_json::to_string(&status).map_err(js_err)
    }

    // -----------------------------------------------------------------
    // Migration surface
    // -----------------------------------------------------------------

    /// Check migration status. Returns a JSON report (see `CheckResult`).
    #[wasm_bindgen(js_name = migrateCheck)]
    pub fn migrate_check(&self, ref_name: &str, target: Option<String>) -> Result<String, JsValue> {
        let target_str = target.unwrap_or_else(|| SCHEMA_VERSION.to_string());
        let target_version = Version::parse(&target_str).map_err(js_err)?;
        let registry = Registry::builtin();
        let r = agentstategraph_migrate::check(&self.repo, ref_name, &target_version, &registry)
            .map_err(js_err)?;
        Ok(check_result_json(&r))
    }

    /// Run migrations. `mode` is `"apply"` or `"dry-run"`.
    #[wasm_bindgen(js_name = migrateRun)]
    pub fn migrate_run(
        &self,
        ref_name: &str,
        target: Option<String>,
        mode: &str,
    ) -> Result<String, JsValue> {
        let target_str = target.unwrap_or_else(|| SCHEMA_VERSION.to_string());
        let target_version = Version::parse(&target_str).map_err(js_err)?;
        let run_mode = match mode.to_lowercase().as_str() {
            "apply" => RunMode::Apply,
            "dry-run" | "dryrun" | "dry_run" => RunMode::DryRun,
            other => return Err(JsValue::from_str(&format!("invalid mode: {other}"))),
        };
        let registry = Registry::builtin();
        let r = registry
            .run(&self.repo, ref_name, &target_version, run_mode)
            .map_err(js_err)?;
        Ok(report_json(&r))
    }

    // -----------------------------------------------------------------
    // Session surface. Session + SessionStatus moved to
    // agentstategraph-core in 0.6.5; the facade still re-exports them
    // for back-compat, but new code imports from the canonical path
    // (see the top-of-file use statement). Repository::sessions()
    // returns a SessionManager. We surface the same shape as the
    // Python binding so JS consumers can round-trip Session records.
    // -----------------------------------------------------------------

    /// Create a durable session record. Returns the Session as JSON.
    #[wasm_bindgen(js_name = createSession)]
    #[allow(clippy::too_many_arguments)]
    pub fn create_session(
        &self,
        agent_id: &str,
        working_branch: Option<String>,
        parent_session: Option<String>,
        delegated_intent: Option<String>,
        report_to: Option<String>,
        path_scope: Option<String>,
    ) -> Result<String, JsValue> {
        let branch = working_branch.unwrap_or_else(|| "main".to_string());
        let log = self.repo.log(&branch, 1).map_err(js_err)?;
        let head = log
            .into_iter()
            .next()
            .map(|c| c.id)
            .ok_or_else(|| JsValue::from_str(&format!("ref {branch:?} empty")))?;
        let mgr = self.repo.sessions();
        let s = mgr
            .create(
                agent_id,
                &branch,
                head,
                agentstategraph::session::CreateSessionParams {
                    parent_session,
                    delegated_intent,
                    report_to,
                    path_scope,
                    scope_namespace: None,
                },
            )
            .map_err(js_err)?;
        serde_json::to_string(&s).map_err(js_err)
    }

    /// Fetch a session by id. Returns JSON, or "null" if not found.
    #[wasm_bindgen(js_name = getSession)]
    pub fn get_session(&self, id: &str) -> Result<String, JsValue> {
        let mgr = self.repo.sessions();
        let s = mgr.get(id).map_err(js_err)?;
        serde_json::to_string(&s).map_err(js_err)
    }

    /// List sessions, optionally filtered by agent_id.
    #[wasm_bindgen(js_name = listSessions)]
    pub fn list_sessions(&self, agent_filter: Option<String>) -> Result<String, JsValue> {
        let mgr = self.repo.sessions();
        let sessions = mgr.list(agent_filter.as_deref()).map_err(js_err)?;
        serde_json::to_string(&sessions).map_err(js_err)
    }

    /// End a session. `status` is "active" | "completed" | "abandoned".
    #[wasm_bindgen(js_name = endSession)]
    pub fn end_session(&self, id: &str, status: &str) -> Result<(), JsValue> {
        let st = parse_session_status(status)
            .ok_or_else(|| JsValue::from_str(&format!("invalid session status: {status}")))?;
        let mgr = self.repo.sessions();
        mgr.end(id, st).map_err(js_err)
    }

    // -----------------------------------------------------------------
    // Taint / quarantine / watch surface (0.7.75 §9d).
    //
    // Mirrors the FFI binding (`agentstategraph-ffi` taint functions).
    // Each mutator takes a `params_json` string shaped like the FFI
    // payload; we deserialize into the Rust *Params types and route to
    // the Repository method. Returns the new taint id (for create
    // methods) or unit (for resolve methods), serialized as a bare JSON
    // string for id and empty Ok for unit.
    // -----------------------------------------------------------------

    /// Apply a taint. `params_json` shape:
    /// `{"name","effect","reason","severity","expires","propagate","agent_id","metadata"}`.
    /// Returns the new taint id.
    pub fn taint(&self, ref_name: &str, path: &str, params_json: &str) -> Result<String, JsValue> {
        let params = parse_taint_params(params_json)?;
        self.repo.taint(ref_name, path, params).map_err(js_err)
    }

    /// Resolve a taint by name on `path`. `params_json` shape:
    /// `{"reason","proof","agent_id"}`.
    pub fn untaint(
        &self,
        ref_name: &str,
        path: &str,
        name: &str,
        params_json: &str,
    ) -> Result<(), JsValue> {
        let params = parse_untaint_params(params_json)?;
        self.repo
            .untaint(ref_name, path, name, params)
            .map_err(js_err)
    }

    /// Apply a quarantine. `params_json` shape:
    /// `{"name","reason","severity","authorized_agents","expires","propagate","agent_id"}`.
    pub fn quarantine(
        &self,
        ref_name: &str,
        path: &str,
        params_json: &str,
    ) -> Result<String, JsValue> {
        let params = parse_quarantine_params(params_json)?;
        self.repo.quarantine(ref_name, path, params).map_err(js_err)
    }

    /// Release a quarantine. `params_json` shape matches `untaint`.
    pub fn unquarantine(
        &self,
        ref_name: &str,
        path: &str,
        name: &str,
        params_json: &str,
    ) -> Result<(), JsValue> {
        let params = parse_untaint_params(params_json)?;
        self.repo
            .unquarantine(ref_name, path, name, params)
            .map_err(js_err)
    }

    /// Apply a watch. `params_json` shape:
    /// `{"name","reason","metric","threshold","direction","check_interval_secs","expires",
    ///   "severity","propagate","agent_id"}`.
    pub fn watch(&self, ref_name: &str, path: &str, params_json: &str) -> Result<String, JsValue> {
        let params = parse_watch_params(params_json)?;
        self.repo.watch_path(ref_name, path, params).map_err(js_err)
    }

    /// Remove a watch. `params_json` shape: `{"reason","agent_id"}`.
    pub fn unwatch(
        &self,
        ref_name: &str,
        path: &str,
        name: &str,
        params_json: &str,
    ) -> Result<(), JsValue> {
        let params = parse_unwatch_params(params_json)?;
        self.repo
            .unwatch(ref_name, path, name, params)
            .map_err(js_err)
    }

    /// List taints / quarantines / watches. Returns a JSON array of
    /// [`Taint`] records.
    #[wasm_bindgen(js_name = listTaints)]
    pub fn list_taints(
        &self,
        path_prefix: Option<String>,
        kind: Option<String>,
        include_resolved: bool,
    ) -> Result<String, JsValue> {
        let parsed_kind = match kind.as_deref() {
            None => None,
            Some(s) => match parse_taint_kind_wasm(s) {
                Some(k) => Some(k),
                None => return Err(JsValue::from_str(&format!("unknown kind: {s}"))),
            },
        };
        let list = self
            .repo
            .list_taints(path_prefix.as_deref(), parsed_kind, include_resolved)
            .map_err(js_err)?;
        serde_json::to_string(&list).map_err(js_err)
    }

    /// Check taint status for `path` given `agent_id` + `confidence`.
    /// Returns a [`TaintCheck`] JSON object.
    #[wasm_bindgen(js_name = checkTaint)]
    pub fn check_taint(
        &self,
        path: &str,
        agent_id: Option<String>,
        confidence: Option<f64>,
    ) -> Result<String, JsValue> {
        let agent = agent_id.unwrap_or_default();
        let conf = confidence.unwrap_or(0.0);
        let check = self.repo.check_taint(path, &agent, conf).map_err(js_err)?;
        serde_json::to_string(&check).map_err(js_err)
    }

    /// List epochs. Returns JSON.
    pub fn list_epochs(&self) -> Result<String, JsValue> {
        let entries = self
            .repo
            .list_epochs()
            .map_err(|e| JsValue::from_str(&format!("{}", e)))?;
        let json: Vec<serde_json::Value> = entries
            .iter()
            .map(|e| {
                serde_json::json!({
                    "id": e.id,
                    "description": e.description,
                    "status": format!("{:?}", e.status),
                    "commits": e.commit_count,
                })
            })
            .collect();
        Ok(serde_json::to_string(&json).unwrap_or_default())
    }

    /// List epochs across every workspace. Returns JSON.
    ///
    /// `list_epochs` returns only the active workspace's epochs. This binding
    /// cannot select a workspace, so without this it could not reach epochs
    /// outside the default one at all.
    pub fn list_all_epochs(&self) -> Result<String, JsValue> {
        let entries = self
            .repo
            .list_all_epochs()
            .map_err(|e| JsValue::from_str(&format!("{}", e)))?;
        let json: Vec<serde_json::Value> = entries
            .iter()
            .map(|e| {
                serde_json::json!({
                    "id": e.id,
                    "description": e.description,
                    "status": format!("{:?}", e.status),
                    "commits": e.commit_count,
                    "scope": e.scope.as_storage_str(),
                    "namespace": e.namespace,
                })
            })
            .collect();
        Ok(serde_json::to_string(&json).unwrap_or_default())
    }
}

// ---------------------------------------------------------------------------
// PolicyStore surface
//
// Mirrors the Python (§2) / TS (§3) idiom: complex types (Policy,
// Decision, ChangeProposal, Situation, Selector, ...) cross the
// boundary as JSON strings. Consumers `JSON.parse` on the JS side.
// See `agentstategraph-policy` for schemas.
// ---------------------------------------------------------------------------

/// PolicyStore — situation-matching authorization + change-cost
/// policies. Wraps `agentstategraph_policy::PolicyStore`.
///
/// Construct from a `WasmAgentStateGraph`, a path prefix (e.g.
/// `/policies`), and an agent id.
#[wasm_bindgen]
pub struct WasmPolicyStore {
    inner: PolicyBackend,
}

impl WasmPolicyStore {
    /// Construct directly from a `Repository` handle. Used by the
    /// integration tests that run under wasm-bindgen-test and need a
    /// SqliteStorage-backed store rather than the IndexedDB-backed
    /// `WasmAgentStateGraph`. Not exported to JS (plain Rust `impl`).
    #[doc(hidden)]
    pub fn from_repo(repo: Arc<Repository>, prefix: &str, agent_id: &str) -> Self {
        Self {
            inner: PolicyBackend::new(repo, prefix, agent_id),
        }
    }
}

#[wasm_bindgen]
impl WasmPolicyStore {
    /// Create a PolicyStore bound to an AgentStateGraph instance.
    #[wasm_bindgen(constructor)]
    pub fn new(asg: &WasmAgentStateGraph, prefix: &str, agent_id: &str) -> WasmPolicyStore {
        WasmPolicyStore {
            inner: PolicyBackend::new(asg.repo.clone(), prefix, agent_id),
        }
    }

    /// Write a proposed (unratified) policy. Returns `"path@version"`.
    /// `policy_json` is the serialized Policy struct.
    pub fn propose(&self, ref_name: &str, policy_json: &str) -> Result<String, JsValue> {
        let p: Policy = serde_json::from_str(policy_json).map_err(js_err)?;
        self.inner.propose(ref_name, p).map_err(js_err)
    }

    /// Ratify an unratified proposal at `path`.
    pub fn ratify(
        &self,
        ref_name: &str,
        path: &str,
        ratifier: &str,
        reasoning: &str,
    ) -> Result<(), JsValue> {
        self.inner
            .ratify(ref_name, path, ratifier, reasoning)
            .map_err(js_err)
    }

    /// Replace the active policy at `path` with `new_policy_json`.
    /// Returns the new `"path@version"` handle.
    pub fn supersede(
        &self,
        ref_name: &str,
        path: &str,
        new_policy_json: &str,
    ) -> Result<String, JsValue> {
        let p: Policy = serde_json::from_str(new_policy_json).map_err(js_err)?;
        self.inner.supersede(ref_name, path, p).map_err(js_err)
    }

    /// List every policy (active versions, ratified or not). Returns a
    /// JSON array.
    ///
    /// `tenantFilter` (0.7.5 §3b / §5d): `None`/undefined keeps
    /// back-compat (all policies considered). When provided, routes
    /// through the Rust `list_scoped` variant so only policies whose
    /// `tenant_id` is unset (global) or equal to the filter are
    /// returned.
    pub fn list(
        &self,
        ref_name: &str,
        prefix_filter: Option<String>,
        tenant_filter: Option<String>,
    ) -> Result<String, JsValue> {
        let policies = self
            .inner
            .list_scoped(ref_name, prefix_filter.as_deref(), tenant_filter.as_deref())
            .map_err(js_err)?;
        serde_json::to_string(&policies).map_err(js_err)
    }

    /// List currently-active policies (ratified AND `active_from <= now`).
    ///
    /// `tenantFilter` (0.7.5 §3b / §5d) matches [`Self::list`] semantics.
    pub fn active(
        &self,
        ref_name: &str,
        prefix_filter: Option<String>,
        tenant_filter: Option<String>,
    ) -> Result<String, JsValue> {
        let policies = self
            .inner
            .active_scoped(ref_name, prefix_filter.as_deref(), tenant_filter.as_deref())
            .map_err(js_err)?;
        serde_json::to_string(&policies).map_err(js_err)
    }

    /// Fetch a policy at `path`. If `version` is provided, returns the
    /// pinned historical version; otherwise the current active version.
    pub fn get(&self, ref_name: &str, path: &str, version: Option<u64>) -> Result<String, JsValue> {
        let policy = self.inner.get(ref_name, path, version).map_err(js_err)?;
        serde_json::to_string(&policy).map_err(js_err)
    }

    /// Walk the supersedes chain (oldest first → current).
    pub fn history(&self, ref_name: &str, path: &str) -> Result<String, JsValue> {
        let policies = self.inner.history(ref_name, path).map_err(js_err)?;
        serde_json::to_string(&policies).map_err(js_err)
    }

    /// Authorization evaluation (POLICY_V1.md §5). Returns a Decision
    /// JSON object.
    ///
    /// `tenantFilter` (0.7.5 §3b / §5d) routes through the Rust
    /// `evaluate_scoped` variant: `None`/undefined considers every
    /// policy (back-compat); `Some("acme")` restricts matching to
    /// policies whose `tenant_id` is unset (global) or equal to
    /// `"acme"`.
    pub fn evaluate(
        &self,
        ref_name: &str,
        situation_json: &str,
        action: &str,
        agent_id: &str,
        tenant_filter: Option<String>,
    ) -> Result<String, JsValue> {
        let sit: Situation = serde_json::from_str(situation_json).map_err(js_err)?;
        let decision = self
            .inner
            .evaluate_scoped(ref_name, &sit, action, agent_id, tenant_filter.as_deref())
            .map_err(js_err)?;
        serde_json::to_string(&decision).map_err(js_err)
    }

    /// Change-proposal evaluation (POLICY_V1.md §22.2). Returns a
    /// Decision JSON object.
    ///
    /// `tenantFilter` (0.7.5 §3b / §5d) matches [`Self::evaluate`] semantics.
    #[wasm_bindgen(js_name = evaluateChange)]
    pub fn evaluate_change(
        &self,
        ref_name: &str,
        proposal_json: &str,
        tenant_filter: Option<String>,
    ) -> Result<String, JsValue> {
        let prop: ChangeProposal = serde_json::from_str(proposal_json).map_err(js_err)?;
        let decision = self
            .inner
            .evaluate_change_scoped(ref_name, &prop, tenant_filter.as_deref())
            .map_err(js_err)?;
        serde_json::to_string(&decision).map_err(js_err)
    }

    // ---- 0.7.75-beta.3 §9d follow-up: real sign / verify ----
    //
    // Mirrors the TypeScript wiring from 0.7.5-beta.2 (commit 8290bf4).
    // `set_external_evaluator` remains a stub per plan §4c — register
    // runners via the MCP server builders instead of the binding
    // boundary.

    /// Sign the active policy at `path` with an Ed25519 private key.
    /// `private_key_hex` is a 32-byte seed encoded as 64 hex chars.
    /// Returns a JSON string `{algorithm, signer_key_id,
    /// signature_hex}`.
    pub fn sign(
        &self,
        ref_name: &str,
        path: &str,
        signer_key_id: &str,
        private_key_hex: &str,
    ) -> Result<String, JsValue> {
        use agentstategraph_policy::PolicySignature;
        use agentstategraph_policy_sign::{canonicalize, Ed25519Signer, PolicySigner};

        let seed_vec = hex::decode(private_key_hex)
            .map_err(|e| js_err(format!("invalid private_key_hex: {e}")))?;
        let seed: [u8; 32] = seed_vec
            .as_slice()
            .try_into()
            .map_err(|_| js_err("private_key_hex must decode to 32 bytes"))?;
        let signer = Ed25519Signer::from_bytes(signer_key_id.to_string(), &seed);

        let policy = self
            .inner
            .get(ref_name, path, None)
            .map_err(|e| js_err(e.to_string()))?;
        let canonical = canonicalize(&policy).map_err(|e| js_err(e.to_string()))?;
        let (key_id, sig_bytes) = signer.sign(&canonical).map_err(|e| js_err(e.to_string()))?;
        let sig_hex = hex::encode(&sig_bytes);
        let signature = PolicySignature::Ed25519 {
            signer_key_id: key_id.clone(),
            signature_hex: sig_hex.clone(),
        };
        self.inner
            .set_signature(ref_name, path, signature)
            .map_err(|e| js_err(e.to_string()))?;
        let envelope = serde_json::json!({
            "algorithm": "ed25519",
            "signer_key_id": key_id,
            "signature_hex": sig_hex,
        });
        serde_json::to_string(&envelope).map_err(js_err)
    }

    /// Verify the Ed25519 signature on the policy at `path` using
    /// `public_key_hex` (64-char hex / 32-byte key). Returns
    /// `{valid: true, algorithm, signer_key_id}` on success,
    /// `{valid: false, reason}` otherwise.
    pub fn verify(
        &self,
        ref_name: &str,
        path: &str,
        public_key_hex: &str,
    ) -> Result<String, JsValue> {
        use agentstategraph_policy::PolicySignature;
        use agentstategraph_policy_sign::{
            canonicalize, Ed25519Verifier, InMemoryKeyRegistry, PolicyVerifier,
        };

        let policy = self
            .inner
            .get(ref_name, path, None)
            .map_err(|e| js_err(e.to_string()))?;
        let Some(sig) = policy.signature.as_ref() else {
            let env = serde_json::json!({"valid": false, "reason": "unsigned"});
            return serde_json::to_string(&env).map_err(js_err);
        };
        let PolicySignature::Ed25519 {
            signer_key_id,
            signature_hex,
        } = sig;

        let pk_vec = hex::decode(public_key_hex)
            .map_err(|e| js_err(format!("invalid public_key_hex: {e}")))?;
        let pk_bytes: [u8; 32] = pk_vec
            .as_slice()
            .try_into()
            .map_err(|_| js_err("public_key_hex must decode to 32 bytes"))?;
        let verifying_key = ed25519_dalek::VerifyingKey::from_bytes(&pk_bytes)
            .map_err(|e| js_err(format!("invalid verifying key: {e}")))?;

        let mut registry = InMemoryKeyRegistry::new();
        registry.insert(signer_key_id.clone(), verifying_key);
        let verifier = Ed25519Verifier::new(registry);

        let sig_bytes = match hex::decode(signature_hex) {
            Ok(b) => b,
            Err(e) => {
                let env = serde_json::json!({
                    "valid": false,
                    "reason": format!("invalid signature_hex: {e}"),
                });
                return serde_json::to_string(&env).map_err(js_err);
            }
        };
        let canonical = canonicalize(&policy).map_err(|e| js_err(e.to_string()))?;
        match verifier.verify(signer_key_id, &sig_bytes, &canonical) {
            Ok(()) => {
                let env = serde_json::json!({
                    "valid": true,
                    "algorithm": "ed25519",
                    "signer_key_id": signer_key_id,
                });
                serde_json::to_string(&env).map_err(js_err)
            }
            Err(e) => {
                let env = serde_json::json!({
                    "valid": false,
                    "reason": e.to_string(),
                });
                serde_json::to_string(&env).map_err(js_err)
            }
        }
    }

    /// Attach or update the external evaluator reference on the
    /// policy at `path` (stub). Returns the same envelope as `sign` /
    /// `verify`. Until the runtime-side mutator lands, callers can set
    /// `external_evaluator` on the policy JSON before propose /
    /// supersede — the field is preserved by serde round-trip.
    #[wasm_bindgen(js_name = setExternalEvaluator)]
    #[allow(unused_variables)]
    pub fn set_external_evaluator(
        &self,
        ref_name: &str,
        path: &str,
        config_json: Option<String>,
    ) -> Result<String, JsValue> {
        let envelope = serde_json::json!({
            "error": "not yet wired",
            "hint": "set policy.external_evaluator before propose/supersede",
        });
        serde_json::to_string(&envelope).map_err(js_err)
    }

    /// List ratified policies whose `triggers` intersect `tokens_json`
    /// (a JSON array of strings). Convenience wrapper exposing the
    /// filter `evaluate_change` uses internally.
    #[wasm_bindgen(js_name = checkTokens)]
    pub fn check_tokens(&self, ref_name: &str, tokens_json: &str) -> Result<String, JsValue> {
        let tokens: Vec<String> = serde_json::from_str(tokens_json).map_err(js_err)?;
        let token_set: std::collections::HashSet<&str> =
            tokens.iter().map(|s| s.as_str()).collect();
        let actives = self.inner.active(ref_name, None).map_err(js_err)?;
        let matched: Vec<Policy> = actives
            .into_iter()
            .filter(|p| p.triggers.iter().any(|t| token_set.contains(t.as_str())))
            .collect();
        serde_json::to_string(&matched).map_err(js_err)
    }
}

// ---------------------------------------------------------------------------
// Helpers (non-exported)
// ---------------------------------------------------------------------------

fn js_err<E: std::fmt::Display>(e: E) -> JsValue {
    JsValue::from_str(&format!("{}", e))
}

fn parse_priority(s: &str) -> Priority {
    match s.to_lowercase().as_str() {
        "low" => Priority::Low,
        "high" => Priority::High,
        "critical" => Priority::Critical,
        _ => Priority::Medium,
    }
}

fn parse_plan_status(s: &str) -> Option<agentstategraph_tasks::PlanStatus> {
    match s.to_lowercase().as_str() {
        "active" => Some(agentstategraph_tasks::PlanStatus::Active),
        "completed" => Some(agentstategraph_tasks::PlanStatus::Completed),
        "archived" => Some(agentstategraph_tasks::PlanStatus::Archived),
        _ => None,
    }
}

fn parse_session_status(s: &str) -> Option<SessionStatus> {
    match s.to_lowercase().as_str() {
        "active" => Some(SessionStatus::Active),
        "completed" => Some(SessionStatus::Completed),
        "abandoned" => Some(SessionStatus::Abandoned),
        _ => None,
    }
}

fn parse_proof_kind(s: &str) -> Option<ProofKind> {
    match s.to_lowercase().as_str() {
        "commit" => Some(ProofKind::Commit),
        "file" => Some(ProofKind::File),
        "test" => Some(ProofKind::Test),
        "text" => Some(ProofKind::Text),
        _ => None,
    }
}

fn check_result_json(r: &CheckResult) -> String {
    let v = match r {
        CheckResult::UpToDate { version } => serde_json::json!({
            "status": "up_to_date",
            "version": version.to_string(),
        }),
        CheckResult::UpgradeAvailable {
            from,
            to,
            migrations,
        } => serde_json::json!({
            "status": "upgrade_available",
            "from": from.to_string(),
            "to": to.to_string(),
            "migrations": migrations,
        }),
        CheckResult::Downgrade { db, binary } => serde_json::json!({
            "status": "downgrade",
            "db": db.to_string(),
            "binary": binary.to_string(),
        }),
        CheckResult::Unversioned { implicit } => serde_json::json!({
            "status": "unversioned",
            "implicit": implicit.to_string(),
        }),
        CheckResult::Corrupt(msg) => serde_json::json!({
            "status": "corrupt",
            "message": msg,
        }),
    };
    serde_json::to_string(&v).unwrap_or_default()
}

fn report_json(r: &agentstategraph_migrate::Report) -> String {
    let mode = match r.mode {
        RunMode::DryRun => "dry-run",
        RunMode::Apply => "apply",
    };
    let steps: Vec<serde_json::Value> = r
        .steps
        .iter()
        .map(|s| {
            serde_json::json!({
                "name": s.name,
                "describe": s.describe,
                "from": s.from.to_string(),
                "to": s.to.to_string(),
                "status": step_status_str(s.status),
                "commit_id": s.commit_id.as_ref().map(|c| c.to_string()),
                "notes": s.notes,
            })
        })
        .collect();
    let v = serde_json::json!({
        "from": r.from.to_string(),
        "target": r.target.to_string(),
        "final_version": r.final_version.to_string(),
        "mode": mode,
        "steps": steps,
    });
    serde_json::to_string(&v).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Taint parameter parsers (mirrors the FFI taint binding). Accepts the
// FFI-shaped payload: `{"name","effect","reason","severity","expires",
// "propagate","agent_id","metadata"}` etc. Missing optional fields default
// the same way the FFI does.
// ---------------------------------------------------------------------------

fn parse_taint_effect_wasm(s: &str) -> Option<TaintEffect> {
    match s.to_lowercase().as_str() {
        "warn" => Some(TaintEffect::Warn),
        "block" => Some(TaintEffect::Block),
        "review" => Some(TaintEffect::Review),
        "isolate" => Some(TaintEffect::Isolate),
        "advisory" => Some(TaintEffect::Advisory),
        _ => None,
    }
}

fn parse_taint_severity_wasm(s: Option<&str>) -> TaintSeverity {
    match s.unwrap_or("medium").to_lowercase().as_str() {
        "low" => TaintSeverity::Low,
        "high" => TaintSeverity::High,
        "critical" => TaintSeverity::Critical,
        _ => TaintSeverity::Medium,
    }
}

fn parse_taint_kind_wasm(s: &str) -> Option<TaintKind> {
    match s.to_lowercase().as_str() {
        "taint" => Some(TaintKind::Taint),
        "quarantine" => Some(TaintKind::Quarantine),
        "watch" => Some(TaintKind::Watch),
        _ => None,
    }
}

fn parse_rfc3339(v: Option<&serde_json::Value>) -> Option<chrono::DateTime<chrono::Utc>> {
    v.and_then(|x| x.as_str())
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&chrono::Utc))
}

fn parse_taint_params(json: &str) -> Result<TaintParams, JsValue> {
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|e| js_err(format!("invalid params: {e}")))?;
    let name = v
        .get("name")
        .and_then(|x| x.as_str())
        .ok_or_else(|| JsValue::from_str("missing 'name'"))?
        .to_string();
    let effect = v
        .get("effect")
        .and_then(|x| x.as_str())
        .and_then(parse_taint_effect_wasm)
        .ok_or_else(|| JsValue::from_str("missing or invalid 'effect'"))?;
    let metadata: TaintMetadata = match v.get("metadata") {
        Some(m) if !m.is_null() => serde_json::from_value(m.clone()).map_err(js_err)?,
        _ => TaintMetadata::new(),
    };
    Ok(TaintParams {
        name,
        effect,
        reason: v
            .get("reason")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        severity: parse_taint_severity_wasm(v.get("severity").and_then(|x| x.as_str())),
        expires_at: parse_rfc3339(v.get("expires")),
        propagate: v.get("propagate").and_then(|x| x.as_bool()).unwrap_or(true),
        metadata,
        agent_id: v
            .get("agent_id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
    })
}

fn parse_untaint_params(json: &str) -> Result<UntaintParams, JsValue> {
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|e| js_err(format!("invalid params: {e}")))?;
    Ok(UntaintParams {
        reason: v
            .get("reason")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        proof: v.get("proof").and_then(|x| x.as_str()).map(str::to_string),
        agent_id: v
            .get("agent_id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
    })
}

fn parse_quarantine_params(json: &str) -> Result<QuarantineParams, JsValue> {
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|e| js_err(format!("invalid params: {e}")))?;
    let name = v
        .get("name")
        .and_then(|x| x.as_str())
        .ok_or_else(|| JsValue::from_str("missing 'name'"))?
        .to_string();
    let authorized: Vec<String> = v
        .get("authorized_agents")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Ok(QuarantineParams {
        name,
        reason: v
            .get("reason")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        severity: parse_taint_severity_wasm(v.get("severity").and_then(|x| x.as_str())),
        authorized_agents: authorized,
        expires_at: parse_rfc3339(v.get("expires")),
        propagate: v.get("propagate").and_then(|x| x.as_bool()).unwrap_or(true),
        agent_id: v
            .get("agent_id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
    })
}

fn parse_watch_params(json: &str) -> Result<WatchParams, JsValue> {
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|e| js_err(format!("invalid params: {e}")))?;
    let name = v
        .get("name")
        .and_then(|x| x.as_str())
        .ok_or_else(|| JsValue::from_str("missing 'name'"))?
        .to_string();
    let direction = match v
        .get("direction")
        .and_then(|x| x.as_str())
        .unwrap_or("above")
    {
        "below" => WatchDirection::Below,
        _ => WatchDirection::Above,
    };
    Ok(WatchParams {
        name,
        reason: v
            .get("reason")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        metric: v.get("metric").and_then(|x| x.as_str()).map(str::to_string),
        threshold: v.get("threshold").and_then(|x| x.as_f64()),
        direction,
        check_interval_secs: v.get("check_interval_secs").and_then(|x| x.as_u64()),
        expires_at: parse_rfc3339(v.get("expires")),
        severity: parse_taint_severity_wasm(v.get("severity").and_then(|x| x.as_str())),
        propagate: v.get("propagate").and_then(|x| x.as_bool()).unwrap_or(true),
        agent_id: v
            .get("agent_id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
    })
}

fn parse_unwatch_params(json: &str) -> Result<UnwatchParams, JsValue> {
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|e| js_err(format!("invalid params: {e}")))?;
    Ok(UnwatchParams {
        reason: v.get("reason").and_then(|x| x.as_str()).map(str::to_string),
        agent_id: v
            .get("agent_id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
    })
}

fn step_status_str(s: StepStatus) -> &'static str {
    match s {
        StepStatus::WouldApply => "would-apply",
        StepStatus::WouldSkip => "would-skip",
        StepStatus::Applied => "applied",
        StepStatus::Skipped => "skipped",
        StepStatus::Failed => "failed",
    }
}

/// One caller's handle on a repository (DESIGN.md Plan F t-012), from
/// `WasmAgentStateGraph.scoped(context_json)`. It works in the context's
/// namespace and stamps the context's agent, principal, delegation and
/// device on every commit. It allows every operation, as a plain
/// repository's handles do.
///
/// `call(operation, request_json)` runs any operation of the shared set
/// (`WasmScopedRepository.operations()`) and returns its result as JSON;
/// `get`, `set` and `delete` are typed shortcuts. A failure throws a string
/// that starts with its stable code, then `: `.
#[wasm_bindgen]
pub struct WasmScopedRepository {
    handle: agentstategraph::ScopedRepo,
}

impl WasmScopedRepository {
    fn run(
        &self,
        operation: &str,
        request: serde_json::Value,
    ) -> Result<serde_json::Value, JsValue> {
        agentstategraph::ops::call(&self.handle, operation, &request)
            .map_err(|e| JsValue::from_str(&format!("{}: {}", e.code(), e)))
    }
}

#[wasm_bindgen]
impl WasmScopedRepository {
    /// The operations `call` takes, as a JSON list.
    pub fn operations() -> String {
        serde_json::to_string(agentstategraph::ops::OPERATIONS).unwrap_or_default()
    }

    /// Run `operation` with `request_json` (a JSON object, or nothing) and
    /// return its result as JSON.
    pub fn call(&self, operation: &str, request_json: Option<String>) -> Result<String, JsValue> {
        let request = match request_json {
            Some(text) => serde_json::from_str(&text)
                .map_err(|e| JsValue::from_str(&format!("invalid_operation: JSON error: {}", e)))?,
            None => serde_json::json!({}),
        };
        Ok(serde_json::to_string(&self.run(operation, request)?).unwrap_or_default())
    }

    /// The value at `path` on `reference` (default `main`), as JSON.
    pub fn get(&self, path: &str, reference: Option<String>) -> Result<String, JsValue> {
        let value = self.run(
            "get",
            serde_json::json!({ "path": path, "ref": reference.unwrap_or_else(|| "main".into()) }),
        )?;
        Ok(serde_json::to_string(&value).unwrap_or_default())
    }

    /// Write `json_value` at `path`. Returns the commit id.
    pub fn set(
        &self,
        path: &str,
        json_value: &str,
        description: &str,
        reference: Option<String>,
        category: Option<String>,
    ) -> Result<String, JsValue> {
        let value: serde_json::Value = serde_json::from_str(json_value)
            .map_err(|e| JsValue::from_str(&format!("invalid_operation: JSON error: {}", e)))?;
        let written = self.run(
            "set",
            serde_json::json!({
                "path": path, "value": value, "description": description,
                "ref": reference.unwrap_or_else(|| "main".into()),
                "category": category.unwrap_or_else(|| "checkpoint".into()),
            }),
        )?;
        Ok(written["commit"].as_str().unwrap_or_default().to_string())
    }

    /// Remove the value at `path`. Returns the commit id.
    pub fn delete(
        &self,
        path: &str,
        description: &str,
        reference: Option<String>,
        category: Option<String>,
    ) -> Result<String, JsValue> {
        let written = self.run(
            "delete",
            serde_json::json!({
                "path": path, "description": description,
                "ref": reference.unwrap_or_else(|| "main".into()),
                "category": category.unwrap_or_else(|| "checkpoint".into()),
            }),
        )?;
        Ok(written["commit"].as_str().unwrap_or_default().to_string())
    }
}

/// A guarded repository (DESIGN.md Plan F, "checked handles in the
/// bindings"), from `WasmAgentStateGraph.guarded`: the handles it makes are
/// checked by its authorizer and, with `audit`, recorded. An
/// `own_namespace` handle reads another namespace's commits as not found; a
/// `policy` handle is judged by the store's ratified policies.
#[wasm_bindgen]
pub struct WasmGuardedRepository {
    inner: agentstategraph_policy::Guarded,
}

#[wasm_bindgen]
impl WasmGuardedRepository {
    /// A checked handle for the caller `context_json` describes, as
    /// `WasmAgentStateGraph.scoped` takes it. A refused call throws a string
    /// that starts with `denied: `.
    pub fn scoped(&self, context_json: &str) -> Result<WasmScopedRepository, JsValue> {
        let context: serde_json::Value = serde_json::from_str(context_json)
            .map_err(|e| JsValue::from_str(&format!("JSON error: {}", e)))?;
        let handle = self
            .inner
            .scoped_json(&context)
            .map_err(|e| JsValue::from_str(&format!("{}", e)))?;
        Ok(WasmScopedRepository { handle })
    }

    /// Take the audit events recorded since the last drain, as JSON
    /// `{"events": [...], "dropped": n}`, oldest first. Throws a string that
    /// starts with its code when opened without `audit`.
    pub fn audit_drain(&self) -> Result<String, JsValue> {
        let drained = self
            .inner
            .audit_drain()
            .map_err(|e| JsValue::from_str(&format!("{}: {}", e.code(), e)))?;
        Ok(serde_json::to_string(&drained).unwrap_or_default())
    }

    /// The authorizer its options named.
    #[wasm_bindgen(getter)]
    pub fn authorizer(&self) -> String {
        self.inner.authorizer().to_string()
    }
}
