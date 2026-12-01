//! `PolicyAuthorizer`: an [`Authorizer`] that judges each scoped call by
//! the policy store's policies (DESIGN.md Plan F t-004).
//!
//! A host serving many callers guards its repository with one, so every
//! [`ScopedRepo`](agentstategraph::ScopedRepo) operation is allowed or
//! refused by the ratified policies on one ref of the store:
//!
//! ```ignore
//! let policies = PolicyStore::new(Arc::clone(&plain), "/policies", "host")
//!     .with_external_evaluators(Arc::new(registry_with_cedar));
//! let guarded = Repository::from_shared(storage)
//!     .guarded(Arc::new(PolicyAuthorizer::new(policies, "main")));
//! let scoped = guarded.scoped(ctx.with_groups(["team-a"]))?;
//! ```
//!
//! # What a policy sees
//!
//! Each call is evaluated as [`PolicyStore::evaluate_as`] evaluates it:
//! - the **action** is the scoped operation's [`Action`] name: `read`,
//!   `write`, `speculate`, `branch`, `merge`, `delete_ref`, `epoch`,
//!   `taint`, `reminder`, `session`, `admin` or `read_across`;
//! - the **situation** has `namespace`, and `ref`, `path` and `id` when the
//!   operation names them (see [`PolicyAuthorizer::situation`]);
//! - an external engine (Cedar, through
//!   [`ExternalEvaluator::evaluate_as`](crate::ExternalEvaluator::evaluate_as))
//!   gets the caller: its agent, principal, groups and attributes.
//!
//! # Decisions
//!
//! - **Allow** allows. Its preconditions are the agent's to check; they
//!   don't change the decision.
//! - **Deny** refuses, with the policy and its reason.
//! - **RequireApproval** refuses, naming the approvers: an authorizer can't
//!   wait for an approval.
//! - **No policy matching** refuses, unless
//!   [`PolicyAuthorizer::allow_when_no_policy_matches`] is set.
//! - **The policies can't be read** (the ref is missing, a policy doesn't
//!   parse): refuses. So does an external engine that fails, for its
//!   policy.
//!
//! # Keeping the policies
//!
//! The policies are read once per commit of the ref, and kept until the
//! ref moves, so a check costs one ref lookup and the evaluation. Which of
//! them are active (ratified, in their time window, signed if the store
//! requires it) is decided at each check.
//!
//! The policies are the store's on the ref the authorizer is given, so they
//! govern every namespace: a policy names the namespaces it's about in its
//! situation selector, or in Cedar. A scoped handle can't change anything
//! under `/policies` (see [`agentstategraph::POLICIES_PATH`]), so a caller
//! can't rewrite the policies it's judged by. They change through the
//! store, run by the host on a plain repository.

use std::sync::{Arc, Mutex};

use agentstategraph::{Action, Authorizer, CallContext, Target};
use agentstategraph_core::ObjectId;

use crate::selector::Situation;
use crate::store::PolicyStore;
use crate::types::{Decision, Policy};

/// An [`Authorizer`] backed by a [`PolicyStore`]. See the
/// [module docs](self).
pub struct PolicyAuthorizer {
    store: PolicyStore,
    ref_name: String,
    tenant: Option<String>,
    allow_unmatched: bool,
    /// The policies at the ref's last-seen commit.
    kept: Mutex<Option<(ObjectId, Arc<Vec<Policy>>)>>,
}

impl PolicyAuthorizer {
    /// Judge calls by the policies on `ref_name` of `store`'s repository.
    /// Register the store's external evaluators (Cedar, Rego, WASM) on it
    /// first.
    pub fn new(store: PolicyStore, ref_name: impl Into<String>) -> Self {
        Self {
            store,
            ref_name: ref_name.into(),
            tenant: None,
            allow_unmatched: false,
            kept: Mutex::new(None),
        }
    }

    /// Use only the policies of `tenant`, and the global ones (those with
    /// no tenant), as [`PolicyStore::evaluate_scoped`]'s filter does.
    pub fn with_tenant(mut self, tenant: impl Into<String>) -> Self {
        self.tenant = Some(tenant.into());
        self
    }

    /// Allow a call no policy decides, instead of refusing it.
    pub fn allow_when_no_policy_matches(mut self) -> Self {
        self.allow_unmatched = true;
        self
    }

    /// The situation a call on `target` is evaluated in: `namespace`, and
    /// `ref`, `path` and `id` where the target has them.
    pub fn situation(target: &Target) -> Situation {
        let mut situation = Situation::new().with("namespace", target.namespace.as_str());
        for (key, value) in [
            ("ref", &target.ref_name),
            ("path", &target.path),
            ("id", &target.id),
        ] {
            if let Some(value) = value {
                situation = situation.with(key, value.as_str());
            }
        }
        situation
    }

    /// The policies at the ref's current commit, read again only when the
    /// ref has moved.
    fn policies(&self) -> Result<Arc<Vec<Policy>>, crate::PolicyError> {
        let head = self.store.head(&self.ref_name)?;
        let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, policies)) = kept.as_ref()
            && *at == head
        {
            return Ok(Arc::clone(policies));
        }
        let policies = Arc::new(self.store.list_at(&head)?);
        *kept = Some((head, Arc::clone(&policies)));
        Ok(policies)
    }
}

impl Authorizer for PolicyAuthorizer {
    fn check(
        &self,
        ctx: &CallContext,
        action: Action,
        target: &Target,
    ) -> agentstategraph::Decision {
        let policies = match self.policies() {
            Ok(policies) => policies,
            Err(e) => {
                return agentstategraph::Decision::Deny(format!(
                    "the policies on '{}' couldn't be read: {e}",
                    self.ref_name
                ));
            }
        };
        let decision = self.store.evaluate_policies_as(
            &policies,
            &Self::situation(target),
            action.as_str(),
            ctx,
            self.tenant.as_deref(),
        );
        match decision {
            Decision::Allow { .. } => agentstategraph::Decision::Allow,
            Decision::Deny {
                matched_policy,
                reason,
            } => agentstategraph::Decision::Deny(format!("{reason} ({matched_policy})")),
            Decision::RequireApproval {
                matched_policy,
                approvers,
                ..
            } => agentstategraph::Decision::Deny(format!(
                "{action} needs approval from {} ({matched_policy})",
                approvers.join(", ")
            )),
            Decision::NoPolicyMatch if self.allow_unmatched => agentstategraph::Decision::Allow,
            Decision::NoPolicyMatch => {
                agentstategraph::Decision::Deny(format!("no policy allows {action}"))
            }
        }
    }
}
