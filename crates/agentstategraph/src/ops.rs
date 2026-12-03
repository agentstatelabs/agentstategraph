//! Scoped handles as JSON (DESIGN.md Plan F t-012).
//!
//! The FFI and the language bindings give their callers a [`ScopedRepo`]
//! through this one operation set, so a handle behaves the same in every
//! language. A binding makes the handle from a JSON [`CallContext`]
//! ([`context_from_json`]), then sends it operations by name with a JSON
//! request ([`call`]), and gets back `{"ok": <result>}` or
//! `{"error": <message>, "code": <stable code>}`.
//!
//! [`OPERATIONS`] lists the names. Requests use the field names of the C
//! ABI's `agentstategraph_repository_call` where an operation is in both.
//! Commit options in a request (`category`, `description`, `reasoning`,
//! `confidence`, `tags`, `tool_calls`) are taken as given, except that the
//! handle stamps the context's agent, principal, delegation and device on
//! every commit, so a request naming another agent changes nothing.
//!
//! A `category` of `migrate` becomes `Custom("Migrate-requested")`: a
//! binding has no capability check, so `/_meta` writes stay refused, as
//! they are through the C ABI.
//!
//! A handle from a repository's `scoped` allows every operation. A binding
//! host that wants its handles checked opens a guarded repository from JSON
//! options (`agentstategraph_policy::Guarded`; DESIGN.md Plan F, "checked
//! handles in the bindings"). Its handles go through an authorizer and,
//! when asked, record audit events, which [`audit_drain_json`] hands back as
//! [`audit_event_json`] shows them.

use std::collections::BTreeMap;

use agentstategraph_core::{
    Commit, DelegationLink, IntentCategory, Namespace, ObjectId, QueryFilters, SessionStatus,
    ToolCall,
};
use agentstategraph_taint::{
    QuarantineParams, TaintEffect, TaintKind, TaintMetadata, TaintParams, TaintSeverity,
    UntaintParams, UnwatchParams, WatchDirection, WatchParams,
};
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::authz::{AuditEvent, AuditOutcome, Decision, MemoryAuditSink};
use crate::context::CallContext;
use crate::repo::{CommitOptions, RepoError, RetentionPolicy};
use crate::scoped::ScopedRepo;
use crate::session::CreateSessionParams;
use crate::speculation::SpecHandle;

/// Every operation [`call`] takes.
pub const OPERATIONS: &[&str] = &[
    "context",
    "init",
    "get",
    "set",
    "set_cas",
    "delete",
    "head",
    "branch.create",
    "branch.list",
    "branch.delete",
    "merge",
    "merge.checked",
    "merge.base",
    "merge.preview",
    "diff",
    "log",
    "commit.get",
    "blame",
    "query.commits",
    "explore.list_paths",
    "explore.get_tree",
    "explore.search_values",
    "explore.stats",
    "explore.commit_graph",
    "explore.intent_tree",
    "explore.history",
    "spec.create",
    "spec.set",
    "spec.delete",
    "spec.compare",
    "spec.commit",
    "spec.discard",
    "spec.list",
    "epoch.create",
    "epoch.get",
    "epoch.list",
    "epoch.seal",
    "epoch.archive",
    "epoch.export",
    "taint.apply",
    "taint.remove",
    "quarantine.apply",
    "quarantine.remove",
    "watch.apply",
    "watch.remove",
    "taint.get",
    "taint.list",
    "taint.check",
    "session.create",
    "session.get",
    "session.end",
    "namespace.current",
    "namespace.create",
    "namespace.list",
    "namespace.delete",
    "gc.dry_run",
    "gc.sweep",
    "gc.vacuum",
];

/// A [`CallContext`] from JSON: `agent_id` (required), and optionally
/// `principal`, `namespace`, `session`, `epoch`, `device`, `request_id`,
/// `groups` (strings), `attributes` (an object) and `delegation` (a list of
/// delegation links). The host vouches for every field: ASG doesn't
/// authenticate.
pub fn context_from_json(value: &Value) -> Result<CallContext, RepoError> {
    let Value::Object(_) = value else {
        return Err(bad("the context must be a JSON object"));
    };
    let mut context = CallContext::new(required(value, "agent_id")?);
    if let Some(principal) = optional(value, "principal") {
        context = context.with_principal(principal);
    }
    if let Some(namespace) = optional(value, "namespace") {
        context = context.with_namespace(namespace_named(&namespace)?);
    }
    if let Some(session) = optional(value, "session") {
        context = context.with_session(session);
    }
    if let Some(epoch) = optional(value, "epoch") {
        context = context.with_epoch(epoch);
    }
    if let Some(device) = optional(value, "device") {
        context = context.with_device(device);
    }
    if let Some(request_id) = optional(value, "request_id") {
        context = context.with_request_id(request_id);
    }
    if value.get("groups").is_some() {
        context = context.with_groups(strings(value, "groups")?);
    }
    if let Some(attributes) = value.get("attributes") {
        let attributes: BTreeMap<String, Value> = typed(attributes, "attributes")?;
        for (name, attribute) in attributes {
            context = context.with_attribute(name, attribute);
        }
    }
    if let Some(delegation) = value.get("delegation") {
        let links: Vec<DelegationLink> = typed(delegation, "delegation")?;
        context = context.with_delegation(links);
    }
    Ok(context)
}

/// The JSON a [`call`] answers with: `{"ok": value}`, or
/// [`error_json`] for an error.
pub fn reply(result: Result<Value, RepoError>) -> Value {
    match result {
        Ok(value) => json!({ "ok": value }),
        Err(error) => error_json(&error),
    }
}

/// An error as JSON: `{"error": message, "code": code}`, with the
/// `conflicts` of a merge that has them.
pub fn error_json(error: &RepoError) -> Value {
    let mut body = json!({ "error": error.to_string(), "code": error.code() });
    if let RepoError::MergeConflicts(conflicts) = error {
        body["conflicts"] = serde_json::to_value(conflicts).unwrap_or(Value::Null);
    }
    body
}

/// Run `operation` on `handle` with `request`, a JSON object. See the
/// [module docs](self).
pub fn call(handle: &ScopedRepo, operation: &str, request: &Value) -> Result<Value, RepoError> {
    let empty = json!({});
    let request = match request {
        Value::Object(_) => request,
        Value::Null => &empty,
        _ => return Err(bad("the request must be a JSON object")),
    };
    let r = Request(request);
    match operation {
        "context" => Ok(context_json(handle)),
        "init" => Ok(commit_id(handle.init()?)),

        // State
        "get" => handle.get_json(&r.reference(), &r.path_or_root()),
        "set" => {
            let id = handle.set_json(&r.reference(), &r.str("path")?, r.value()?, r.options()?)?;
            Ok(commit_id(id))
        }
        "set_cas" => {
            let id = handle.set_json_cas(
                &r.reference(),
                r.object_id("expected_head")?,
                &r.str("path")?,
                r.value()?,
                r.options()?,
            )?;
            Ok(commit_id(id))
        }
        "delete" => Ok(commit_id(handle.delete(
            &r.reference(),
            &r.str("path")?,
            r.options()?,
        )?)),
        "head" => Ok(json!({ "head": handle.head(&r.reference())?.to_string() })),

        // Branches and merges
        "branch.create" => {
            let from = r.opt("from").unwrap_or_else(|| "main".into());
            Ok(commit_id(handle.branch(&r.str("name")?, &from)?))
        }
        "branch.list" => Ok(Value::Array(
            handle
                .list_branches(r.opt("prefix").as_deref())?
                .into_iter()
                .map(|(name, id)| json!({ "name": name, "commit": id.to_string() }))
                .collect(),
        )),
        "branch.delete" => Ok(json!({ "deleted": handle.delete_branch(&r.str("name")?)? })),
        "merge" => Ok(commit_id(handle.merge(
            &r.str("source")?,
            &r.target(),
            r.options_as(IntentCategory::Merge)?,
        )?)),
        "merge.checked" => Ok(commit_id(handle.merge_checked(
            &r.str("source")?,
            &r.target(),
            r.options_as(IntentCategory::Merge)?,
            r.bool("allow_deletions").unwrap_or(false),
        )?)),
        "merge.base" => Ok(commit_id(
            handle.merge_base(&r.str("source")?, &r.target())?,
        )),
        "merge.preview" => {
            let p = handle.preview_merge(&r.str("source")?, &r.target())?;
            Ok(json!({
                "fast_forward": p.fast_forward, "added": p.added, "changed": p.changed,
                "removed": p.removed, "conflicts": p.conflicts,
            }))
        }

        // History
        "diff" => to_json(handle.diff(&r.str("ref_a")?, &r.str("ref_b")?)?),
        "log" => Ok(commits_json(
            &handle.log(&r.reference(), r.usize("limit").unwrap_or(20))?,
        )),
        "commit.get" => Ok(handle
            .get_commit(&r.object_id("id")?)?
            .map(|c| commit_json(&c))
            .unwrap_or(Value::Null)),
        "blame" => to_json(handle.blame(&r.reference(), &r.str("path")?)?),
        "query.commits" => {
            let filters = QueryFilters {
                agent_id: r.opt("agent_id"),
                intent_category: r.opt("intent_category"),
                tags: r.0.get("tags").map(|_| r.strings("tags")).transpose()?,
                reasoning_contains: r.opt("reasoning_contains"),
                confidence_range: r.f64("confidence_min").zip(r.f64("confidence_max")),
                has_deviations: r.bool("has_deviations"),
                ..Default::default()
            };
            Ok(commits_json(&handle.query_commits_paged(
                &r.reference(),
                &filters,
                r.usize("limit").unwrap_or(50),
                r.usize("offset").unwrap_or(0),
            )?))
        }

        // Explorer
        "explore.list_paths" => to_json(handle.list_paths(
            &r.reference(),
            &r.opt("prefix").unwrap_or_else(|| "/".into()),
            r.usize("max_depth"),
        )?),
        "explore.get_tree" => handle.get_tree(
            &r.reference(),
            &r.opt("prefix").unwrap_or_else(|| "/".into()),
        ),
        "explore.search_values" => Ok(Value::Array(
            handle
                .search_values(&r.reference(), &r.str("query")?, r.usize("max_results"))?
                .into_iter()
                .map(|(path, value)| json!({ "path": path, "value": value }))
                .collect(),
        )),
        "explore.stats" => handle.stats(&r.reference()),
        "explore.commit_graph" => Ok(Value::Array(
            handle.commit_graph(&r.reference(), r.usize("depth").unwrap_or(100))?,
        )),
        "explore.intent_tree" => {
            handle.intent_tree(&r.reference(), r.opt("root_commit_id").as_deref())
        }
        "explore.history" => handle.history_report(
            &r.opt("by").unwrap_or_else(|| "day".into()),
            r.usize("milestones").unwrap_or(50),
            r.bool("refresh").unwrap_or(true),
            r.bool("store").unwrap_or(false),
        ),

        // Speculations
        "spec.create" => Ok(json!({
            "handle": handle.speculate(&r.reference(), r.opt("label"))?.id()
        })),
        "spec.set" => {
            handle.spec_set_json(r.spec()?, &r.str("path")?, r.value()?)?;
            Ok(json!({ "updated": true }))
        }
        "spec.delete" => {
            handle.spec_delete(r.spec()?, &r.str("path")?)?;
            Ok(json!({ "deleted": true }))
        }
        "spec.compare" => {
            let handles =
                r.0.get("handles")
                    .and_then(Value::as_array)
                    .ok_or_else(|| bad("missing field: handles"))?
                    .iter()
                    .map(|v| {
                        v.as_u64()
                            .map(SpecHandle::from_id)
                            .ok_or_else(|| bad("handles must be integers"))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
            let comparison = handle.compare_speculations(&handles)?;
            Ok(json!({
                "base_ref": comparison.base_ref,
                "entries": comparison.entries.into_iter().map(|entry| json!({
                    "handle": entry.handle.id(), "label": entry.label, "diff": entry.diff_from_base,
                })).collect::<Vec<_>>(),
            }))
        }
        "spec.commit" => Ok(commit_id(
            handle.commit_speculation(r.spec()?, r.options()?)?,
        )),
        "spec.discard" => {
            handle.discard_speculation(r.spec()?)?;
            Ok(json!({ "discarded": true }))
        }
        "spec.list" => Ok(Value::Array(
            handle
                .list_speculations()?
                .into_iter()
                .map(|(h, label)| json!({ "handle": h.id(), "label": label }))
                .collect(),
        )),

        // Epochs
        "epoch.create" => {
            let root_intents = match r.0.get("root_intents") {
                Some(_) => r.strings("root_intents")?,
                None => Vec::new(),
            };
            to_json(handle.create_epoch(
                &r.str("id")?,
                &r.opt("description").unwrap_or_default(),
                root_intents,
            )?)
        }
        "epoch.get" => to_json(handle.get_epoch(&r.str("id")?)?),
        "epoch.list" => to_json(handle.list_epochs()?),
        "epoch.seal" => {
            handle.seal_epoch(&r.str("id")?, &r.opt("summary").unwrap_or_default())?;
            Ok(json!({ "sealed": true }))
        }
        "epoch.archive" => {
            handle.archive_epoch(&r.str("id")?)?;
            Ok(json!({ "archived": true }))
        }
        "epoch.export" => handle.export_epoch(&r.str("id")?),

        // Taints, quarantines and watches: the handle's agent applies and
        // lifts them, in its namespace.
        "taint.apply" => {
            let params = TaintParams {
                name: r.str("name")?,
                effect: r.typed_or("effect", TaintEffect::Warn)?,
                reason: r.str("reason")?,
                severity: r.typed_or("severity", TaintSeverity::Medium)?,
                expires_at: r.time("expires_at")?,
                propagate: r.bool("propagate").unwrap_or(true),
                metadata: r.typed_or("metadata", TaintMetadata::new())?,
                agent_id: String::new(),
            };
            Ok(json!({ "id": handle.taint(&r.reference(), &r.str("path")?, params)? }))
        }
        "taint.remove" => {
            handle.untaint(&r.reference(), &r.str("path")?, &r.str("name")?, r.lift()?)?;
            Ok(json!({ "removed": true }))
        }
        "quarantine.apply" => {
            let params = QuarantineParams {
                name: r.str("name")?,
                reason: r.str("reason")?,
                severity: r.typed_or("severity", TaintSeverity::High)?,
                authorized_agents: match r.0.get("authorized_agents") {
                    Some(_) => r.strings("authorized_agents")?,
                    None => Vec::new(),
                },
                expires_at: r.time("expires_at")?,
                propagate: r.bool("propagate").unwrap_or(true),
                agent_id: String::new(),
            };
            Ok(json!({ "id": handle.quarantine(&r.reference(), &r.str("path")?, params)? }))
        }
        "quarantine.remove" => {
            handle.unquarantine(&r.reference(), &r.str("path")?, &r.str("name")?, r.lift()?)?;
            Ok(json!({ "removed": true }))
        }
        "watch.apply" => {
            let params = WatchParams {
                name: r.str("name")?,
                reason: r.str("reason")?,
                metric: r.opt("metric"),
                threshold: r.f64("threshold"),
                direction: r.typed_or("direction", WatchDirection::Above)?,
                check_interval_secs: r.0.get("check_interval_secs").and_then(Value::as_u64),
                expires_at: r.time("expires_at")?,
                severity: r.typed_or("severity", TaintSeverity::Medium)?,
                propagate: r.bool("propagate").unwrap_or(true),
                agent_id: String::new(),
            };
            Ok(json!({ "id": handle.watch_path(&r.reference(), &r.str("path")?, params)? }))
        }
        "watch.remove" => {
            let params = UnwatchParams {
                reason: r.opt("reason"),
                agent_id: String::new(),
            };
            handle.unwatch(&r.reference(), &r.str("path")?, &r.str("name")?, params)?;
            Ok(json!({ "removed": true }))
        }
        "taint.get" => to_json(handle.get_taint(&r.str("id")?)?),
        "taint.list" => {
            let kind: Option<TaintKind> = match r.0.get("kind") {
                Some(Value::Null) | None => None,
                Some(kind) => Some(typed(kind, "kind")?),
            };
            to_json(handle.list_taints(
                r.opt("path").as_deref(),
                kind,
                r.bool("include_resolved").unwrap_or(false),
            )?)
        }
        "taint.check" => {
            to_json(handle.check_taint(&r.str("path")?, r.f64("confidence").unwrap_or(1.0))?)
        }

        // Sessions: the handle's agent's, in its namespace.
        "session.create" => to_json(handle.create_session(
            &r.opt("working_branch").unwrap_or_else(|| "main".into()),
            CreateSessionParams {
                parent_session: r.opt("parent_session"),
                delegated_intent: r.opt("delegated_intent"),
                report_to: r.opt("report_to"),
                path_scope: r.opt("path_scope"),
                scope_namespace: None,
            },
        )?),
        "session.get" => to_json(handle.get_session(&r.str("id")?)?),
        "session.end" => {
            let status = r.typed_or("status", SessionStatus::Completed)?;
            handle.end_session(&r.str("id")?, status)?;
            Ok(json!({ "ended": true }))
        }

        // Namespaces
        "namespace.current" => Ok(json!({ "namespace": handle.namespace().as_str() })),
        "namespace.create" => {
            handle.create_namespace(namespace_named(&r.str("name")?)?.as_str())?;
            Ok(json!({ "created": true }))
        }
        "namespace.list" => to_json(handle.list_namespaces()?),
        "namespace.delete" => Ok(json!({ "deleted": handle.delete_namespace(&r.str("name")?)? })),

        // GC
        "gc.dry_run" => handle.gc_dry_run(),
        "gc.sweep" => {
            let default = RetentionPolicy::default();
            let policy = RetentionPolicy {
                keep_recent: r.usize("keep_recent").unwrap_or(default.keep_recent),
                checkpoint_every: r
                    .usize("checkpoint_every")
                    .unwrap_or(default.checkpoint_every),
                keep_milestones: r.bool("keep_milestones").unwrap_or(default.keep_milestones),
            };
            handle.gc_sweep(
                policy,
                r.bool("mutate").unwrap_or(false),
                r.bool("vacuum").unwrap_or(false),
            )
        }
        "gc.vacuum" => handle.gc_vacuum(),

        other => Err(bad(format!("unknown operation: {other}"))),
    }
}

/// What a handle is: its context, and where it acts.
fn context_json(handle: &ScopedRepo) -> Value {
    let mut body = call_context_json(handle.context());
    body["namespace"] = json!(handle.namespace().as_str());
    body["session"] = json!(handle.session());
    body["epoch"] = json!(handle.epoch());
    body
}

/// A context as JSON, in [`context_from_json`]'s field names, with the
/// principal it acts for (the agent's own id when it names none).
fn call_context_json(context: &CallContext) -> Value {
    json!({
        "agent_id": context.agent_id,
        "principal": context.principal(),
        "namespace": context.namespace.as_ref().map(Namespace::as_str),
        "session": context.session,
        "epoch": context.epoch,
        "device": context.device,
        "request_id": context.request_id,
        "groups": context.groups,
        "attributes": context.attributes,
        "delegation": context.delegation,
    })
}

/// An audit event as JSON, the same in every binding:
///
/// ```json
/// {
///   "at": "2026-12-02T10:00:00Z",
///   "operation": "set_json",
///   "action": "write",
///   "target": {"namespace": "team-a", "ref": "main", "path": "/x", "id": null},
///   "context": {"agent_id": "agent/a", "principal": "human/alice", ...},
///   "decision": {"kind": "allow"},
///   "outcome": {"kind": "succeeded", "commit": "ab12..."}
/// }
/// ```
///
/// `operation` is the [`ScopedRepo`] method, not the [`call`] operation
/// name. A decision is `allow`, `deny` (with `reason`) or `allow_except`
/// (with `except`, the path prefixes left out). An outcome is `allowed`,
/// `denied` (with `reason`), `succeeded` (with `commit`, or null) or
/// `failed` (with `code`). See [`AuditEvent`].
pub fn audit_event_json(event: &AuditEvent) -> Value {
    let decision = match &event.decision {
        Decision::Allow => json!({ "kind": "allow" }),
        Decision::Deny(reason) => json!({ "kind": "deny", "reason": reason }),
        Decision::AllowExcept(prefixes) => json!({ "kind": "allow_except", "except": prefixes }),
    };
    let outcome = match &event.outcome {
        AuditOutcome::Allowed => json!({ "kind": "allowed" }),
        AuditOutcome::Denied { reason } => json!({ "kind": "denied", "reason": reason }),
        AuditOutcome::Succeeded { commit } => json!({
            "kind": "succeeded",
            "commit": commit.as_ref().map(ToString::to_string),
        }),
        AuditOutcome::Failed { code } => json!({ "kind": "failed", "code": code }),
    };
    json!({
        "at": event.at.to_rfc3339(),
        "operation": event.operation,
        "action": event.action.as_str(),
        "target": {
            "namespace": event.target.namespace.as_str(),
            "ref": event.target.ref_name,
            "path": event.target.path,
            "id": event.target.id,
        },
        "context": call_context_json(&event.context),
        "decision": decision,
        "outcome": outcome,
    })
}

/// What a bounded [`MemoryAuditSink`] has recorded since the last drain,
/// taken from it: `{"events": [...], "dropped": n}`, the events as
/// [`audit_event_json`] shows them, oldest first, and how many had no room
/// (see [`MemoryAuditSink::bounded`]).
pub fn audit_drain_json(sink: &MemoryAuditSink) -> Value {
    let (events, dropped) = sink.drain_counting();
    json!({
        "events": events.iter().map(audit_event_json).collect::<Vec<_>>(),
        "dropped": dropped,
    })
}

/// A request's fields.
struct Request<'a>(&'a Value);

impl Request<'_> {
    fn opt(&self, key: &str) -> Option<String> {
        optional(self.0, key)
    }

    fn str(&self, key: &str) -> Result<String, RepoError> {
        required(self.0, key)
    }

    fn bool(&self, key: &str) -> Option<bool> {
        self.0.get(key).and_then(Value::as_bool)
    }

    fn f64(&self, key: &str) -> Option<f64> {
        self.0.get(key).and_then(Value::as_f64)
    }

    fn usize(&self, key: &str) -> Option<usize> {
        self.0
            .get(key)
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
    }

    fn strings(&self, key: &str) -> Result<Vec<String>, RepoError> {
        strings(self.0, key)
    }

    /// The ref named by `ref`, `main` by default.
    fn reference(&self) -> String {
        self.opt("ref").unwrap_or_else(|| "main".into())
    }

    /// A merge's target: `target`, `main` by default.
    fn target(&self) -> String {
        self.opt("target").unwrap_or_else(|| "main".into())
    }

    fn path_or_root(&self) -> String {
        self.opt("path").unwrap_or_else(|| "/".into())
    }

    fn value(&self) -> Result<&Value, RepoError> {
        self.0
            .get("value")
            .ok_or_else(|| bad("missing field: value"))
    }

    fn object_id(&self, key: &str) -> Result<ObjectId, RepoError> {
        let hex = self.str(key)?;
        ObjectId::from_hex(&hex).ok_or_else(|| bad(format!("{key} isn't a commit id: {hex}")))
    }

    fn spec(&self) -> Result<SpecHandle, RepoError> {
        self.0
            .get("handle")
            .and_then(Value::as_u64)
            .map(SpecHandle::from_id)
            .ok_or_else(|| bad("missing field: handle"))
    }

    fn time(&self, key: &str) -> Result<Option<DateTime<Utc>>, RepoError> {
        self.opt(key)
            .map(|s| {
                DateTime::parse_from_rfc3339(&s)
                    .map(|t| t.with_timezone(&Utc))
                    .map_err(|e| bad(format!("{key} isn't an RFC 3339 time: {e}")))
            })
            .transpose()
    }

    /// `key` as `T`, or `default` when the request leaves it out.
    fn typed_or<T: DeserializeOwned>(&self, key: &str, default: T) -> Result<T, RepoError> {
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(default),
            Some(value) => typed(value, key),
        }
    }

    /// The reason and proof that lift a taint or quarantine.
    fn lift(&self) -> Result<UntaintParams, RepoError> {
        Ok(UntaintParams {
            reason: self.str("reason")?,
            proof: self.opt("proof"),
            agent_id: String::new(),
        })
    }

    /// Commit options from the request, `checkpoint` by default.
    fn options(&self) -> Result<CommitOptions, RepoError> {
        let category = self
            .opt("category")
            .map(|c| parse_category(&c))
            .unwrap_or(IntentCategory::Checkpoint);
        self.options_as(category)
    }

    /// Commit options with `category` unless the request names one.
    fn options_as(&self, category: IntentCategory) -> Result<CommitOptions, RepoError> {
        let category = self
            .opt("category")
            .map(|c| parse_category(&c))
            .unwrap_or(category);
        let mut options = CommitOptions::new("", category, self.str("description")?);
        if let Some(reasoning) = self.opt("reasoning") {
            options = options.with_reasoning(reasoning);
        }
        if let Some(confidence) = self.f64("confidence") {
            options = options.with_confidence(confidence);
        }
        if self.0.get("tags").is_some() {
            options = options.with_tags(self.strings("tags")?);
        }
        if let Some(calls) = self.0.get("tool_calls") {
            let calls: Vec<ToolCall> = typed(calls, "tool_calls")?;
            if !calls.is_empty() {
                options = options.with_tool_calls(calls);
            }
        }
        Ok(options)
    }
}

/// A request's intent category. `migrate` isn't `Migrate`: see the
/// [module docs](self).
fn parse_category(s: &str) -> IntentCategory {
    match s.to_lowercase().as_str() {
        "explore" | "exploration" => IntentCategory::Explore,
        "refine" | "refinement" => IntentCategory::Refine,
        "fix" | "correction" => IntentCategory::Fix,
        "rollback" => IntentCategory::Rollback,
        "checkpoint" => IntentCategory::Checkpoint,
        "merge" => IntentCategory::Merge,
        "migrate" => IntentCategory::Custom("Migrate-requested".into()),
        "plan" => IntentCategory::Plan,
        other => IntentCategory::Custom(other.to_string()),
    }
}

fn bad(message: impl Into<String>) -> RepoError {
    RepoError::InvalidOperation(message.into())
}

fn optional(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

fn required(value: &Value, key: &str) -> Result<String, RepoError> {
    optional(value, key).ok_or_else(|| bad(format!("missing field: {key}")))
}

fn strings(value: &Value, key: &str) -> Result<Vec<String>, RepoError> {
    match value.get(key) {
        Some(field) => typed(field, key),
        None => Ok(Vec::new()),
    }
}

fn typed<T: DeserializeOwned>(value: &Value, key: &str) -> Result<T, RepoError> {
    serde_json::from_value(value.clone()).map_err(|e| bad(format!("invalid {key}: {e}")))
}

fn namespace_named(name: &str) -> Result<Namespace, RepoError> {
    Namespace::new(name).map_err(|e| bad(format!("invalid namespace '{name}': {e}")))
}

fn to_json<T: serde::Serialize>(value: T) -> Result<Value, RepoError> {
    serde_json::to_value(value).map_err(|e| RepoError::InvalidOperation(e.to_string()))
}

fn commit_id(id: ObjectId) -> Value {
    json!({ "commit": id.to_string() })
}

/// A commit as the C ABI's `query.commits` shows one, with its principal.
fn commit_json(commit: &Commit) -> Value {
    json!({
        "id": commit.id.to_string(),
        "agent_id": commit.agent_id,
        "principal": commit.authority.principal,
        "device": commit.device,
        "intent_category": format!("{:?}", commit.intent.category),
        "intent_description": commit.intent.description,
        "tags": commit.intent.tags,
        "reasoning": commit.reasoning,
        "confidence": commit.confidence,
        "parents": commit.parents.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "timestamp": commit.timestamp.to_rfc3339(),
    })
}

fn commits_json(commits: &[Commit]) -> Value {
    Value::Array(commits.iter().map(commit_json).collect())
}
