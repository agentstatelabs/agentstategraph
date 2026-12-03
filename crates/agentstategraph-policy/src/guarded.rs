//! Guarded repositories from JSON options, for the C ABI and the language
//! bindings (DESIGN.md Plan F, "checked handles in the bindings").
//!
//! A repository's `scoped` handles allow every operation. A binding host
//! that wants its callers checked opens a [`Guarded`] from JSON options and
//! gets its handles from that, as a Rust host gets them from a
//! [`GuardedRepository`]:
//!
//! ```json
//! {"authorizer": "own_namespace"}
//! {"authorizer": "policy", "policy_ref": "main", "audit": true}
//! ```
//!
//! # Options
//!
//! - `authorizer` (required):
//!   - `own_namespace`: [`OwnNamespaceOnly`]. Everything a handle does is
//!     allowed, except reading another namespace's commits by id or prefix
//!     (`read_across`), which reads as not found. What the HTTP server does
//!     for keys bound to a namespace.
//!   - `policy`: a [`PolicyAuthorizer`] over the store's ratified policies,
//!     with in-process Cedar when the binding registers it (every shipped
//!     binding does). A call no policy decides is refused. Whatever the
//!     policies say, a handle can't delete the ref they're read from or
//!     create a branch by its name (see [What it shares](#what-it-shares)).
//! - For `policy` only:
//!   - `policy_ref`: the ref the policies are read from. Default `main`.
//!   - `policy_prefix`: where they are under it: `/policies` (the default)
//!     or a path inside it, which no handle can write to.
//!   - `tenant`: judge only by that tenant's policies and the global ones
//!     ([`PolicyAuthorizer::with_tenant`]).
//!   - `allow_unmatched`: allow a call no policy decides
//!     ([`PolicyAuthorizer::allow_when_no_policy_matches`]). Default false.
//! - Audit, off by default:
//!   - `audit`: record every decision and outcome in a bounded buffer
//!     ([`MemoryAuditSink::bounded`]), taken with [`Guarded::audit_drain`].
//!   - `audit_capacity`: how many events the buffer holds before allowed
//!     operations wait for a drain. Default [`DEFAULT_AUDIT_CAPACITY`].
//!   - `audit_mode`: `required` (the default: an allowed operation whose
//!     event has no room doesn't run, and fails with `audit_failed`) or
//!     `best_effort` (it runs, and the event is counted as dropped).
//!
//! An unknown option, or one that doesn't go with the others, is refused, so
//! a misspelt option can't leave a host's handles less checked than it
//! meant.
//!
//! # What it shares
//!
//! A guarded repository works on the binding's storage. Its speculations
//! are its own handles': a speculation made through a plain handle, whose
//! writes weren't checked, can't be committed through a checked one. A
//! handle keeps working after the guarded repository is dropped, but its
//! audit events can then no longer be drained.
//!
//! Under `policy`, the policies are read from the repository's own
//! namespace at `policy_ref`, where a handle with no `namespace` works. A
//! handle can't change them through a commit: writes under `/policies` are
//! refused, and so is a merge or other ref move that changes them. Creating
//! a ref changes no existing one, though, so a deleted policy ref could be
//! re-created from an older commit, rewinding the policies. So in that
//! namespace a handle's `DeleteRef` and `Branch` on `policy_ref` are
//! refused before the policies are asked. Each guarded repository guards
//! its own `policy_ref` only: plain handles over the same storage, and a
//! second guarded repository's handles, do what they're allowed to.

use std::sync::Arc;

use agentstategraph::{
    Action, AuditSink, Authorizer, CallContext, Decision, GuardedRepository, MemoryAuditSink,
    OwnNamespaceOnly, POLICIES_PATH, RepoError, Repository, ScopedRepo, Target,
};
use agentstategraph_core::Namespace;
use serde_json::{Map, Value};

use crate::authorizer::PolicyAuthorizer;
use crate::external::ExternalEvaluatorRegistry;
use crate::store::PolicyStore;

/// How many audit events a guarded repository holds by default before its
/// allowed operations wait for [`Guarded::audit_drain`].
pub const DEFAULT_AUDIT_CAPACITY: usize = 10_000;

/// The agent a guarded repository's policy store reads as. It never writes.
const GUARD_AGENT: &str = "agentstategraph-guard";

/// Every option [`Guarded::from_json`] takes.
const OPTIONS: &[&str] = &[
    "authorizer",
    "policy_ref",
    "policy_prefix",
    "tenant",
    "allow_unmatched",
    "audit",
    "audit_capacity",
    "audit_mode",
];

/// The options that go only with `"authorizer": "policy"`.
const POLICY_OPTIONS: &[&str] = &["policy_ref", "policy_prefix", "tenant", "allow_unmatched"];

/// A guarded repository a binding host opened from JSON options. See the
/// [module docs](self).
pub struct Guarded {
    repo: GuardedRepository,
    audit: Option<Arc<MemoryAuditSink>>,
    authorizer: &'static str,
}

impl std::fmt::Debug for Guarded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Guarded")
            .field("authorizer", &self.authorizer)
            .field("audit", &self.audit.is_some())
            .finish_non_exhaustive()
    }
}

fn bad(message: impl Into<String>) -> RepoError {
    RepoError::InvalidOperation(message.into())
}

/// The options, checked: an object of known keys.
fn checked_options(options: &Value) -> Result<&Map<String, Value>, RepoError> {
    let Value::Object(map) = options else {
        return Err(bad(
            "the guard options must be a JSON object with an \"authorizer\"",
        ));
    };
    if let Some(unknown) = map.keys().find(|k| !OPTIONS.contains(&k.as_str())) {
        return Err(bad(format!(
            "unknown guard option: {unknown} (the options are {})",
            OPTIONS.join(", ")
        )));
    }
    Ok(map)
}

fn string<'a>(map: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, RepoError> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::String(s)) if !s.is_empty() => Ok(Some(s)),
        Some(_) => Err(bad(format!(
            "the guard option {key} must be a non-empty string"
        ))),
    }
}

fn boolean(map: &Map<String, Value>, key: &str) -> Result<bool, RepoError> {
    match map.get(key) {
        None => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(bad(format!("the guard option {key} must be true or false"))),
    }
}

/// Whether `prefix` is [`POLICIES_PATH`] or a path inside it.
fn inside_policies(prefix: &str) -> bool {
    let trimmed = prefix.trim_end_matches('/');
    trimmed == POLICIES_PATH
        || trimmed
            .strip_prefix(POLICIES_PATH)
            .is_some_and(|rest| rest.starts_with('/'))
}

impl Guarded {
    /// A guarded repository over `repo`'s storage, as `options` describe
    /// (see the [module docs](self)). `evaluators` are registered on the
    /// policy store a `policy` authorizer reads: pass one with Cedar for
    /// stored Cedar policies to run, since a policy whose engine isn't
    /// registered is skipped as not matching.
    pub fn from_json(
        repo: &Arc<Repository>,
        options: &Value,
        evaluators: Option<Arc<ExternalEvaluatorRegistry>>,
    ) -> Result<Self, RepoError> {
        let map = checked_options(options)?;
        let (authorizer, kind): (Arc<dyn Authorizer>, &'static str) =
            match string(map, "authorizer")? {
                Some("own_namespace") => {
                    if let Some(key) = POLICY_OPTIONS.iter().find(|k| map.contains_key(**k)) {
                        return Err(bad(format!(
                            "the guard option {key} goes only with \"authorizer\": \"policy\""
                        )));
                    }
                    (Arc::new(OwnNamespaceOnly), "own_namespace")
                }
                Some("policy") => (
                    Arc::new(Self::policy_authorizer(repo, map, evaluators)?),
                    "policy",
                ),
                Some(other) => {
                    return Err(bad(format!(
                        "unknown authorizer: {other} (use own_namespace or policy)"
                    )));
                }
                None => {
                    return Err(bad(
                        "the guard options need an \"authorizer\": own_namespace or policy",
                    ));
                }
            };

        // A fork has speculations of its own, so a plain handle's (whose
        // writes weren't checked) can't be committed through a checked one.
        let mut guarded = repo
            .fork_namespace(repo.namespace().clone())
            .guarded(authorizer);
        let audit = if boolean(map, "audit")? {
            let capacity = match map.get("audit_capacity") {
                None => DEFAULT_AUDIT_CAPACITY,
                Some(value) => value
                    .as_u64()
                    .filter(|n| *n > 0)
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| {
                        bad("the guard option audit_capacity must be a positive integer")
                    })?,
            };
            let sink = Arc::new(MemoryAuditSink::bounded(capacity));
            guarded = guarded.with_audit_sink(Arc::clone(&sink) as Arc<dyn AuditSink>);
            match string(map, "audit_mode")? {
                None | Some("required") => {}
                Some("best_effort") => guarded = guarded.with_best_effort_audit(),
                Some(other) => {
                    return Err(bad(format!(
                        "unknown audit_mode: {other} (use required or best_effort)"
                    )));
                }
            }
            Some(sink)
        } else {
            if let Some(key) = ["audit_capacity", "audit_mode"]
                .iter()
                .find(|k| map.contains_key(**k))
            {
                return Err(bad(format!(
                    "the guard option {key} goes only with \"audit\": true"
                )));
            }
            None
        };
        Ok(Self {
            repo: guarded,
            audit,
            authorizer: kind,
        })
    }

    /// The authorizer `"policy"` options describe: the policies, behind a
    /// guard on the ref they're read from.
    fn policy_authorizer(
        repo: &Arc<Repository>,
        map: &Map<String, Value>,
        evaluators: Option<Arc<ExternalEvaluatorRegistry>>,
    ) -> Result<PolicyRefGuard, RepoError> {
        let prefix = string(map, "policy_prefix")?.unwrap_or(POLICIES_PATH);
        if !inside_policies(prefix) {
            return Err(bad(format!(
                "the guard option policy_prefix must be {POLICIES_PATH} or a path inside it, \
                 which no handle can write to; not {prefix}"
            )));
        }
        let mut store = PolicyStore::new(Arc::clone(repo), prefix, GUARD_AGENT);
        if let Some(evaluators) = evaluators {
            store = store.with_external_evaluators(evaluators);
        }
        let policy_ref = string(map, "policy_ref")?.unwrap_or("main");
        let mut authorizer = PolicyAuthorizer::new(store, policy_ref);
        if let Some(tenant) = string(map, "tenant")? {
            authorizer = authorizer.with_tenant(tenant);
        }
        if boolean(map, "allow_unmatched")? {
            authorizer = authorizer.allow_when_no_policy_matches();
        }
        Ok(PolicyRefGuard {
            policies: authorizer,
            namespace: repo.namespace().clone(),
            policy_ref: policy_ref.to_string(),
        })
    }

    /// A checked handle for `context`, as [`GuardedRepository::scoped`].
    pub fn scoped(&self, context: CallContext) -> Result<ScopedRepo, RepoError> {
        self.repo.scoped(context)
    }

    /// [`Self::scoped`], for a JSON context
    /// ([`agentstategraph::ops::context_from_json`]).
    pub fn scoped_json(&self, context: &Value) -> Result<ScopedRepo, RepoError> {
        self.scoped(agentstategraph::ops::context_from_json(context)?)
    }

    /// The audit events recorded since the last drain, taken:
    /// `{"events": [...], "dropped": n}`, as
    /// [`agentstategraph::ops::audit_drain_json`] shows them. Refused when
    /// the options didn't ask for audit.
    pub fn audit_drain(&self) -> Result<Value, RepoError> {
        match &self.audit {
            Some(sink) => Ok(agentstategraph::ops::audit_drain_json(sink)),
            None => Err(bad(
                "this guarded repository records no audit: open it with \"audit\": true",
            )),
        }
    }

    /// Whether its handles record audit events.
    pub fn records_audit(&self) -> bool {
        self.audit.is_some()
    }

    /// The authorizer its options named: `own_namespace` or `policy`.
    pub fn authorizer(&self) -> &'static str {
        self.authorizer
    }

    /// The guarded repository itself.
    pub fn repository(&self) -> &GuardedRepository {
        &self.repo
    }
}

/// A `policy` guarded repository's authorizer: refuses a handle's
/// [`Action::DeleteRef`] and [`Action::Branch`] on the ref the policies are
/// read from, in the namespace they're read from, and leaves every other
/// call to the policies. A handle's commits can't change the policies, but
/// creating a ref changes no existing one, so a deleted policy ref could
/// otherwise be re-created from an older commit, and the policies with it.
struct PolicyRefGuard {
    policies: PolicyAuthorizer,
    namespace: Namespace,
    policy_ref: String,
}

impl PolicyRefGuard {
    /// Whether `action` on `target` would delete or create the policy ref.
    fn moves_the_policy_ref(&self, action: Action, target: &Target) -> bool {
        matches!(action, Action::DeleteRef | Action::Branch)
            && target.namespace == self.namespace
            && target.ref_name.as_deref() == Some(self.policy_ref.as_str())
    }
}

impl Authorizer for PolicyRefGuard {
    fn check(&self, ctx: &CallContext, action: Action, target: &Target) -> Decision {
        if self.moves_the_policy_ref(action, target) {
            return Decision::Deny(format!(
                "'{}' holds the policies this handle is judged by: a handle can't \
                 delete it or create a branch by its name",
                self.policy_ref
            ));
        }
        self.policies.check(ctx, action, target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_policy_prefix_stays_where_handles_cant_write() {
        assert!(inside_policies("/policies"));
        assert!(inside_policies("/policies/"));
        assert!(inside_policies("/policies/team-a"));
        assert!(!inside_policies("/policiesx"));
        assert!(!inside_policies("/rules"));
        assert!(!inside_policies("/"));
    }
}
