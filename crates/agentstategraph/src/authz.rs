//! Authorization and audit for scoped calls (DESIGN.md Plan F t-002).
//!
//! ASG doesn't authenticate; the host does. The host says who is calling in
//! a [`CallContext`]. An [`Authorizer`] says what that caller may do, and an
//! [`AuditSink`] records each decision and what came of it. Both apply at one
//! choke point that every [`ScopedRepo`] operation goes through.
//!
//! ```ignore
//! let guarded = Repository::new(storage)
//!     .guarded(Arc::new(my_authorizer))
//!     .with_audit_sink(Arc::new(my_sink));
//! let scoped = guarded.scoped(ctx)?;  // the only way in
//! scoped.set_json("main", "/x", &json!(1), options)?;  // checked, then audited
//! ```
//!
//! A [`GuardedRepository`] has no unscoped operations, so a call that skips
//! the authorizer doesn't compile. A plain [`Repository`]'s
//! [`Repository::scoped`] handles go through the same choke point. There the
//! authorizer allows everything ([`AllowAll`]) and nothing is recorded
//! ([`NoAudit`]), so plain use is unchanged.
//!
//! The choke point, for each operation:
//! 1. **Delegation.** The context's delegation must still hold
//!    ([`CallContext::check_delegation`]).
//! 2. **Built-in rules.** Writes under `/_meta` need a `Migrate` intent, as
//!    do reads under `/_meta/_secret`. Writes under `/policies` are refused,
//!    whatever the intent: policies change only through the policy store
//!    (and a handle's view refuses any commit that changes them). The
//!    control refs (`_control…`) are refused to every operation, and the
//!    tracking refs (`remotes/…`) to writes. These rules hold whatever the
//!    authorizer says.
//! 3. **The authorizer**, given the action and target.
//! 4. **The decision is recorded** before the operation runs. Under
//!    [`AuditMode::Required`], the default, an allowed operation whose
//!    decision can't be recorded doesn't run (no audit, no operation).
//! 5. **The outcome is recorded** after an operation that changes state,
//!    with the commit it made. That record can't undo the change, so a
//!    failure to write it is logged and the operation's result stands.

use std::sync::{Arc, Mutex};

use agentstategraph_core::{IntentCategory, Namespace, ObjectId};
use chrono::{DateTime, Utc};

use crate::context::CallContext;
use crate::repo::{META_PATH_PREFIX, META_SECRET_PREFIX, POLICIES_PATH, RepoError, Repository};
use crate::scoped::ScopedRepo;

// ---------------------------------------------------------------------------
// What is asked
// ---------------------------------------------------------------------------

/// What a scoped operation does, for an [`Authorizer`] to judge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Action {
    /// Read state, history, epochs, taints or speculations.
    Read,
    /// Change state at a path, or commit a speculation.
    Write,
    /// Create, change or discard a speculation. It changes no ref until a
    /// [`Action::Write`] commits it.
    Speculate,
    /// Create a branch.
    Branch,
    /// Merge one ref into another.
    Merge,
    /// Delete a branch.
    DeleteRef,
    /// Create, seal or archive an epoch.
    Epoch,
    /// Apply or resolve a taint, quarantine or watch.
    Taint,
    /// Create, change or delete a reminder.
    Reminder,
    /// Start, end or read a session.
    Session,
    /// Store-wide work: namespaces, GC, history extraction, stats.
    Admin,
    /// Read a commit outside the handle's namespace, named by its id or an
    /// id prefix (DESIGN.md Plan F t-005). Asked when a commit the caller
    /// names isn't one the namespace's refs reach. The target's id is what
    /// the caller named. Refused, the commit reads as not found.
    ReadAcross,
}

impl Action {
    /// A stable lower-case name, for logs and policies.
    pub fn as_str(&self) -> &'static str {
        match self {
            Action::Read => "read",
            Action::Write => "write",
            Action::Speculate => "speculate",
            Action::Branch => "branch",
            Action::Merge => "merge",
            Action::DeleteRef => "delete_ref",
            Action::Epoch => "epoch",
            Action::Taint => "taint",
            Action::Reminder => "reminder",
            Action::Session => "session",
            Action::Admin => "admin",
            Action::ReadAcross => "read_across",
        }
    }
}

impl std::fmt::Display for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What an operation acts on: always a namespace, and a ref, a path and an
/// id where the operation has them.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Target {
    /// The namespace the operation acts in: the handle's, or the one a
    /// namespace operation names.
    pub namespace: Namespace,
    /// The ref read or written, when there is one.
    pub ref_name: Option<String>,
    /// The state path read or written, when there is one. `None` for an
    /// operation over a whole tree (a merge, a diff, a search).
    pub path: Option<String>,
    /// The epoch, taint, reminder or session id, the speculation handle, the
    /// other ref of a branch, merge or diff, or the commit id or prefix an
    /// [`Action::ReadAcross`] names, when the operation names one.
    pub id: Option<String>,
}

impl Target {
    /// The namespace alone.
    pub fn new(namespace: Namespace) -> Self {
        Self {
            namespace,
            ref_name: None,
            path: None,
            id: None,
        }
    }

    /// Add the ref.
    pub fn with_ref(mut self, ref_name: impl Into<String>) -> Self {
        self.ref_name = Some(ref_name.into());
        self
    }

    /// Add the path.
    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    /// Add the id.
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }
}

/// An [`Authorizer`]'s answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Go ahead.
    Allow,
    /// Refused, with a reason the caller sees.
    Deny(String),
    /// Go ahead, except under these path prefixes. A read leaves them out of
    /// what it returns where it can: JSON, path lists, search hits, diffs,
    /// taints. An operation that can't leave them out is refused when it
    /// would touch one: a read of a whole `Object`, a write over one, or a
    /// merge.
    AllowExcept(Vec<String>),
}

/// Decides what a caller may do. ASG asks it once per scoped operation,
/// before the operation runs. It must be quick and must not call back into
/// the repository.
pub trait Authorizer: Send + Sync {
    /// May `ctx` do `action` to `target`?
    fn check(&self, ctx: &CallContext, action: Action, target: &Target) -> Decision;
}

/// Allows everything: what a plain [`Repository`]'s handles use.
#[derive(Debug, Clone, Copy, Default)]
pub struct AllowAll;

impl Authorizer for AllowAll {
    fn check(&self, _: &CallContext, _: Action, _: &Target) -> Decision {
        Decision::Allow
    }
}

/// Refuses everything, for tests and for locking a store.
#[derive(Debug, Clone, Copy, Default)]
pub struct DenyAll;

impl Authorizer for DenyAll {
    fn check(&self, _: &CallContext, action: Action, _: &Target) -> Decision {
        Decision::Deny(format!("{action} is not allowed"))
    }
}

/// Allows everything a handle does, except reading another namespace's
/// commits by id or prefix ([`Action::ReadAcross`]). A handle already works
/// only in its namespace, so this keeps it there: the HTTP server guards the
/// handles of keys bound to a namespace with it (DESIGN.md Plan F t-007),
/// and the bindings offer it as the `own_namespace` authorizer.
#[derive(Debug, Clone, Copy, Default)]
pub struct OwnNamespaceOnly;

impl Authorizer for OwnNamespaceOnly {
    fn check(&self, _: &CallContext, action: Action, target: &Target) -> Decision {
        match action {
            Action::ReadAcross => Decision::Deny(format!(
                "the handle is bound to the namespace '{}'",
                target.namespace.as_str()
            )),
            _ => Decision::Allow,
        }
    }
}

// ---------------------------------------------------------------------------
// What is recorded
// ---------------------------------------------------------------------------

/// What became of an operation, as one [`AuditEvent`] records it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AuditOutcome {
    /// Allowed, and about to run. Recorded before the operation, so a
    /// failure to record it stops the operation (see [`AuditMode`]).
    Allowed,
    /// Refused, by a built-in rule, an invalid context or the authorizer.
    /// The operation didn't run.
    Denied {
        /// Why, as the caller was told.
        reason: String,
    },
    /// A state-changing operation finished, with the commit it made if it
    /// made one.
    Succeeded {
        /// The commit made, for a write, merge or speculation commit.
        commit: Option<ObjectId>,
    },
    /// A state-changing operation was allowed but failed.
    Failed {
        /// The error's stable code (see [`RepoError::code`]).
        code: &'static str,
    },
}

/// One record of a scoped operation: who asked to do what, the decision,
/// and what came of it. An allowed read is one event (`Allowed`). A refused
/// operation is one (`Denied`). An allowed state change is two: `Allowed`
/// before it runs, and `Succeeded` or `Failed` after.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct AuditEvent {
    /// When it was recorded.
    pub at: DateTime<Utc>,
    /// The [`ScopedRepo`] method, such as `set_json` or `reminders.save`.
    pub operation: &'static str,
    /// The action judged.
    pub action: Action,
    /// What it acts on.
    pub target: Target,
    /// The caller, with its request id.
    pub context: CallContext,
    /// The decision. For a refusal by a built-in rule or an invalid context
    /// this is that refusal: the authorizer wasn't asked.
    pub decision: Decision,
    /// What became of it.
    pub outcome: AuditOutcome,
}

/// Why an [`AuditSink`] couldn't record an event.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub struct AuditError(pub String);

/// Records [`AuditEvent`]s, durably if the host needs them to be. ASG calls
/// it on the calling thread, before and after each scoped operation.
pub trait AuditSink: Send + Sync {
    /// Record `event`. An error for an `Allowed` event stops the operation
    /// under [`AuditMode::Required`].
    fn record(&self, event: &AuditEvent) -> Result<(), AuditError>;
}

/// Records nothing: what a plain [`Repository`]'s handles use.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoAudit;

impl AuditSink for NoAudit {
    fn record(&self, _: &AuditEvent) -> Result<(), AuditError> {
        Ok(())
    }
}

/// Keeps events in memory, for tests and for hosts that ship them
/// elsewhere in batches. [`MemoryAuditSink::new`] keeps every event;
/// [`MemoryAuditSink::bounded`] keeps at most a set number until drained.
#[derive(Debug, Default)]
pub struct MemoryAuditSink {
    held: Mutex<Held>,
    capacity: Option<usize>,
}

/// What a [`MemoryAuditSink`] holds: its events, and how many it had no
/// room for since the last drain.
#[derive(Debug, Default)]
struct Held {
    events: Vec<AuditEvent>,
    dropped: u64,
}

impl MemoryAuditSink {
    /// An empty sink that keeps every event.
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty sink that holds at most `capacity` events before refusing
    /// an [`AuditOutcome::Allowed`] one, so under [`AuditMode::Required`]
    /// allowed operations stop until the host drains it. Refusals and
    /// outcomes, which can't stop anything, still go in until it holds
    /// twice `capacity`; past that they're counted as dropped
    /// ([`Self::dropped`]). A `capacity` of 0 is taken as 1.
    pub fn bounded(capacity: usize) -> Self {
        Self {
            held: Mutex::default(),
            capacity: Some(capacity.max(1)),
        }
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every event recorded so far, oldest first.
    pub fn events(&self) -> Vec<AuditEvent> {
        self.held().events.clone()
    }

    /// Take the events recorded so far, leaving the sink empty.
    pub fn drain(&self) -> Vec<AuditEvent> {
        self.drain_counting().0
    }

    /// Take the events recorded so far and the number dropped since the
    /// last drain, leaving the sink empty and the count at 0.
    pub fn drain_counting(&self) -> (Vec<AuditEvent>, u64) {
        let mut held = self.held();
        (
            std::mem::take(&mut held.events),
            std::mem::take(&mut held.dropped),
        )
    }

    /// How many events a bounded sink had no room for since the last drain.
    /// Under [`AuditMode::Required`], an allowed operation whose event had
    /// no room didn't run; under [`AuditMode::BestEffort`] it ran.
    pub fn dropped(&self) -> u64 {
        self.held().dropped
    }
}

impl AuditSink for MemoryAuditSink {
    fn record(&self, event: &AuditEvent) -> Result<(), AuditError> {
        let mut held = self.held();
        if let Some(capacity) = self.capacity {
            let limit = match event.outcome {
                AuditOutcome::Allowed => capacity,
                _ => capacity.saturating_mul(2),
            };
            if held.events.len() >= limit {
                held.dropped += 1;
                return Err(AuditError(format!(
                    "the audit buffer holds {} events; drain it",
                    held.events.len()
                )));
            }
        }
        held.events.push(event.clone());
        Ok(())
    }
}

/// What happens when an [`AuditSink`] can't record an event (decided
/// 2026-10-29).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuditMode {
    /// No audit, no operation: an allowed operation whose decision can't
    /// be recorded fails with [`RepoError::AuditFailed`] and doesn't run.
    #[default]
    Required,
    /// The operation runs anyway, and the failure is logged.
    BestEffort,
}

// ---------------------------------------------------------------------------
// The guard
// ---------------------------------------------------------------------------

/// The authorizer, sink and mode a handle's choke point uses.
#[derive(Clone)]
pub(crate) struct Guard {
    pub(crate) authorizer: Arc<dyn Authorizer>,
    pub(crate) audit: Arc<dyn AuditSink>,
    pub(crate) mode: AuditMode,
}

impl Guard {
    /// What a plain repository's handles use: allow everything, record
    /// nothing.
    pub(crate) fn open() -> Self {
        Self {
            authorizer: Arc::new(AllowAll),
            audit: Arc::new(NoAudit),
            mode: AuditMode::Required,
        }
    }
}

/// How much of the tree an operation touches, which decides what an
/// [`Decision::AllowExcept`] means for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reach {
    /// No state values: history, branches, epochs, sessions, admin.
    Nothing,
    /// The subtree at the target's path (the whole tree without one), with
    /// what it returns redacted: refused only when the path itself is
    /// excepted.
    Redacted,
    /// The subtree at the target's path (the whole tree without one), with
    /// nothing to redact: refused when an excepted prefix overlaps it.
    Whole,
}

/// What the choke point hands an allowed operation: what to leave out of
/// what it returns, and the event to finish once it has run.
#[derive(Debug, Clone)]
pub(crate) struct Permit {
    pub(crate) except: Vec<String>,
    pub(crate) event: AuditEvent,
}

impl Permit {
    /// Whether `path` is under one of the excepted prefixes.
    pub(crate) fn hides(&self, path: &str) -> bool {
        self.except.iter().any(|prefix| inside(path, prefix))
    }

    /// `value`, read at `at`, without the excepted subtrees under `at`.
    pub(crate) fn redact_json(&self, at: &str, value: serde_json::Value) -> serde_json::Value {
        let mut value = value;
        for prefix in &self.except {
            if inside(prefix, at) && !same_path(prefix, at) {
                remove_at(&mut value, &components(prefix)[components(at).len()..]);
            }
        }
        value
    }
}

/// `path` split into its components: `/a/b` is `["a", "b"]`, `/` is `[]`.
fn components(path: &str) -> Vec<&str> {
    path.split('/').filter(|c| !c.is_empty()).collect()
}

fn same_path(a: &str, b: &str) -> bool {
    components(a) == components(b)
}

/// Whether `path` is `prefix` or inside it. Every path is inside `/`.
pub(crate) fn inside(path: &str, prefix: &str) -> bool {
    let (path, prefix) = (components(path), components(prefix));
    path.len() >= prefix.len() && path[..prefix.len()] == prefix[..]
}

/// Whether one of `a` and `b` is inside the other.
fn overlaps(a: &str, b: &str) -> bool {
    inside(a, b) || inside(b, a)
}

/// Remove the value at `rest` under `value`: a map's key goes, and a list's
/// element becomes `null`, so the other indexes keep their meaning.
fn remove_at(value: &mut serde_json::Value, rest: &[&str]) {
    let Some((first, rest)) = rest.split_first() else {
        return;
    };
    match value {
        serde_json::Value::Object(map) => {
            if rest.is_empty() {
                map.remove(*first);
            } else if let Some(child) = map.get_mut(*first) {
                remove_at(child, rest);
            }
        }
        serde_json::Value::Array(list) => {
            if let Some(child) = first.parse::<usize>().ok().and_then(|i| list.get_mut(i)) {
                if rest.is_empty() {
                    *child = serde_json::Value::Null;
                } else {
                    remove_at(child, rest);
                }
            }
        }
        _ => {}
    }
}

/// A refusal by a built-in rule, before the authorizer is asked: the error
/// the operation would have failed with, and the reason recorded.
fn builtin_rule(
    action: Action,
    target: &Target,
    intent: Option<&IntentCategory>,
) -> Option<(RepoError, String)> {
    let migrate = intent == Some(&IntentCategory::Migrate);
    let moves_a_ref = matches!(
        action,
        Action::Write | Action::Merge | Action::Branch | Action::DeleteRef | Action::Taint
    );
    // The control refs hold every namespace's records, so a handle can't
    // read them either. Tracking refs are the namespace's own: read-only.
    if let Some(ref_name) = &target.ref_name
        && (ref_name.starts_with("_control") || (moves_a_ref && ref_name.starts_with("remotes/")))
    {
        return Some((
            RepoError::ReservedRef(ref_name.clone()),
            format!("ref '{ref_name}' is reserved"),
        ));
    }
    if let Some(path) = &target.path {
        if action == Action::Write && !migrate && inside(path, META_PATH_PREFIX) {
            return Some((
                RepoError::ReservedPath(path.clone()),
                format!("writes under {META_PATH_PREFIX} need a Migrate intent"),
            ));
        }
        if action == Action::Write && inside(path, POLICIES_PATH) {
            return Some((
                RepoError::ReservedPath(path.clone()),
                format!("{POLICIES_PATH} changes only through the policy store"),
            ));
        }
        if action == Action::Read && !migrate && inside(path, META_SECRET_PREFIX) {
            return Some((
                RepoError::ReservedPath(path.clone()),
                format!("reads under {META_SECRET_PREFIX} need a Migrate intent"),
            ));
        }
    }
    None
}

/// What `decision` allows an operation of `reach` on `target`: a permit's
/// exceptions, or the reason it's refused.
fn resolve(decision: &Decision, reach: Reach, target: &Target) -> Result<Vec<String>, String> {
    match decision {
        Decision::Allow => Ok(Vec::new()),
        Decision::Deny(reason) => Err(reason.clone()),
        Decision::AllowExcept(prefixes) => {
            let path = target.path.as_deref();
            let refused = match reach {
                Reach::Nothing => false,
                Reach::Redacted => path.is_some_and(|p| prefixes.iter().any(|x| inside(p, x))),
                Reach::Whole => match path {
                    Some(p) => prefixes.iter().any(|x| overlaps(p, x)),
                    None => !prefixes.is_empty(),
                },
            };
            if refused {
                Err(format!(
                    "{} is allowed except under {}",
                    target.path.as_deref().unwrap_or("the tree"),
                    prefixes.join(", ")
                ))
            } else {
                Ok(prefixes.clone())
            }
        }
    }
}

impl Guard {
    /// The choke point (see the module docs): `Ok` with a permit when
    /// `operation` may run, else the error it fails with. Every decision is
    /// recorded.
    pub(crate) fn permit(
        &self,
        ctx: &CallContext,
        operation: &'static str,
        action: Action,
        target: Target,
        reach: Reach,
        intent: Option<&IntentCategory>,
    ) -> Result<Permit, RepoError> {
        let event = |decision: Decision, outcome: AuditOutcome| AuditEvent {
            at: Utc::now(),
            operation,
            action,
            target: target.clone(),
            context: ctx.clone(),
            decision,
            outcome,
        };
        let refused = |error: RepoError, decision: Decision, reason: String| {
            self.record_refusal(&event(decision, AuditOutcome::Denied { reason }));
            Err(error)
        };

        if let Err(error) = ctx.check_delegation(Utc::now()) {
            let reason = error.to_string();
            return refused(error, Decision::Deny(reason.clone()), reason);
        }
        if let Some((error, reason)) = builtin_rule(action, &target, intent) {
            return refused(error, Decision::Deny(reason.clone()), reason);
        }
        let decision = self.authorizer.check(ctx, action, &target);
        match resolve(&decision, reach, &target) {
            Err(reason) => refused(
                RepoError::Denied {
                    action,
                    reason: reason.clone(),
                },
                decision,
                reason,
            ),
            Ok(except) => {
                let allowed = event(decision, AuditOutcome::Allowed);
                if let Err(e) = self.audit.record(&allowed) {
                    match self.mode {
                        AuditMode::Required => {
                            return Err(RepoError::AuditFailed(e.to_string()));
                        }
                        AuditMode::BestEffort => tracing::warn!(
                            asg.operation = operation,
                            "couldn't record an allowed operation, running it anyway: {e}"
                        ),
                    }
                }
                Ok(Permit {
                    except,
                    event: allowed,
                })
            }
        }
    }

    /// Record what came of a state-changing operation `permit` allowed. The
    /// change has happened, so a failure to record it is only logged.
    pub(crate) fn finish<T>(
        &self,
        permit: Permit,
        result: Result<T, RepoError>,
        commit: impl FnOnce(&T) -> Option<ObjectId>,
    ) -> Result<T, RepoError> {
        let outcome = match &result {
            Ok(value) => AuditOutcome::Succeeded {
                commit: commit(value),
            },
            Err(e) => AuditOutcome::Failed { code: e.code() },
        };
        let event = AuditEvent {
            at: Utc::now(),
            outcome,
            ..permit.event
        };
        if let Err(e) = self.audit.record(&event) {
            tracing::error!(
                asg.operation = event.operation,
                "couldn't record the outcome of an operation that ran: {e}"
            );
        }
        result
    }

    /// Record a refusal. The operation fails either way, so a failure to
    /// record it is only logged.
    fn record_refusal(&self, event: &AuditEvent) {
        if let Err(e) = self.audit.record(event) {
            tracing::error!(
                asg.operation = event.operation,
                "couldn't record a refused operation: {e}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// The guarded repository
// ---------------------------------------------------------------------------

/// A [`Repository`] whose only way in is [`GuardedRepository::scoped`], so
/// every operation goes through the authorizer and is recorded (DESIGN.md
/// Plan F t-002). Made by [`Repository::guarded`].
///
/// Nothing here can stop a host from opening a second, plain `Repository`
/// over the same storage. A guarded repository guarantees that every call
/// made through it is checked.
pub struct GuardedRepository {
    repo: Repository,
    guard: Guard,
}

impl std::fmt::Debug for GuardedRepository {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuardedRepository")
            .field("namespace", self.repo.namespace())
            .field("audit_mode", &self.guard.mode)
            .finish_non_exhaustive()
    }
}

impl Repository {
    /// This repository, with every call checked by `authorizer`. The result
    /// has no unscoped operations: callers get a [`ScopedRepo`] from
    /// [`GuardedRepository::scoped`] and act through it. Add an audit sink
    /// with [`GuardedRepository::with_audit_sink`]; without one, nothing is
    /// recorded.
    ///
    /// It takes the repository by value, so no plain handle to this value
    /// is left. Initialize the store first ([`Repository::init`]), or
    /// through a handle ([`ScopedRepo::init`]).
    pub fn guarded(self, authorizer: Arc<dyn Authorizer>) -> GuardedRepository {
        GuardedRepository {
            repo: self,
            guard: Guard {
                authorizer,
                ..Guard::open()
            },
        }
    }
}

impl GuardedRepository {
    /// Record every decision and outcome in `sink`.
    pub fn with_audit_sink(mut self, sink: Arc<dyn AuditSink>) -> Self {
        self.guard.audit = sink;
        self
    }

    /// Run an allowed operation even when its decision can't be recorded,
    /// logging the failure. The default is [`AuditMode::Required`].
    pub fn with_best_effort_audit(mut self) -> Self {
        self.guard.mode = AuditMode::BestEffort;
        self
    }

    /// A handle for one caller, as [`Repository::scoped`], whose every
    /// operation the authorizer checks and the sink records. A context that
    /// doesn't hold is refused here, and recorded.
    pub fn scoped(&self, context: CallContext) -> Result<ScopedRepo, RepoError> {
        match self.repo.scoped_with(context.clone(), self.guard.clone()) {
            Ok(scoped) => Ok(scoped),
            Err(error) => {
                let reason = error.to_string();
                self.guard.record_refusal(&AuditEvent {
                    at: Utc::now(),
                    operation: "scoped",
                    action: Action::Read,
                    target: Target::new(
                        context
                            .namespace
                            .clone()
                            .unwrap_or_else(|| self.repo.namespace().clone()),
                    ),
                    context,
                    decision: Decision::Deny(reason.clone()),
                    outcome: AuditOutcome::Denied { reason },
                });
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn target(path: Option<&str>) -> Target {
        let t = Target::new(Namespace::default_ns()).with_ref("main");
        match path {
            Some(p) => t.with_path(p),
            None => t,
        }
    }

    #[test]
    fn paths_nest_by_component() {
        assert!(inside("/a/b", "/a"));
        assert!(inside("/a", "/a"));
        assert!(inside("/a", "/"));
        assert!(inside("/a/", "/a"));
        assert!(!inside("/ab", "/a"), "a prefix of the name isn't a parent");
        assert!(!inside("/a", "/a/b"));
    }

    #[test]
    fn excepted_subtrees_leave_json_reads() {
        let permit = Permit {
            except: vec!["/vault".into(), "/team/keys".into(), "/list/1".into()],
            event: AuditEvent {
                at: Utc::now(),
                operation: "get_json",
                action: Action::Read,
                target: target(None),
                context: CallContext::new("a"),
                decision: Decision::Allow,
                outcome: AuditOutcome::Allowed,
            },
        };
        let read = json!({
            "vault": {"key": "s3cret"},
            "team": {"keys": ["k"], "name": "a"},
            "list": [1, 2, 3],
            "open": true,
        });
        assert_eq!(
            permit.redact_json("/", read.clone()),
            json!({"team": {"name": "a"}, "list": [1, null, 3], "open": true})
        );
        assert_eq!(
            permit.redact_json("/team", json!({"keys": ["k"], "name": "a"})),
            json!({"name": "a"})
        );
        assert!(permit.hides("/vault/key"));
        assert!(!permit.hides("/team/name"));
    }

    #[test]
    fn allow_except_refuses_what_it_cant_redact() {
        let except = Decision::AllowExcept(vec!["/vault".into()]);
        // A redactable read is refused only at or under an excepted path.
        assert!(resolve(&except, Reach::Redacted, &target(Some("/"))).is_ok());
        assert!(resolve(&except, Reach::Redacted, &target(Some("/vault/k"))).is_err());
        // A whole read or write is refused when it overlaps one either way.
        assert!(resolve(&except, Reach::Whole, &target(Some("/open"))).is_ok());
        assert!(resolve(&except, Reach::Whole, &target(Some("/"))).is_err());
        assert!(resolve(&except, Reach::Whole, &target(Some("/vault/k"))).is_err());
        assert!(resolve(&except, Reach::Whole, &target(None)).is_err());
        // History and the like hold no values.
        assert!(resolve(&except, Reach::Nothing, &target(None)).is_ok());
    }

    #[test]
    fn built_in_rules_guard_meta_and_reserved_refs() {
        let write = |path: &str, intent| builtin_rule(Action::Write, &target(Some(path)), intent);
        assert!(write("/_meta/x", None).is_some());
        assert!(write("/_meta/x", Some(&IntentCategory::Refine)).is_some());
        assert!(write("/_meta/x", Some(&IntentCategory::Migrate)).is_none());
        assert!(
            write("/_metadata", None).is_none(),
            "only the /_meta subtree"
        );
        let read = |path: &str, intent| builtin_rule(Action::Read, &target(Some(path)), intent);
        assert!(read("/_meta/_secret/k", None).is_some());
        assert!(read("/_meta/_secret/k", Some(&IntentCategory::Migrate)).is_none());
        assert!(read("/_meta/schema_version", None).is_none());
        // The control refs hold every namespace's records: not even a read.
        let control = Target::new(Namespace::default_ns()).with_ref("_control");
        assert!(builtin_rule(Action::Write, &control, None).is_some());
        assert!(builtin_rule(Action::Read, &control, None).is_some());
        // A tracking ref is the namespace's own, read-only.
        let tracking = Target::new(Namespace::default_ns()).with_ref("remotes/origin/main");
        assert!(builtin_rule(Action::Write, &tracking, None).is_some());
        assert!(builtin_rule(Action::Read, &tracking, None).is_none());
    }
}
