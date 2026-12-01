//! `PolicyStore` — handle bound to a `Repository` + path prefix.
//!
//! All policy operations go through this type. Writes commit with
//! `IntentCategory::PolicyPropose` / `PolicyRatify` / `PolicySupersede` /
//! `PolicySign` so policy activity is natively filterable in log and blame
//! queries.

use std::sync::Arc;

use agentstategraph::{CallContext, CommitOptions, RepoError, Repository};
use agentstategraph_core::{IntentCategory, ObjectId};
use chrono::Utc;

use crate::error::PolicyError;
use crate::evaluator;
use crate::external::ExternalEvaluatorRegistry;
use crate::paths;
use crate::selector::Situation;
use crate::types::{ChangeProposal, Decision, ExternalEvaluatorRef, Policy, PolicySignature};
use crate::verifier::SignatureVerifier;

/// How many times a read-modify-write rebuilds on a moved head before
/// giving up with a write conflict (matches the task store).
const MAX_CAS_RETRIES: u32 = 32;

/// The span of a policy evaluation, named `$name`, with the fields
/// [`evaluation`] records and any given.
macro_rules! evaluation_span {
    ($name:literal $(, $($fields:tt)*)?) => {
        tracing::info_span!(
            $name,
            asg.policy.decision = tracing::field::Empty,
            error.type = tracing::field::Empty,
            otel.status_code = tracing::field::Empty,
            $($($fields)*)?
        )
    };
}

/// Describe the metrics to the recorder, before the first is recorded.
fn describe_metrics() {
    static DESCRIBED: std::sync::Once = std::sync::Once::new();
    DESCRIBED.call_once(|| {
        metrics::describe_counter!(
            "asg.policy.decisions",
            "Policy evaluations, by the decision they reached."
        );
        metrics::describe_counter!(
            "asg.policy.evaluator.errors",
            "External policy evaluations that failed, so that their policies were skipped."
        );
    });
}

/// Run an evaluation in its span, recording its decision or how it failed,
/// and count the decision in `asg.policy.decisions`.
fn evaluation(
    span: tracing::Span,
    evaluate: impl FnOnce() -> Result<Decision, PolicyError>,
) -> Result<Decision, PolicyError> {
    let _entered = span.enter();
    let result = evaluate();
    describe_metrics();
    match &result {
        Ok(decision) => {
            span.record("asg.policy.decision", decision.kind());
            metrics::counter!("asg.policy.decisions", "asg.policy.decision" => decision.kind())
                .increment(1);
        }
        Err(e) => {
            span.record("error.type", e.code());
            span.record("otel.status_code", "error");
        }
    }
    result
}

/// Handle bound to a `Repository` + path prefix. Mirrors the
/// `agentstategraph-tasks` `TaskStore` pattern.
pub struct PolicyStore {
    repo: Arc<Repository>,
    prefix: String,
    /// The provenance this store's commits carry; its agent id is also
    /// `proposed_by` on the policies it writes.
    context: CallContext,
    /// Optional signature verifier. When `None` the store is in
    /// pass-through mode and never inspects `Policy::signature`
    /// (back-compat with pre-0.7.5 callers).
    verifier: Option<Arc<dyn SignatureVerifier>>,
    /// If `true` and a verifier is registered, policies without a
    /// `signature` field are filtered out of `active()` the same way
    /// an unratified proposal is. Defaults to `false` so unsigned
    /// policies remain live.
    require_signed: bool,
    /// Optional registry of external-evaluator runners (0.7.5 §4a).
    /// When set, policies whose `external_evaluator.kind` matches a
    /// registered runner are dispatched through it instead of the
    /// local evaluator. Unregistered kinds are treated as skipped.
    external_evaluators: Option<Arc<ExternalEvaluatorRegistry>>,
}

impl PolicyStore {
    /// A store whose commits are made by `agent_id`. Same as
    /// [`PolicyStore::with_context`] with `CallContext::new(agent_id)`.
    pub fn new(
        repo: Arc<Repository>,
        prefix: impl Into<String>,
        agent_id: impl Into<String>,
    ) -> Self {
        Self::with_context(repo, prefix, CallContext::new(agent_id))
    }

    /// A store whose commits carry `context`'s provenance: its agent,
    /// authorizing principal, delegation chain and device. `proposed_by`
    /// records the context's agent id.
    pub fn with_context(
        repo: Arc<Repository>,
        prefix: impl Into<String>,
        context: CallContext,
    ) -> Self {
        let mut prefix = prefix.into();
        if prefix.ends_with('/') {
            prefix.pop();
        }
        Self {
            repo,
            prefix,
            context,
            verifier: None,
            require_signed: false,
            external_evaluators: None,
        }
    }

    /// Install a signature verifier. Policies whose signature fails
    /// verification are treated as not-currently-active by
    /// [`Self::active`] and therefore ignored by `evaluate` /
    /// `evaluate_change`. Pass-through if never called.
    pub fn with_verifier(mut self, verifier: Arc<dyn SignatureVerifier>) -> Self {
        self.verifier = Some(verifier);
        self
    }

    /// When `true` (and a verifier is registered) unsigned policies
    /// are filtered out of [`Self::active`]. Defaults to `false`.
    ///
    /// No-op when no verifier is registered — unsigned policies stay
    /// live in pass-through mode.
    pub fn with_require_signed(mut self, require_signed: bool) -> Self {
        self.require_signed = require_signed;
        self
    }

    /// Install an external-evaluator registry (0.7.5 §4a). Policies
    /// whose `external_evaluator.kind` matches a registered runner are
    /// dispatched through it inside `evaluate_scoped` /
    /// `evaluate_change_scoped`; policies with an unregistered kind
    /// are silently skipped (treated as not-matching). Pass-through
    /// when never called — every policy goes through the local
    /// evaluator.
    pub fn with_external_evaluators(mut self, registry: Arc<ExternalEvaluatorRegistry>) -> Self {
        self.external_evaluators = Some(registry);
        self
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    pub fn agent_id(&self) -> &str {
        &self.context.agent_id
    }

    /// The provenance this store's commits carry.
    pub fn context(&self) -> &CallContext {
        &self.context
    }

    // -----------------------------------------------------------------
    // Write operations
    // -----------------------------------------------------------------

    /// Write a proposed policy (not yet ratified). Fails if an entry
    /// already lives at the same path — supersede instead.
    ///
    /// The `path`, `version`, `proposed_by`, and `proposed_at` fields
    /// are normalized/overridden on write: callers pass a `Policy` with
    /// `path` set to the intended logical path (slashes, with or without
    /// leading `/`), and the store writes version = 1, `proposed_by =
    /// agent_id`, `proposed_at = now`, `ratified_by = None`.
    pub fn propose(&self, ref_name: &str, mut policy: Policy) -> Result<String, PolicyError> {
        let normalized = paths::normalize(&policy.path)?;
        policy.path = normalized.clone();
        policy.version = 1;
        policy.proposed_by = self.context.agent_id.clone();
        policy.proposed_at = Utc::now();
        policy.ratified_by = None;
        policy.ratified_at = None;
        policy.ratification_reasoning = None;
        policy.supersedes = None;
        if policy.active_from.timestamp() == 0 {
            policy.active_from = Utc::now();
        }

        let path = paths::active(&self.prefix, &normalized);
        let value = serde_json::to_value(&policy)?;
        // Existence check and write must see the same head, or two
        // concurrent proposals at one path both pass the check and the second
        // silently replaces the first.
        for _ in 0..MAX_CAS_RETRIES {
            let head = self.repo.head(ref_name)?;
            if self.exists(ref_name, &normalized)? {
                return Err(PolicyError::AlreadyExists(normalized));
            }
            match self.repo.set_json_cas(
                ref_name,
                head,
                &path,
                &value,
                self.commit_opts(
                    IntentCategory::PolicyPropose,
                    format!("Propose policy {}", policy.handle()),
                ),
            ) {
                Ok(_) => return Ok(policy.handle()),
                Err(RepoError::WriteConflict) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Err(RepoError::WriteConflict.into())
    }

    /// Ratify an unratified proposal at `path`. Fails if the policy
    /// does not exist, is already ratified, or the ratifier / reasoning
    /// are empty.
    pub fn ratify(
        &self,
        ref_name: &str,
        path: &str,
        ratifier: &str,
        reasoning: &str,
    ) -> Result<(), PolicyError> {
        if ratifier.trim().is_empty() {
            return Err(PolicyError::Invalid("ratifier required".into()));
        }
        let normalized = paths::normalize(path)?;
        self.update_active(ref_name, &normalized, |policy| {
            if policy.is_ratified() {
                return Err(PolicyError::AlreadyRatified(policy.handle()));
            }
            policy.ratified_by = Some(ratifier.to_string());
            policy.ratified_at = Some(Utc::now());
            policy.ratification_reasoning = if reasoning.is_empty() {
                None
            } else {
                Some(reasoning.to_string())
            };
            Ok((
                IntentCategory::PolicyRatify,
                format!("Ratify policy {} by {}", policy.handle(), ratifier),
            ))
        })
    }

    /// Replace the active policy at `path` with `new_policy`. The old
    /// active version is moved to `history/<version>` and the new one
    /// is written at the active path with `version = old + 1` and
    /// `supersedes = "<path>@<old_version>"`.
    ///
    /// The new policy is written as already ratified iff its
    /// `ratified_by` is `Some(_)` — callers that want propose-then-
    /// ratify semantics on a supersede can leave it `None` and call
    /// `ratify` separately.
    pub fn supersede(
        &self,
        ref_name: &str,
        path: &str,
        mut new_policy: Policy,
    ) -> Result<String, PolicyError> {
        let normalized = paths::normalize(path)?;
        if new_policy.active_from.timestamp() == 0 {
            new_policy.active_from = Utc::now();
        }
        let active_path = paths::active(&self.prefix, &normalized);

        // A supersede writes two paths from one read (the old version moves to
        // history, the new one takes the active slot), so it lands as a
        // speculation — committed only if nothing moved since the read. A
        // plain `commit_speculation` would merge with the speculation winning,
        // silently reverting a concurrent ratify or signature on the old
        // version, and two concurrent supersedes would both claim `old + 1`.
        for _ in 0..MAX_CAS_RETRIES {
            let head = self.repo.head(ref_name)?;
            let old = self.load_active(ref_name, &normalized)?;

            new_policy.path = normalized.clone();
            new_policy.version = old.version + 1;
            new_policy.proposed_by = self.context.agent_id.clone();
            new_policy.proposed_at = Utc::now();
            new_policy.supersedes = Some(old.handle());

            let history_path = paths::historical(&self.prefix, &normalized, old.version);
            let old_value = serde_json::to_value(&old)?;
            let new_value = serde_json::to_value(&new_policy)?;

            let handle = self
                .repo
                .speculate(ref_name, Some(format!("Supersede {}", normalized)))?;
            self.repo.spec_set_json(handle, &history_path, &old_value)?;
            self.repo.spec_set_json(handle, &active_path, &new_value)?;
            match self.repo.commit_speculation_cas(
                handle,
                head,
                self.commit_opts(
                    IntentCategory::PolicySupersede,
                    format!("Supersede {} → {}", old.handle(), new_policy.handle()),
                ),
            ) {
                Ok(_) => return Ok(new_policy.handle()),
                Err(RepoError::WriteConflict) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Err(RepoError::WriteConflict.into())
    }

    /// Attach (or replace) a signature on the active policy at `path`.
    ///
    /// Called by the MCP `policy_sign` tool (§2c of the 0.7.5 plan) after
    /// the registered `PolicySigner` has produced the signature bytes
    /// over the canonical form. The existing active policy is loaded,
    /// `policy.signature` is overwritten, and the result is written back
    /// under `IntentCategory::PolicySign` so the commit log stays filterable.
    ///
    /// This is the only writer that may mutate `Policy::signature`
    /// post-ratification without bumping version — signatures are
    /// detached metadata over the canonical body and the canonical body
    /// excludes `signature` itself.
    pub fn set_signature(
        &self,
        ref_name: &str,
        path: &str,
        signature: PolicySignature,
    ) -> Result<(), PolicyError> {
        let normalized = paths::normalize(path)?;
        self.update_active(ref_name, &normalized, |policy| {
            policy.signature = Some(signature.clone());
            Ok((
                IntentCategory::PolicySign,
                format!("Sign policy {}", policy.handle()),
            ))
        })
    }

    // -----------------------------------------------------------------
    // Read operations
    // -----------------------------------------------------------------

    /// Fetch the active (ratified or proposed) policy at `path`, or a
    /// pinned historical version when `version` is `Some(_)`.
    pub fn get(
        &self,
        ref_name: &str,
        path: &str,
        version: Option<u64>,
    ) -> Result<Policy, PolicyError> {
        let normalized = paths::normalize(path)?;
        match version {
            None => self.load_active(ref_name, &normalized),
            Some(v) => {
                let current = self.load_active(ref_name, &normalized)?;
                if current.version == v {
                    return Ok(current);
                }
                let p = paths::historical(&self.prefix, &normalized, v);
                let value = self.repo.get_json(ref_name, &p).map_err(|e| {
                    if is_path_not_found(&e) {
                        PolicyError::NotFound(format!("{}@{}", normalized, v))
                    } else {
                        e.into()
                    }
                })?;
                Ok(serde_json::from_value(value)?)
            }
        }
    }

    /// List every policy (active versions only) whose path starts with
    /// `prefix_filter` (path form without leading slash). `None` lists
    /// all policies under the store prefix.
    pub fn list(
        &self,
        ref_name: &str,
        prefix_filter: Option<&str>,
    ) -> Result<Vec<Policy>, PolicyError> {
        self.list_scoped(ref_name, prefix_filter, None)
    }

    /// Tenant-scoped variant of [`Self::list`] (0.7.5 §3b).
    ///
    /// `tenant_filter` semantics:
    /// - `None` → no filter; every policy (globals + all tenants) is visible.
    ///   This is the back-compat path used by [`Self::list`].
    /// - `Some(tid)` → only policies with `tenant_id == Some(tid)` or
    ///   `tenant_id == None` (globals always apply) are returned.
    pub fn list_scoped(
        &self,
        ref_name: &str,
        prefix_filter: Option<&str>,
        tenant_filter: Option<&str>,
    ) -> Result<Vec<Policy>, PolicyError> {
        let leaves = match self.repo.list_paths(ref_name, &self.prefix, None) {
            Ok(v) => v,
            Err(e) if is_path_not_found(&e) => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let store_prefix_with_slash = format!("{}/", self.prefix);
        let meta_marker = format!("/{}/", paths::META_KEY);
        let history_marker = format!("/{}/", paths::HISTORY_KEY);
        let mut policy_paths: Vec<String> = Vec::new();
        for leaf in &leaves {
            let Some(rel) = leaf.strip_prefix(&store_prefix_with_slash) else {
                continue;
            };
            // Skip history entries entirely.
            if rel.contains(&history_marker) {
                continue;
            }
            // Policies are stored as JSON objects at `<policy_path>/_meta`,
            // so every leaf for the policy lives at
            // `<policy_path>/_meta/<field...>`. Extract the policy path
            // by taking everything before `/_meta/`.
            let Some(idx) = rel.find(&meta_marker) else {
                continue;
            };
            let policy_rel = &rel[..idx];
            if policy_rel.is_empty() {
                continue;
            }
            if let Some(filter) = prefix_filter {
                let filter = filter.trim_start_matches('/');
                if !policy_rel.starts_with(filter) {
                    continue;
                }
            }
            policy_paths.push(policy_rel.to_string());
        }
        policy_paths.sort();
        policy_paths.dedup();

        let mut out = Vec::with_capacity(policy_paths.len());
        for p in policy_paths {
            match self.load_active(ref_name, &p) {
                Ok(policy) => {
                    if !tenant_matches(&policy, tenant_filter) {
                        continue;
                    }
                    out.push(policy);
                }
                Err(PolicyError::NotFound(_)) => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    /// List currently-active policies: ratified AND `active_from <= now`
    /// AND not expired.
    ///
    /// A ratified policy with a future `active_from` is skipped the
    /// same way an unratified proposal is — it's scheduled but not
    /// yet live. When a signature verifier has been installed via
    /// [`Self::with_verifier`], policies whose signature fails
    /// verification — or whose signature is missing while
    /// `require_signed` is `true` — are also filtered out with the
    /// same not-currently-active semantics. No verifier → pass
    /// through (back-compat).
    pub fn active(
        &self,
        ref_name: &str,
        prefix_filter: Option<&str>,
    ) -> Result<Vec<Policy>, PolicyError> {
        self.active_scoped(ref_name, prefix_filter, None)
    }

    /// Tenant-scoped variant of [`Self::active`] (0.7.5 §3b).
    ///
    /// Applies the tenant filter *after* the signature filter so
    /// signature-rejected policies are never surfaced regardless of
    /// the tenant. `tenant_filter` semantics match [`Self::list_scoped`]:
    /// `None` is no filter; `Some(tid)` keeps policies with
    /// `tenant_id == Some(tid)` OR `tenant_id == None` (globals always
    /// apply). `policies_for_situation_scoped`, `evaluate_scoped`, and
    /// `evaluate_change_scoped` all route through this method, so they
    /// inherit the filter for free.
    pub fn active_scoped(
        &self,
        ref_name: &str,
        prefix_filter: Option<&str>,
        tenant_filter: Option<&str>,
    ) -> Result<Vec<Policy>, PolicyError> {
        let now = Utc::now();
        Ok(self
            .list_scoped(ref_name, prefix_filter, tenant_filter)?
            .into_iter()
            .filter(|p| p.is_currently_active(now))
            .filter(|p| self.signature_passes(p))
            .collect())
    }

    /// Decision tree for the verifier hook. See [`Self::active`] for
    /// semantics. Split out so `evaluate` / `evaluate_change` inherit
    /// the exact same filter via their call to `active()` /
    /// `policies_for_situation`.
    fn signature_passes(&self, policy: &Policy) -> bool {
        let Some(verifier) = self.verifier.as_ref() else {
            // No verifier registered → pass-through.
            return true;
        };
        match policy.signature.as_ref() {
            None => !self.require_signed,
            Some(_) => verifier.verify_policy(policy).is_ok(),
        }
    }

    /// Walk the supersedes chain. Returned oldest-first (version 1 →
    /// current).
    pub fn history(&self, ref_name: &str, path: &str) -> Result<Vec<Policy>, PolicyError> {
        let normalized = paths::normalize(path)?;
        let current = self.load_active(ref_name, &normalized)?;
        let mut versions = vec![current.clone()];
        let mut v = current.version;
        while v > 1 {
            v -= 1;
            let hp = paths::historical(&self.prefix, &normalized, v);
            let value = self.repo.get_json(ref_name, &hp).map_err(|e| {
                if is_path_not_found(&e) {
                    PolicyError::NotFound(format!("{}@{}", normalized, v))
                } else {
                    PolicyError::from(e)
                }
            })?;
            let policy: Policy = serde_json::from_value(value)?;
            versions.push(policy);
        }
        versions.reverse();
        Ok(versions)
    }

    /// Every ratified policy whose `situation_selector` matches `situation`.
    pub fn policies_for_situation(
        &self,
        ref_name: &str,
        situation: &Situation,
    ) -> Result<Vec<Policy>, PolicyError> {
        self.policies_for_situation_scoped(ref_name, situation, None)
    }

    /// Tenant-scoped variant of [`Self::policies_for_situation`]
    /// (0.7.5 §3b). Delegates to [`Self::active_scoped`] so the tenant
    /// filter is inherited.
    pub fn policies_for_situation_scoped(
        &self,
        ref_name: &str,
        situation: &Situation,
        tenant_filter: Option<&str>,
    ) -> Result<Vec<Policy>, PolicyError> {
        Ok(self
            .active_scoped(ref_name, None, tenant_filter)?
            .into_iter()
            .filter(|p| p.situation_selector.matches(situation))
            .collect())
    }

    // -----------------------------------------------------------------
    // Evaluation
    // -----------------------------------------------------------------

    /// Authorization evaluation — POLICY_V1.md §5.
    pub fn evaluate(
        &self,
        ref_name: &str,
        situation: &Situation,
        action: &str,
        agent_id: &str,
    ) -> Result<Decision, PolicyError> {
        self.evaluate_scoped(ref_name, situation, action, agent_id, None)
    }

    /// Tenant-scoped variant of [`Self::evaluate`] (0.7.5 §3b). Routes
    /// through [`Self::policies_for_situation_scoped`] so only policies
    /// with `tenant_id == Some(tid)` or `tenant_id == None` contribute
    /// to the decision.
    ///
    /// External-evaluator dispatch (0.7.5 §4a): matched policies carrying
    /// an `external_evaluator` whose kind is registered in the store's
    /// registry are routed to the external runner; their decisions are
    /// combined with the local evaluator's verdict under the existing
    /// `deny > require_approval > allow` precedence. Policies whose
    /// external kind is not registered are skipped.
    pub fn evaluate_scoped(
        &self,
        ref_name: &str,
        situation: &Situation,
        action: &str,
        agent_id: &str,
        tenant_filter: Option<&str>,
    ) -> Result<Decision, PolicyError> {
        evaluation(evaluation_span!("asg.policy.evaluate"), || {
            let matched = self.policies_for_situation_scoped(ref_name, situation, tenant_filter)?;
            let (locals, externals) = self.partition_for_dispatch(&matched);

            let external_decisions = self.run_externals(&externals, situation, action, agent_id);
            let local_decision = evaluator::evaluate_matched(&locals, action, agent_id);

            Ok(combine_decisions(external_decisions, local_decision))
        })
    }

    /// Change-proposal evaluation — POLICY_V1.md §22.2.
    pub fn evaluate_change(
        &self,
        ref_name: &str,
        proposal: &ChangeProposal,
    ) -> Result<Decision, PolicyError> {
        self.evaluate_change_scoped(ref_name, proposal, None)
    }

    /// Tenant-scoped variant of [`Self::evaluate_change`] (0.7.5 §3b).
    /// Routes through [`Self::active_scoped`].
    ///
    /// External-evaluator dispatch (0.7.5 §4a): matched policies carrying
    /// an `external_evaluator` whose kind is registered in the store's
    /// registry are routed to the external runner for *their* portion of
    /// the decision; their decisions are combined with the local
    /// change-evaluator's verdict under `deny > require_approval > allow`
    /// precedence. Policies whose external kind is not registered are
    /// skipped. External runners see `proposal.action` / `proposal.agent_id`
    /// and an empty [`Situation`] — the change-proposal flow does not
    /// carry a situation context of its own.
    pub fn evaluate_change_scoped(
        &self,
        ref_name: &str,
        proposal: &ChangeProposal,
        tenant_filter: Option<&str>,
    ) -> Result<Decision, PolicyError> {
        evaluation(evaluation_span!("asg.policy.evaluate_change"), || {
            let actives = self.active_scoped(ref_name, None, tenant_filter)?;
            let (locals, externals) = self.partition_for_dispatch(&actives);

            // External runners don't consume `ChangeProposal` (that's a
            // policy-crate-specific concept). Route them through
            // `evaluate(action, agent_id)` against an empty situation; this
            // mirrors what a Rego / Cedar runner would see in §4b.
            let empty_situation = Situation::new();
            let external_decisions = self.run_externals(
                &externals,
                &empty_situation,
                &proposal.action,
                &proposal.agent_id,
            );
            let local_decision = evaluator::evaluate_change(&locals, proposal);

            Ok(combine_decisions(external_decisions, local_decision))
        })
    }

    // -----------------------------------------------------------------
    // Authorization (DESIGN.md Plan F t-004)
    // -----------------------------------------------------------------

    /// The commit `ref_name` is at: what [`Self::list_at`] reads, and what
    /// a cache of the policies is keyed by.
    pub fn head(&self, ref_name: &str) -> Result<ObjectId, PolicyError> {
        Ok(self.repo.head(ref_name)?)
    }

    /// Every policy at `commit`, ratified or not, whatever its tenant, as
    /// [`Self::list`] lists them on a ref. Read at one commit, so the list
    /// matches the commit exactly.
    pub fn list_at(&self, commit: &ObjectId) -> Result<Vec<Policy>, PolicyError> {
        self.list_scoped(&commit.to_string(), None, None)
    }

    /// Evaluate `action` in `situation` for `caller`, an authorization
    /// decision (Plan F t-004): [`Self::evaluate_scoped`] over the policies
    /// on `ref_name`, except that
    /// - external engines get the caller's whole context (its principal,
    ///   groups and attributes), through
    ///   [`ExternalEvaluator::evaluate_as`](crate::ExternalEvaluator::evaluate_as);
    /// - an external engine that fails denies, instead of having its policy
    ///   skipped.
    pub fn evaluate_as(
        &self,
        ref_name: &str,
        situation: &Situation,
        action: &str,
        caller: &CallContext,
        tenant_filter: Option<&str>,
    ) -> Result<Decision, PolicyError> {
        let policies = self.list_at(&self.head(ref_name)?)?;
        Ok(self.evaluate_policies_as(&policies, situation, action, caller, tenant_filter))
    }

    /// [`Self::evaluate_as`] over `policies` already read (from
    /// [`Self::list_at`]), so a caller can keep them between evaluations.
    /// Which of them apply is decided here, as [`Self::active_scoped`] and
    /// [`Self::policies_for_situation_scoped`] decide: ratified, active now,
    /// signed if the store requires it, of the tenant, and matching the
    /// situation.
    pub fn evaluate_policies_as(
        &self,
        policies: &[Policy],
        situation: &Situation,
        action: &str,
        caller: &CallContext,
        tenant_filter: Option<&str>,
    ) -> Decision {
        let decided = evaluation(evaluation_span!("asg.policy.authorize"), || {
            let now = Utc::now();
            let matched: Vec<Policy> = policies
                .iter()
                .filter(|p| tenant_matches(p, tenant_filter))
                .filter(|p| p.is_currently_active(now))
                .filter(|p| self.signature_passes(p))
                .filter(|p| p.situation_selector.matches(situation))
                .cloned()
                .collect();
            let (locals, externals) = self.partition_for_dispatch(&matched);
            let external_decisions =
                self.run_externals_for(&externals, situation, action, Caller::Authorizing(caller));
            let local_decision = evaluator::evaluate_matched(&locals, action, &caller.agent_id);
            Ok(combine_decisions(external_decisions, local_decision))
        });
        decided.unwrap_or(Decision::NoPolicyMatch)
    }

    // -----------------------------------------------------------------
    // External-evaluator dispatch helpers (0.7.5 §4a)
    // -----------------------------------------------------------------

    /// Split `policies` into `(local, external)` by inspecting each
    /// policy's `external_evaluator` field against the registered
    /// runner kinds.
    ///
    /// - Policies with `external_evaluator == None` go into `local` —
    ///   they are evaluated by the local evaluator.
    /// - Policies with `external_evaluator == Some(ref_)` where
    ///   `ref_.kind()` is present in the registry go into `external`.
    /// - Policies with an external ref whose kind is NOT registered
    ///   are dropped (skipped; treated as not-matching).
    /// - If no registry is installed, every policy falls through the
    ///   local path regardless of the `external_evaluator` field.
    fn partition_for_dispatch<'a>(
        &self,
        policies: &'a [Policy],
    ) -> (Vec<&'a Policy>, Vec<&'a Policy>) {
        let Some(registry) = self.external_evaluators.as_ref() else {
            // No registry → everything is local regardless of field.
            return (policies.iter().collect(), Vec::new());
        };
        let mut locals = Vec::with_capacity(policies.len());
        let mut externals = Vec::new();
        for p in policies {
            match p.external_evaluator.as_ref() {
                None => locals.push(p),
                Some(ref_) => {
                    if registry.get(external_kind(ref_)).is_some() {
                        externals.push(p);
                    }
                    // else: unregistered kind → skip
                }
            }
        }
        (locals, externals)
    }

    /// Invoke each external policy's runner and collect the decisions.
    /// A policy whose runner errors is treated like an unregistered kind
    /// (skipped), preserving the POLICY_V1.md §11 soft-model guarantee that
    /// a misbehaving runner never crashes evaluation; the error is logged
    /// and counted in `asg.policy.evaluator.errors`.
    fn run_externals(
        &self,
        policies: &[&Policy],
        situation: &Situation,
        action: &str,
        agent_id: &str,
    ) -> Vec<Decision> {
        self.run_externals_for(policies, situation, action, Caller::Agent(agent_id))
    }

    /// [`Self::run_externals`] for `caller`. For [`Caller::Authorizing`], a
    /// runner gets the whole context ([`ExternalEvaluator::evaluate_as`]),
    /// and one that fails denies, rather than having its policy skipped: a
    /// policy that can't be evaluated may be the one that forbids.
    ///
    /// [`ExternalEvaluator::evaluate_as`]: crate::ExternalEvaluator::evaluate_as
    fn run_externals_for(
        &self,
        policies: &[&Policy],
        situation: &Situation,
        action: &str,
        caller: Caller<'_>,
    ) -> Vec<Decision> {
        let Some(registry) = self.external_evaluators.as_ref() else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(policies.len());
        for p in policies {
            let Some(ref_) = p.external_evaluator.as_ref() else {
                continue;
            };
            let Some(runner) = registry.get(external_kind(ref_)) else {
                continue;
            };
            let source = external_source(ref_);
            let kind = runner.kind();
            let span = evaluation_span!("asg.policy.external", asg.policy.evaluator = kind);
            let _entered = span.enter();
            let decided = match caller {
                Caller::Agent(agent_id) => runner.evaluate(source, situation, action, agent_id),
                Caller::Authorizing(ctx) => runner.evaluate_as(source, situation, action, ctx),
            };
            match decided {
                Ok(d) => {
                    span.record("asg.policy.decision", d.kind());
                    out.push(d);
                }
                // Skip this policy. The error's message isn't recorded: an
                // evaluator's output can echo its input.
                Err(e) => {
                    span.record("error.type", e.code());
                    span.record("otel.status_code", "error");
                    describe_metrics();
                    metrics::counter!(
                        "asg.policy.evaluator.errors",
                        "asg.policy.evaluator" => kind,
                        "error.type" => e.code()
                    )
                    .increment(1);
                    if let Caller::Authorizing(_) = caller {
                        tracing::warn!(
                            asg.policy.evaluator = kind,
                            asg.policy.id = %p.handle(),
                            error.type = e.code(),
                            "an external policy evaluator failed, so its policy denies"
                        );
                        out.push(Decision::Deny {
                            matched_policy: p.handle(),
                            reason: format!("its {kind} evaluator failed ({})", e.code()),
                        });
                        continue;
                    }
                    tracing::warn!(
                        asg.policy.evaluator = kind,
                        asg.policy.id = %p.handle(),
                        error.type = e.code(),
                        "an external policy evaluator failed, so its policy was skipped"
                    );
                }
            }
        }
        out
    }

    // -----------------------------------------------------------------
    // Internals
    // -----------------------------------------------------------------

    fn exists(&self, ref_name: &str, normalized: &str) -> Result<bool, PolicyError> {
        match self.load_active(ref_name, normalized) {
            Ok(_) => Ok(true),
            Err(PolicyError::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Read-modify-write the active policy at `normalized` without losing a
    /// concurrent update: snapshot the head, read, apply `change` (which
    /// returns the commit's intent and description), and land it with
    /// `set_json_cas` against that head, re-reading on conflict. A plain
    /// `set_json` wrote back the value read earlier, so a concurrent ratify
    /// and sign reverted one another while both returned Ok.
    fn update_active<F>(
        &self,
        ref_name: &str,
        normalized: &str,
        mut change: F,
    ) -> Result<(), PolicyError>
    where
        F: FnMut(&mut Policy) -> Result<(IntentCategory, String), PolicyError>,
    {
        let active_path = paths::active(&self.prefix, normalized);
        for _ in 0..MAX_CAS_RETRIES {
            let head = self.repo.head(ref_name)?;
            let mut policy = self.load_active(ref_name, normalized)?;
            let (category, description) = change(&mut policy)?;
            let value = serde_json::to_value(&policy)?;
            match self.repo.set_json_cas(
                ref_name,
                head,
                &active_path,
                &value,
                self.commit_opts(category, description),
            ) {
                Ok(_) => return Ok(()),
                Err(RepoError::WriteConflict) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Err(RepoError::WriteConflict.into())
    }

    fn load_active(&self, ref_name: &str, normalized: &str) -> Result<Policy, PolicyError> {
        let path = paths::active(&self.prefix, normalized);
        let value = self.repo.get_json(ref_name, &path).map_err(|e| {
            if is_path_not_found(&e) {
                PolicyError::NotFound(normalized.to_string())
            } else {
                PolicyError::from(e)
            }
        })?;
        Ok(serde_json::from_value(value)?)
    }

    fn commit_opts(
        &self,
        category: IntentCategory,
        description: impl Into<String>,
    ) -> CommitOptions {
        self.context.commit_options(category, description)
    }
}

/// Who an external engine is asked about.
#[derive(Clone, Copy)]
enum Caller<'a> {
    /// An agent id alone, for an advisory evaluation: an engine that fails
    /// has its policy skipped.
    Agent(&'a str),
    /// A verified caller, for an authorization: an engine that fails denies.
    Authorizing(&'a CallContext),
}

fn is_path_not_found(e: &agentstategraph::RepoError) -> bool {
    matches!(e, agentstategraph::RepoError::Tree(_))
}

/// Kind tag for an [`ExternalEvaluatorRef`] — matches the runner's
/// `ExternalEvaluator::kind()` return for lookup in the registry.
fn external_kind(ref_: &ExternalEvaluatorRef) -> &'static str {
    match ref_ {
        ExternalEvaluatorRef::Rego { .. } => "rego",
        ExternalEvaluatorRef::Cedar { .. } => "cedar",
        ExternalEvaluatorRef::Wasm { .. } => "wasm",
    }
}

/// Extract the `source` field out of an [`ExternalEvaluatorRef`].
fn external_source(ref_: &ExternalEvaluatorRef) -> &crate::types::EvaluatorSource {
    match ref_ {
        ExternalEvaluatorRef::Rego { source }
        | ExternalEvaluatorRef::Cedar { source }
        | ExternalEvaluatorRef::Wasm { source } => source,
    }
}

/// Combine decisions from external runners with the local evaluator's
/// verdict under the existing `deny > require_approval > allow`
/// precedence (POLICY_V1.md §5).
///
/// External policies' decisions are considered *before* the local
/// decision at each precedence band so a deny from an external policy
/// beats an allow from the local path (and vice versa — a local deny
/// also beats an external allow). Within external decisions, first-win
/// at each band is enough because the final precedence ladder
/// (deny → approval → allow) is applied across the full set.
fn combine_decisions(externals: Vec<Decision>, local: Decision) -> Decision {
    let all: Vec<Decision> = externals
        .into_iter()
        .chain(std::iter::once(local))
        .collect();

    // Pass 1: any Deny wins.
    for d in &all {
        if matches!(d, Decision::Deny { .. }) {
            return d.clone();
        }
    }
    // Pass 2: any RequireApproval wins over Allow / NoPolicyMatch.
    for d in &all {
        if matches!(d, Decision::RequireApproval { .. }) {
            return d.clone();
        }
    }
    // Pass 3: any Allow wins over NoPolicyMatch.
    for d in &all {
        if matches!(d, Decision::Allow { .. }) {
            return d.clone();
        }
    }
    Decision::NoPolicyMatch
}

/// Tenant-scope predicate shared by every `_scoped` read path (0.7.5 §3b).
///
/// - `tenant_filter == None` → unconditional pass (back-compat).
/// - `tenant_filter == Some(tid)` → keep policies with
///   `tenant_id == None` (globals always apply) OR
///   `tenant_id == Some(tid)`. Policies scoped to a different tenant
///   are filtered out the same way an unratified proposal is.
fn tenant_matches(policy: &Policy, tenant_filter: Option<&str>) -> bool {
    match tenant_filter {
        None => true,
        Some(tid) => match policy.tenant_id.as_deref() {
            None => true,
            Some(p_tid) => p_tid == tid,
        },
    }
}
