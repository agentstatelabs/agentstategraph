//! `CallContext`: who a host says a call is from, and where it acts.
//!
//! ASG doesn't authenticate; the host does (DESIGN.md Plan F). A host that
//! has verified who is calling puts it in a `CallContext`. Each commit's
//! [`CommitOptions`] is then built from it, so the agent, the authorizing
//! principal, the delegation chain and the device land on the commit the same
//! way whichever write path made it.
//!
//! [`crate::Repository::scoped`] turns a context into a [`crate::ScopedRepo`],
//! a handle for one caller's calls. It works in the context's namespace, joins
//! commits to the context's session and epoch, and stamps every commit with
//! the context's provenance. The repository's own namespace, active session and
//! active epoch are only the default for plain, unscoped calls. A scoped call
//! never sees them, and two callers' contexts never affect each other.
//!
//! The type is `#[non_exhaustive]`, so later Plan F work can add fields
//! without breaking callers. Build it with [`CallContext::new`] and the
//! `with_*` methods.

use agentstategraph_core::{
    AgentId, Authority, DelegationLink, DeviceId, IntentCategory, Namespace, Principal, SessionId,
};
use chrono::{DateTime, Utc};

use crate::repo::{CommitOptions, RepoError};

/// The verified identity behind a call, and the namespace, session and
/// epoch it acts in.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct CallContext {
    /// Who is acting: the agent (or person) making the change.
    pub agent_id: AgentId,
    /// Who authorized it. `None` means the actor authorized it themselves,
    /// as [`CommitOptions::new`] assumes: the principal is `agent_id`.
    pub principal: Option<Principal>,
    /// The delegation chain from the principal to the agent, recorded on
    /// each commit's [`Authority::delegation_chain`]. Empty for none. A
    /// scoped call refuses a chain that doesn't lead from the principal to
    /// the agent, or that has a link expired (see
    /// [`CallContext::check_delegation`]).
    pub delegation: Vec<DelegationLink>,
    /// The device the call came from, when the host knows it. Stored on
    /// each commit as [`agentstategraph_core::Commit::device`].
    pub device: Option<DeviceId>,
    /// The namespace a scoped call works in. `None` means the session's
    /// namespace when the session has one, else the repository's configured
    /// namespace.
    pub namespace: Option<Namespace>,
    /// The session a scoped call's commits join, as
    /// [`crate::Repository::set_active_session`] does for plain calls.
    pub session: Option<SessionId>,
    /// The epoch a scoped call's commits join, as
    /// [`crate::Repository::set_active_epoch`] does for plain calls.
    pub epoch: Option<String>,
    /// The host's id for the request, carried for correlation. Nothing
    /// stores it on a commit.
    pub request_id: Option<String>,
    /// The groups the host has verified the principal belongs to, for an
    /// authorizer to judge by (DESIGN.md Plan F t-004). Nothing stores them
    /// on a commit.
    pub groups: Vec<String>,
    /// Attributes of the caller the host has verified (a role, a tier, a
    /// team), for an authorizer to judge by. Nothing stores them on a
    /// commit.
    pub attributes: std::collections::BTreeMap<String, serde_json::Value>,
}

impl CallContext {
    /// A context for `agent_id`, authorizing itself, with no delegation,
    /// device, namespace, session, epoch, request id, groups or attributes.
    pub fn new(agent_id: impl Into<AgentId>) -> Self {
        Self {
            agent_id: agent_id.into(),
            principal: None,
            delegation: Vec::new(),
            device: None,
            namespace: None,
            session: None,
            epoch: None,
            request_id: None,
            groups: Vec::new(),
            attributes: std::collections::BTreeMap::new(),
        }
    }

    /// Set who authorized the call, when it isn't the agent itself.
    pub fn with_principal(mut self, principal: impl Into<Principal>) -> Self {
        self.principal = Some(principal.into());
        self
    }

    /// Set the delegation chain from the principal to the agent.
    pub fn with_delegation(mut self, delegation: Vec<DelegationLink>) -> Self {
        self.delegation = delegation;
        self
    }

    /// Set the device the call came from.
    pub fn with_device(mut self, device: impl Into<DeviceId>) -> Self {
        self.device = Some(device.into());
        self
    }

    /// Set the namespace a scoped call works in.
    pub fn with_namespace(mut self, namespace: Namespace) -> Self {
        self.namespace = Some(namespace);
        self
    }

    /// Set the session a scoped call's commits join.
    pub fn with_session(mut self, session: impl Into<SessionId>) -> Self {
        self.session = Some(session.into());
        self
    }

    /// Set the epoch a scoped call's commits join.
    pub fn with_epoch(mut self, epoch: impl Into<String>) -> Self {
        self.epoch = Some(epoch.into());
        self
    }

    /// Set the host's id for the request.
    pub fn with_request_id(mut self, request_id: impl Into<String>) -> Self {
        self.request_id = Some(request_id.into());
        self
    }

    /// Set the groups the principal belongs to.
    pub fn with_groups<I, S>(mut self, groups: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.groups = groups.into_iter().map(Into::into).collect();
        self
    }

    /// Set one attribute of the caller, replacing any of the same name.
    pub fn with_attribute(mut self, name: impl Into<String>, value: serde_json::Value) -> Self {
        self.attributes.insert(name.into(), value);
        self
    }

    /// The principal that authorized the call: the one set with
    /// [`Self::with_principal`], else the agent.
    pub fn principal(&self) -> &str {
        self.principal.as_deref().unwrap_or(&self.agent_id)
    }

    /// The authority a commit made under this context records: the
    /// principal, wildcard scope and the delegation chain.
    pub fn authority(&self) -> Authority {
        let mut authority = Authority::simple(self.principal());
        authority.delegation_chain = self.delegation.clone();
        authority
    }

    /// Commit options carrying this context's agent, authority and device,
    /// for a change of `category` described by `description`. Add
    /// reasoning, confidence, tags or tool calls with the usual
    /// [`CommitOptions`] builders.
    pub fn commit_options(
        &self,
        category: IntentCategory,
        description: impl Into<String>,
    ) -> CommitOptions {
        self.stamp(CommitOptions::new(
            self.agent_id.clone(),
            category,
            description,
        ))
    }

    /// `options` with this context's agent, authority and device in place of
    /// whatever they named. The intent, reasoning, confidence and tool calls
    /// are kept. A scoped call stamps every commit it makes this way, so a
    /// caller can't name another agent or principal.
    pub fn stamp(&self, mut options: CommitOptions) -> CommitOptions {
        options.agent_id = self.agent_id.clone();
        options.authority = self.authority();
        options.device = self.device.clone();
        options
    }

    /// Check the delegation chain at `now`. It must be empty, or lead from
    /// the principal to the agent: the first link from the principal, each
    /// link to the next one's `from`, and the last to the agent. A link that
    /// expired at or before `now` breaks it. A scoped call checks this when
    /// it starts and before each operation, so a commit never records a chain
    /// that doesn't hold.
    ///
    /// This checks the chain's shape, not what each link's scope allows:
    /// that is the authorizer's job (DESIGN.md Plan F t-002).
    pub fn check_delegation(&self, now: DateTime<Utc>) -> Result<(), RepoError> {
        let (Some(first), Some(last)) = (self.delegation.first(), self.delegation.last()) else {
            return Ok(());
        };
        let invalid = |reason: String| Err(RepoError::InvalidContext(reason));
        if first.from != self.principal() {
            return invalid(format!(
                "the delegation chain starts at '{}', not at the principal '{}'",
                first.from,
                self.principal()
            ));
        }
        if last.to != self.agent_id {
            return invalid(format!(
                "the delegation chain ends at '{}', not at the agent '{}'",
                last.to, self.agent_id
            ));
        }
        for pair in self.delegation.windows(2) {
            if pair[0].to != pair[1].from {
                return invalid(format!(
                    "the delegation chain breaks between '{}' and '{}'",
                    pair[0].to, pair[1].from
                ));
            }
        }
        if let Some(link) = self
            .delegation
            .iter()
            .find(|link| link.expires.is_some_and(|at| at <= now))
        {
            return invalid(format!(
                "the delegation from '{}' to '{}' has expired",
                link.from, link.to
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentstategraph_core::AuthScope;
    use chrono::Duration;

    fn link(from: &str, to: &str, expires: Option<DateTime<Utc>>) -> DelegationLink {
        DelegationLink {
            from: from.into(),
            to: to.into(),
            scope: AuthScope::Branch("main".into()),
            granted_at: Utc::now(),
            expires,
        }
    }

    #[test]
    fn a_bare_context_commits_like_commit_options_new() {
        let ctx = CallContext::new("agent/a");
        let from_ctx = ctx.commit_options(IntentCategory::Refine, "x");
        let plain = CommitOptions::new("agent/a", IntentCategory::Refine, "x");
        assert_eq!(from_ctx.agent_id, plain.agent_id);
        assert_eq!(from_ctx.authority.principal, plain.authority.principal);
        assert_eq!(from_ctx.authority.scope, plain.authority.scope);
        assert!(from_ctx.authority.delegation_chain.is_empty());
        assert_eq!(from_ctx.device, None);
        assert_eq!(from_ctx.intent.description, "x");
        assert_eq!(
            (ctx.namespace, ctx.session, ctx.epoch, ctx.request_id),
            (None, None, None, None)
        );
        assert!(ctx.groups.is_empty() && ctx.attributes.is_empty());
    }

    #[test]
    fn a_full_context_fills_principal_delegation_and_device() {
        let chain = vec![link("human/alice", "agent/a", None)];
        let ctx = CallContext::new("agent/a")
            .with_principal("human/alice")
            .with_delegation(chain.clone())
            .with_device("0123456789abcdef0123456789abcdef");
        assert_eq!(ctx.principal(), "human/alice");
        let options = ctx.commit_options(IntentCategory::Fix, "patch");
        assert_eq!(options.agent_id, "agent/a");
        assert_eq!(options.authority.principal, "human/alice");
        assert_eq!(options.authority.delegation_chain, chain);
        assert_eq!(
            options.device.as_deref(),
            Some("0123456789abcdef0123456789abcdef")
        );
    }

    #[test]
    fn stamping_replaces_the_callers_provenance_and_keeps_the_rest() {
        let ctx = CallContext::new("agent/a")
            .with_principal("human/alice")
            .with_device("laptop");
        let claimed = CommitOptions::new("agent/someone-else", IntentCategory::Fix, "patch")
            .with_principal("human/mallory")
            .with_device("elsewhere")
            .with_reasoning("because")
            .with_confidence(0.5)
            .with_tags(vec!["t".into()]);
        let stamped = ctx.stamp(claimed);
        assert_eq!(stamped.agent_id, "agent/a");
        assert_eq!(stamped.authority.principal, "human/alice");
        assert_eq!(stamped.device.as_deref(), Some("laptop"));
        assert_eq!(stamped.intent.description, "patch");
        assert_eq!(stamped.intent.tags, vec!["t".to_string()]);
        assert_eq!(stamped.reasoning.as_deref(), Some("because"));
        assert_eq!(stamped.confidence, Some(0.5));
    }

    #[test]
    fn a_chain_must_lead_from_the_principal_to_the_agent() {
        let now = Utc::now();
        let ctx = |chain| {
            CallContext::new("agent/a")
                .with_principal("human/alice")
                .with_delegation(chain)
        };
        let ok = |c: CallContext| c.check_delegation(now).is_ok();
        let fails = |c: CallContext, needle: &str| match c.check_delegation(now) {
            Err(RepoError::InvalidContext(reason)) => {
                assert!(reason.contains(needle), "{reason:?} names {needle:?}")
            }
            other => panic!("expected InvalidContext about {needle:?}, got {other:?}"),
        };

        assert!(ok(ctx(vec![])));
        assert!(ok(ctx(vec![link("human/alice", "agent/a", None)])));
        assert!(ok(ctx(vec![
            link("human/alice", "service/ci", None),
            link("service/ci", "agent/a", Some(now + Duration::hours(1))),
        ])));
        // No principal set: the chain starts at the agent itself.
        assert!(
            CallContext::new("agent/a")
                .with_delegation(vec![link("agent/a", "agent/a", None)])
                .check_delegation(now)
                .is_ok()
        );

        fails(ctx(vec![link("human/bob", "agent/a", None)]), "starts at");
        fails(ctx(vec![link("human/alice", "agent/b", None)]), "ends at");
        fails(
            ctx(vec![
                link("human/alice", "service/ci", None),
                link("service/other", "agent/a", None),
            ]),
            "breaks between",
        );
        fails(
            ctx(vec![link(
                "human/alice",
                "agent/a",
                Some(now - Duration::seconds(1)),
            )]),
            "expired",
        );
        // Expiring exactly now counts as expired.
        fails(
            ctx(vec![link("human/alice", "agent/a", Some(now))]),
            "expired",
        );
    }
}
