//! `ScopedRepo`: one caller's handle on a repository (DESIGN.md Plan F t-001
//! and t-002).
//!
//! A host that serves many users, agents and stores from one process builds
//! a [`CallContext`] from what it has verified, and gets a handle from
//! [`GuardedRepository::scoped`](crate::GuardedRepository::scoped), or from
//! [`Repository::scoped`] when it needs no authorizer:
//!
//! ```ignore
//! let ctx = CallContext::new("agent/a")
//!     .with_principal("human/alice")
//!     .with_namespace(Namespace::new("team-a")?)
//!     .with_session(session_id);
//! let scoped = guarded.scoped(ctx)?;
//! scoped.set_json("main", "/x", &json!(1), scoped.commit_options(IntentCategory::Refine, "x"))?;
//! ```
//!
//! Every operation acts in the context's namespace and joins its commits to
//! the context's session and epoch. Every commit records the context's
//! agent, principal, delegation chain and device, whatever the
//! [`CommitOptions`] passed in name: only their intent, reasoning,
//! confidence and tool calls are the call's. Taints, epochs and reminders
//! commit to the control ref as the caller.
//!
//! Every operation also goes through one choke point (see [`crate::authz`]).
//! It checks the delegation and the built-in rules, asks the authorizer and
//! records the decision, before anything runs. A plain repository's handles
//! allow everything and record nothing. Each operation names its
//! [`Action`] and [`Target`] in its docs.
//!
//! A `ScopedRepo` is cheap: it shares the repository's storage and
//! speculations. It is `Send` and `Sync`, and holds no borrow of the
//! repository. Nothing it returns gives access to the repository itself.
//!
//! Reads stay in the namespace (t-005). A commit id or prefix resolves only
//! to a commit the namespace's refs reach, or once reached (see
//! [`agentstategraph_storage::RefStore::namespace_index_supported`]); one
//! elsewhere in the store needs [`Action::ReadAcross`], and refused, reads as
//! not found. The control refs (`_control…`), which hold every namespace's
//! records, can't be named at all. Nothing under `/policies` can be changed
//! by any write, merge or speculation (t-004): the policies an authorizer
//! judges a caller by change only through the policy store. Epochs and sessions are the namespace's
//! own, and the history report covers only commits attributed to it.
//!
//! What it doesn't do yet: keep another namespace's taints and reminders out
//! of their lists (they don't record a namespace), or sync.

use std::sync::Arc;

use agentstategraph_core::{
    BlameEntry, Commit, DiffOp, Epoch, EpochEntry, EpochScope, Intent, IntentCategory, Namespace,
    Object, ObjectId, QueryFilters, SessionStatus,
};
use agentstategraph_reminders::{Reminder, ReminderError, ReminderFilter, ReminderStore};
use agentstategraph_storage::{CommitTrace, CommitWalk};
use agentstategraph_taint::{
    QuarantineParams, Taint, TaintCheck, TaintKind, TaintParams, UnquarantineParams, UntaintParams,
    UnwatchParams, WatchParams,
};

use crate::authz::{Action, Guard, Permit, Reach, Target};
use crate::context::CallContext;
use crate::repo::{
    CommitOptions, ContextReminderStore, HistoryExtractReport, MergePreview, RepoError, Repository,
    RetentionPolicy,
};
use crate::session::{CreateSessionParams, Session, SessionError};
use crate::speculation::{SpecComparison, SpecHandle};

/// One caller's handle on a [`Repository`], made by [`Repository::scoped`]
/// or [`crate::GuardedRepository::scoped`]. See the [module docs](self).
#[derive(Clone)]
pub struct ScopedRepo {
    /// A view of the repository that works in the caller's namespace,
    /// session and epoch, and stamps its commits with the caller.
    view: Arc<Repository>,
    /// The authorizer and audit sink every operation goes through.
    guard: Guard,
}

impl std::fmt::Debug for ScopedRepo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScopedRepo")
            .field("context", self.context())
            .field("namespace", self.namespace())
            .finish_non_exhaustive()
    }
}

/// The full path a diff op changes: its path, plus the key for a map edit.
fn diff_path(op: &DiffOp) -> String {
    let join = |path: &str, key: &str| format!("{}/{key}", path.trim_end_matches('/'));
    match op {
        DiffOp::AddKey { path, key, .. } | DiffOp::RemoveKey { path, key, .. } => join(path, key),
        DiffOp::SetValue { path, .. }
        | DiffOp::AddElement { path, .. }
        | DiffOp::RemoveElement { path, .. }
        | DiffOp::AddToSet { path, .. }
        | DiffOp::RemoveFromSet { path, .. }
        | DiffOp::ChangeType { path, .. } => path.clone(),
    }
}

fn session_error(e: SessionError) -> RepoError {
    match e {
        SessionError::Storage(e) => RepoError::Storage(e),
        other => RepoError::InvalidOperation(other.to_string()),
    }
}

impl ScopedRepo {
    pub(crate) fn new(view: Arc<Repository>, guard: Guard) -> Self {
        debug_assert!(view.call_context().is_some(), "a scoped view has a caller");
        Self { view, guard }
    }

    /// The caller.
    pub fn context(&self) -> &CallContext {
        self.view
            .call_context()
            .expect("a scoped view has a caller")
    }

    /// The namespace this handle works in.
    pub fn namespace(&self) -> &Namespace {
        self.view.namespace()
    }

    /// The session this handle's commits join, if any.
    pub fn session(&self) -> Option<&str> {
        self.context().session.as_deref()
    }

    /// The epoch this handle's commits join, if any.
    pub fn epoch(&self) -> Option<&str> {
        self.context().epoch.as_deref()
    }

    /// Commit options for a change of `category` described by
    /// `description`, carrying the caller. Any [`CommitOptions`] will do,
    /// since every commit is stamped with the caller anyway; these say so.
    pub fn commit_options(
        &self,
        category: IntentCategory,
        description: impl Into<String>,
    ) -> CommitOptions {
        self.context().commit_options(category, description)
    }

    // -----------------------------------------------------------------------
    // The choke point
    // -----------------------------------------------------------------------

    /// This handle's namespace, as a target.
    fn here(&self) -> Target {
        Target::new(self.namespace().clone())
    }

    /// `ref_name` in this handle's namespace, as a target.
    fn on(&self, ref_name: &str) -> Target {
        self.here().with_ref(ref_name)
    }

    /// Check and record a call that changes nothing, then run it.
    fn look<T>(
        &self,
        operation: &'static str,
        action: Action,
        target: Target,
        reach: Reach,
        intent: Option<&IntentCategory>,
        run: impl FnOnce(&Permit) -> Result<T, RepoError>,
    ) -> Result<T, RepoError> {
        let permit = self
            .guard
            .permit(self.context(), operation, action, target, reach, intent)?;
        run(&permit)
    }

    /// [`Self::look`] for a plain read.
    fn read<T>(
        &self,
        operation: &'static str,
        target: Target,
        reach: Reach,
        run: impl FnOnce(&Permit) -> Result<T, RepoError>,
    ) -> Result<T, RepoError> {
        self.look(operation, Action::Read, target, reach, None, run)
    }

    /// Check and record a call that changes state, run it, and record what
    /// came of it: the commit `commit` finds in its result, if any.
    #[allow(clippy::too_many_arguments)]
    fn change<T>(
        &self,
        operation: &'static str,
        action: Action,
        target: Target,
        reach: Reach,
        intent: Option<&IntentCategory>,
        run: impl FnOnce() -> Result<T, RepoError>,
        commit: impl FnOnce(&T) -> Option<ObjectId>,
    ) -> Result<T, RepoError> {
        let permit = self
            .guard
            .permit(self.context(), operation, action, target, reach, intent)?;
        let result = run();
        self.guard.finish(permit, result, commit)
    }

    /// [`Self::change`] for a write that makes a commit with `options`,
    /// stamped as the caller's. The stamp comes before the write runs, so
    /// the checks it makes before committing (the taint hook) see the
    /// caller, not whoever the options name.
    fn commit_as_caller(
        &self,
        operation: &'static str,
        action: Action,
        target: Target,
        reach: Reach,
        options: CommitOptions,
        run: impl FnOnce(CommitOptions) -> Result<ObjectId, RepoError>,
    ) -> Result<ObjectId, RepoError> {
        let intent = options.intent.category.clone();
        let options = self.context().stamp(options);
        self.change(
            operation,
            action,
            target,
            reach,
            Some(&intent),
            || run(options),
            |id| Some(*id),
        )
    }

    // -----------------------------------------------------------------------
    // State
    // -----------------------------------------------------------------------

    /// [`Repository::init`] in this namespace: create it and its `main` if
    /// they don't exist. [`Action::Write`] on `main`.
    pub fn init(&self) -> Result<ObjectId, RepoError> {
        self.change(
            "init",
            Action::Write,
            self.on("main"),
            Reach::Nothing,
            None,
            || self.view.init(),
            |id| Some(*id),
        )
    }

    /// [`Repository::get`]. [`Action::Read`] at the path. An `Object` can't
    /// be redacted, so an excepted path under it refuses the read.
    pub fn get(&self, ref_name: &str, path: &str) -> Result<Object, RepoError> {
        self.read(
            "get",
            self.on(ref_name).with_path(path),
            Reach::Whole,
            |_| self.view.get(ref_name, path),
        )
    }

    /// [`Repository::get_json`], without excepted subtrees.
    /// [`Action::Read`] at the path.
    pub fn get_json(&self, ref_name: &str, path: &str) -> Result<serde_json::Value, RepoError> {
        self.read(
            "get_json",
            self.on(ref_name).with_path(path),
            Reach::Redacted,
            |permit| Ok(permit.redact_json(path, self.view.get_json(ref_name, path)?)),
        )
    }

    /// [`Repository::get_json_many`], without excepted subtrees.
    /// [`Action::Read`] at each path, checked one by one; a refusal of any
    /// refuses the call.
    pub fn get_json_many(
        &self,
        ref_name: &str,
        paths: &[&str],
    ) -> Result<Vec<Option<serde_json::Value>>, RepoError> {
        let permits = paths
            .iter()
            .map(|path| {
                self.guard.permit(
                    self.context(),
                    "get_json_many",
                    Action::Read,
                    self.on(ref_name).with_path(*path),
                    Reach::Redacted,
                    None,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let values = self.view.get_json_many(ref_name, paths)?;
        Ok(values
            .into_iter()
            .zip(paths.iter().zip(&permits))
            .map(|(value, (path, permit))| value.map(|v| permit.redact_json(path, v)))
            .collect())
    }

    /// [`Repository::get_json_capped`], without excepted subtrees.
    /// [`Action::Read`] at the path.
    pub fn get_json_capped(
        &self,
        ref_name: &str,
        path: &str,
        max_depth: usize,
    ) -> Result<serde_json::Value, RepoError> {
        self.read(
            "get_json_capped",
            self.on(ref_name).with_path(path),
            Reach::Redacted,
            |permit| {
                Ok(permit.redact_json(path, self.view.get_json_capped(ref_name, path, max_depth)?))
            },
        )
    }

    /// [`Repository::get_with_intent`]. [`Action::Read`] at the path, under
    /// the intent's category, so a `Migrate` intent may read
    /// `/_meta/_secret`. Refused as [`Self::get`] is.
    pub fn get_with_intent(
        &self,
        ref_name: &str,
        path: &str,
        intent: &Intent,
    ) -> Result<Object, RepoError> {
        self.look(
            "get_with_intent",
            Action::Read,
            self.on(ref_name).with_path(path),
            Reach::Whole,
            Some(&intent.category),
            |_| self.view.get_with_intent(ref_name, path, intent),
        )
    }

    /// [`Repository::get_json_with_intent`], without excepted subtrees.
    /// [`Action::Read`] at the path, under the intent's category.
    pub fn get_json_with_intent(
        &self,
        ref_name: &str,
        path: &str,
        intent: &Intent,
    ) -> Result<serde_json::Value, RepoError> {
        self.look(
            "get_json_with_intent",
            Action::Read,
            self.on(ref_name).with_path(path),
            Reach::Redacted,
            Some(&intent.category),
            |permit| {
                Ok(permit.redact_json(
                    path,
                    self.view.get_json_with_intent(ref_name, path, intent)?,
                ))
            },
        )
    }

    /// [`Repository::list_paths`], without excepted paths.
    /// [`Action::Read`] at the prefix.
    pub fn list_paths(
        &self,
        ref_name: &str,
        prefix: &str,
        max_depth: Option<usize>,
    ) -> Result<Vec<String>, RepoError> {
        self.read(
            "list_paths",
            self.on(ref_name).with_path(prefix),
            Reach::Redacted,
            |permit| {
                let mut paths = self.view.list_paths(ref_name, prefix, max_depth)?;
                paths.retain(|p| !permit.hides(p));
                Ok(paths)
            },
        )
    }

    /// [`Repository::get_tree`], without excepted subtrees.
    /// [`Action::Read`] at the prefix.
    pub fn get_tree(&self, ref_name: &str, prefix: &str) -> Result<serde_json::Value, RepoError> {
        let at = if prefix.is_empty() { "/" } else { prefix };
        self.read(
            "get_tree",
            self.on(ref_name).with_path(at),
            Reach::Redacted,
            |permit| Ok(permit.redact_json(at, self.view.get_tree(ref_name, prefix)?)),
        )
    }

    /// [`Repository::search_values`], without hits under excepted paths.
    /// [`Action::Read`] on the ref.
    pub fn search_values(
        &self,
        ref_name: &str,
        query: &str,
        max_results: Option<usize>,
    ) -> Result<Vec<(String, String)>, RepoError> {
        self.read(
            "search_values",
            self.on(ref_name),
            Reach::Redacted,
            |permit| {
                let mut hits = self.view.search_values(ref_name, query, max_results)?;
                hits.retain(|(path, _)| !permit.hides(path));
                Ok(hits)
            },
        )
    }

    /// [`Repository::set`], as the caller. [`Action::Write`] at the path.
    pub fn set(
        &self,
        ref_name: &str,
        path: &str,
        value: &Object,
        options: CommitOptions,
    ) -> Result<ObjectId, RepoError> {
        self.commit_as_caller(
            "set",
            Action::Write,
            self.on(ref_name).with_path(path),
            Reach::Whole,
            options,
            |options| self.view.set(ref_name, path, value, options),
        )
    }

    /// [`Repository::set_json`], as the caller. [`Action::Write`] at the
    /// path.
    pub fn set_json(
        &self,
        ref_name: &str,
        path: &str,
        value: &serde_json::Value,
        options: CommitOptions,
    ) -> Result<ObjectId, RepoError> {
        self.commit_as_caller(
            "set_json",
            Action::Write,
            self.on(ref_name).with_path(path),
            Reach::Whole,
            options,
            |options| self.view.set_json(ref_name, path, value, options),
        )
    }

    /// [`Repository::set_json_cas`], as the caller. [`Action::Write`] at the
    /// path.
    pub fn set_json_cas(
        &self,
        ref_name: &str,
        expected_head: ObjectId,
        path: &str,
        value: &serde_json::Value,
        options: CommitOptions,
    ) -> Result<ObjectId, RepoError> {
        self.commit_as_caller(
            "set_json_cas",
            Action::Write,
            self.on(ref_name).with_path(path),
            Reach::Whole,
            options,
            |options| {
                self.view
                    .set_json_cas(ref_name, expected_head, path, value, options)
            },
        )
    }

    /// [`Repository::delete`], as the caller. [`Action::Write`] at the path.
    pub fn delete(
        &self,
        ref_name: &str,
        path: &str,
        options: CommitOptions,
    ) -> Result<ObjectId, RepoError> {
        self.commit_as_caller(
            "delete",
            Action::Write,
            self.on(ref_name).with_path(path),
            Reach::Whole,
            options,
            |options| self.view.delete(ref_name, path, options),
        )
    }

    // -----------------------------------------------------------------------
    // Branches and merges
    // -----------------------------------------------------------------------

    /// [`Repository::head`]. [`Action::Read`] on the ref.
    pub fn head(&self, ref_name: &str) -> Result<ObjectId, RepoError> {
        self.read("head", self.on(ref_name), Reach::Nothing, |_| {
            self.view.head(ref_name)
        })
    }

    /// [`Repository::list_branches`]. [`Action::Read`] in the namespace.
    pub fn list_branches(
        &self,
        prefix: Option<&str>,
    ) -> Result<Vec<(String, ObjectId)>, RepoError> {
        self.read("list_branches", self.here(), Reach::Nothing, |_| {
            self.view.list_branches(prefix)
        })
    }

    /// [`Repository::branch`]. [`Action::Branch`] on the new branch, with
    /// `from` as the target's id.
    pub fn branch(&self, name: &str, from: &str) -> Result<ObjectId, RepoError> {
        self.change(
            "branch",
            Action::Branch,
            self.on(name).with_id(from),
            Reach::Nothing,
            None,
            || self.view.branch(name, from),
            |_| None,
        )
    }

    /// [`Repository::delete_branch`]. [`Action::DeleteRef`] on the branch.
    pub fn delete_branch(&self, name: &str) -> Result<bool, RepoError> {
        self.change(
            "delete_branch",
            Action::DeleteRef,
            self.on(name),
            Reach::Nothing,
            None,
            || self.view.delete_branch(name),
            |_| None,
        )
    }

    /// [`Repository::delete_branch_if`]. [`Action::DeleteRef`] on the
    /// branch.
    pub fn delete_branch_if(&self, name: &str, expected: ObjectId) -> Result<bool, RepoError> {
        self.change(
            "delete_branch_if",
            Action::DeleteRef,
            self.on(name),
            Reach::Nothing,
            None,
            || self.view.delete_branch_if(name, expected),
            |_| None,
        )
    }

    /// [`Repository::merge`], as the caller. [`Action::Merge`] on the target
    /// ref, with the source as the target's id. A merge can't be checked
    /// against excepted paths, so any exception refuses it.
    pub fn merge(
        &self,
        source: &str,
        target: &str,
        options: CommitOptions,
    ) -> Result<ObjectId, RepoError> {
        self.commit_as_caller(
            "merge",
            Action::Merge,
            self.on(target).with_id(source),
            Reach::Whole,
            options,
            |options| self.view.merge(source, target, options),
        )
    }

    /// [`Repository::merge_checked`], as the caller, checked as
    /// [`Self::merge`] is.
    pub fn merge_checked(
        &self,
        source: &str,
        target: &str,
        options: CommitOptions,
        allow_deletions: bool,
    ) -> Result<ObjectId, RepoError> {
        self.commit_as_caller(
            "merge_checked",
            Action::Merge,
            self.on(target).with_id(source),
            Reach::Whole,
            options,
            |options| {
                self.view
                    .merge_checked(source, target, options, allow_deletions)
            },
        )
    }

    /// [`Repository::merge_unrelated`], as the caller, checked as
    /// [`Self::merge`] is.
    pub fn merge_unrelated(
        &self,
        source: &str,
        target: &str,
        options: CommitOptions,
    ) -> Result<ObjectId, RepoError> {
        self.commit_as_caller(
            "merge_unrelated",
            Action::Merge,
            self.on(target).with_id(source),
            Reach::Whole,
            options,
            |options| self.view.merge_unrelated(source, target, options),
        )
    }

    /// [`Repository::merge_base`]. [`Action::Read`] on the target ref, with
    /// the source as the target's id.
    pub fn merge_base(&self, source: &str, target: &str) -> Result<ObjectId, RepoError> {
        self.read(
            "merge_base",
            self.on(target).with_id(source),
            Reach::Nothing,
            |_| self.view.merge_base(source, target),
        )
    }

    /// [`Repository::get_json_at_merge_base`], without excepted subtrees.
    /// [`Action::Read`] at the path on the target ref.
    pub fn get_json_at_merge_base(
        &self,
        source: &str,
        target: &str,
        path: &str,
    ) -> Result<Option<serde_json::Value>, RepoError> {
        self.read(
            "get_json_at_merge_base",
            self.on(target).with_id(source).with_path(path),
            Reach::Redacted,
            |permit| {
                Ok(self
                    .view
                    .get_json_at_merge_base(source, target, path)?
                    .map(|v| permit.redact_json(path, v)))
            },
        )
    }

    /// [`Repository::preview_merge`], without excepted keys or conflicts.
    /// [`Action::Read`] on the target ref.
    pub fn preview_merge(&self, source: &str, target: &str) -> Result<MergePreview, RepoError> {
        self.read(
            "preview_merge",
            self.on(target).with_id(source),
            Reach::Redacted,
            |permit| {
                let mut preview = self.view.preview_merge(source, target)?;
                // A top-level key goes when an excepted path is at or under it.
                let hidden = |key: &String| {
                    permit
                        .except
                        .iter()
                        .any(|x| crate::authz::inside(x, &format!("/{key}")))
                };
                preview.added.retain(|k| !hidden(k));
                preview.changed.retain(|k| !hidden(k));
                preview.removed.retain(|k| !hidden(k));
                preview.conflicts.retain(|c| !permit.hides(&c.path));
                Ok(preview)
            },
        )
    }

    /// [`Repository::diff`], without ops under excepted paths.
    /// [`Action::Read`] on `ref_a`, with `ref_b` as the target's id.
    pub fn diff(&self, ref_a: &str, ref_b: &str) -> Result<Vec<DiffOp>, RepoError> {
        self.read(
            "diff",
            self.on(ref_a).with_id(ref_b),
            Reach::Redacted,
            |permit| {
                let mut ops = self.view.diff(ref_a, ref_b)?;
                ops.retain(|op| !permit.hides(&diff_path(op)));
                Ok(ops)
            },
        )
    }

    // -----------------------------------------------------------------------
    // Speculations: the caller's own
    // -----------------------------------------------------------------------

    /// [`Repository::speculate`]. The speculation is this principal's in
    /// this namespace: any handle for the same principal and namespace
    /// reaches it, and no other caller does. [`Action::Speculate`] on the
    /// ref it forks.
    pub fn speculate(
        &self,
        from_ref: &str,
        label: Option<String>,
    ) -> Result<SpecHandle, RepoError> {
        self.change(
            "speculate",
            Action::Speculate,
            self.on(from_ref),
            Reach::Nothing,
            None,
            || self.view.speculate(from_ref, label),
            |_| None,
        )
    }

    /// The target for speculation `handle`, at `path` when given.
    fn spec(&self, handle: SpecHandle, path: Option<&str>) -> Target {
        let target = self.here().with_id(handle.to_string());
        match path {
            Some(path) => target.with_path(path),
            None => target,
        }
    }

    /// [`Repository::spec_get`]. [`Action::Read`] at the path in the
    /// speculation, refused as [`Self::get`] is.
    pub fn spec_get(&self, handle: SpecHandle, path: &str) -> Result<Object, RepoError> {
        self.read(
            "spec_get",
            self.spec(handle, Some(path)),
            Reach::Whole,
            |_| self.view.spec_get(handle, path),
        )
    }

    /// [`Repository::spec_set`]. [`Action::Speculate`] at the path.
    pub fn spec_set(
        &self,
        handle: SpecHandle,
        path: &str,
        value: &Object,
    ) -> Result<(), RepoError> {
        self.change(
            "spec_set",
            Action::Speculate,
            self.spec(handle, Some(path)),
            Reach::Whole,
            None,
            || self.view.spec_set(handle, path, value),
            |_| None,
        )
    }

    /// [`Repository::spec_set_json`]. [`Action::Speculate`] at the path.
    pub fn spec_set_json(
        &self,
        handle: SpecHandle,
        path: &str,
        value: &serde_json::Value,
    ) -> Result<(), RepoError> {
        self.change(
            "spec_set_json",
            Action::Speculate,
            self.spec(handle, Some(path)),
            Reach::Whole,
            None,
            || self.view.spec_set_json(handle, path, value),
            |_| None,
        )
    }

    /// [`Repository::spec_delete`]. [`Action::Speculate`] at the path.
    pub fn spec_delete(&self, handle: SpecHandle, path: &str) -> Result<(), RepoError> {
        self.change(
            "spec_delete",
            Action::Speculate,
            self.spec(handle, Some(path)),
            Reach::Whole,
            None,
            || self.view.spec_delete(handle, path),
            |_| None,
        )
    }

    /// [`Repository::compare_speculations`], without ops under excepted
    /// paths. [`Action::Read`] in the namespace, with the handles as the
    /// target's id.
    pub fn compare_speculations(
        &self,
        handles: &[SpecHandle],
    ) -> Result<SpecComparison, RepoError> {
        let ids: Vec<String> = handles.iter().map(SpecHandle::to_string).collect();
        self.read(
            "compare_speculations",
            self.here().with_id(ids.join(",")),
            Reach::Redacted,
            |permit| {
                let mut comparison = self.view.compare_speculations(handles)?;
                for entry in &mut comparison.entries {
                    entry
                        .diff_from_base
                        .retain(|op| !permit.hides(&diff_path(op)));
                }
                Ok(comparison)
            },
        )
    }

    /// [`Repository::commit_speculation`], as the caller. [`Action::Write`]
    /// with the handle as the target's id. Each of the speculation's writes
    /// was checked at its path when it was made.
    pub fn commit_speculation(
        &self,
        handle: SpecHandle,
        options: CommitOptions,
    ) -> Result<ObjectId, RepoError> {
        self.commit_as_caller(
            "commit_speculation",
            Action::Write,
            self.spec(handle, None),
            Reach::Nothing,
            options,
            |options| self.view.commit_speculation(handle, options),
        )
    }

    /// [`Repository::commit_speculation_cas`], as the caller, checked as
    /// [`Self::commit_speculation`] is.
    pub fn commit_speculation_cas(
        &self,
        handle: SpecHandle,
        expected_head: ObjectId,
        options: CommitOptions,
    ) -> Result<ObjectId, RepoError> {
        self.commit_as_caller(
            "commit_speculation_cas",
            Action::Write,
            self.spec(handle, None),
            Reach::Nothing,
            options,
            |options| {
                self.view
                    .commit_speculation_cas(handle, expected_head, options)
            },
        )
    }

    /// [`Repository::discard_speculation`]. [`Action::Speculate`] with the
    /// handle as the target's id.
    pub fn discard_speculation(&self, handle: SpecHandle) -> Result<(), RepoError> {
        self.change(
            "discard_speculation",
            Action::Speculate,
            self.spec(handle, None),
            Reach::Nothing,
            None,
            || self.view.discard_speculation(handle),
            |_| None,
        )
    }

    /// [`Repository::list_speculations`]: the caller's own.
    /// [`Action::Read`] in the namespace.
    pub fn list_speculations(&self) -> Result<Vec<(SpecHandle, Option<String>)>, RepoError> {
        self.read("list_speculations", self.here(), Reach::Nothing, |_| {
            Ok(self.view.list_speculations())
        })
    }

    // -----------------------------------------------------------------------
    // History
    // -----------------------------------------------------------------------

    /// [`Repository::log`]. [`Action::Read`] on the ref.
    pub fn log(&self, ref_name: &str, limit: usize) -> Result<Vec<Commit>, RepoError> {
        self.read("log", self.on(ref_name), Reach::Nothing, |_| {
            self.view.log(ref_name, limit)
        })
    }

    /// [`Repository::log_dag`]. [`Action::Read`] on the ref.
    pub fn log_dag(&self, ref_name: &str, limit: usize) -> Result<CommitWalk, RepoError> {
        self.read("log_dag", self.on(ref_name), Reach::Nothing, |_| {
            self.view.log_dag(ref_name, limit)
        })
    }

    /// [`Repository::get_commit`], for a commit this namespace's refs reach
    /// or reached, else `None`. [`Action::Read`] with the commit as the
    /// target's id; a commit of another namespace's needs
    /// [`Action::ReadAcross`] too.
    pub fn get_commit(&self, id: &ObjectId) -> Result<Option<Commit>, RepoError> {
        self.read(
            "get_commit",
            self.here().with_id(id.to_string()),
            Reach::Nothing,
            |_| {
                if !self.view.caller_reads_commit(id)? {
                    return Ok(None);
                }
                self.view.get_commit(id)
            },
        )
    }

    /// [`Repository::commit_trace`], for a commit [`Self::get_commit`]
    /// returns, else `None`. [`Action::Read`] with the commit as the target's
    /// id, and [`Action::ReadAcross`] as for [`Self::get_commit`].
    pub fn commit_trace(&self, commit_id: &ObjectId) -> Result<Option<CommitTrace>, RepoError> {
        self.read(
            "commit_trace",
            self.here().with_id(commit_id.to_string()),
            Reach::Nothing,
            |_| {
                if !self.view.caller_reads_commit(commit_id)? {
                    return Ok(None);
                }
                self.view.commit_trace(commit_id)
            },
        )
    }

    /// [`Repository::query_commits`]. [`Action::Read`] on the ref.
    pub fn query_commits(
        &self,
        ref_name: &str,
        filters: &QueryFilters,
        limit: usize,
    ) -> Result<Vec<Commit>, RepoError> {
        self.read("query_commits", self.on(ref_name), Reach::Nothing, |_| {
            self.view.query_commits(ref_name, filters, limit)
        })
    }

    /// [`Repository::query_commits_paged`]. [`Action::Read`] on the ref.
    pub fn query_commits_paged(
        &self,
        ref_name: &str,
        filters: &QueryFilters,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Commit>, RepoError> {
        self.read(
            "query_commits_paged",
            self.on(ref_name),
            Reach::Nothing,
            |_| {
                self.view
                    .query_commits_paged(ref_name, filters, limit, offset)
            },
        )
    }

    /// [`Repository::blame`]. [`Action::Read`] at the path.
    pub fn blame(&self, ref_name: &str, path: &str) -> Result<BlameEntry, RepoError> {
        self.read(
            "blame",
            self.on(ref_name).with_path(path),
            Reach::Redacted,
            |_| self.view.blame(ref_name, path),
        )
    }

    /// [`Repository::blame_with_trace`]. [`Action::Read`] at the path.
    pub fn blame_with_trace(
        &self,
        ref_name: &str,
        path: &str,
    ) -> Result<(BlameEntry, Option<CommitTrace>), RepoError> {
        self.read(
            "blame_with_trace",
            self.on(ref_name).with_path(path),
            Reach::Redacted,
            |_| self.view.blame_with_trace(ref_name, path),
        )
    }

    /// [`Repository::commit_graph`]. [`Action::Read`] on the ref.
    pub fn commit_graph(
        &self,
        ref_name: &str,
        depth: usize,
    ) -> Result<Vec<serde_json::Value>, RepoError> {
        self.read("commit_graph", self.on(ref_name), Reach::Nothing, |_| {
            self.view.commit_graph(ref_name, depth)
        })
    }

    /// [`Repository::intent_tree`]. [`Action::Read`] on the ref.
    pub fn intent_tree(
        &self,
        ref_name: &str,
        root_commit_id: Option<&str>,
    ) -> Result<serde_json::Value, RepoError> {
        self.read("intent_tree", self.on(ref_name), Reach::Nothing, |_| {
            self.view.intent_tree(ref_name, root_commit_id)
        })
    }

    // -----------------------------------------------------------------------
    // Epochs: control-ref commits as the caller
    // -----------------------------------------------------------------------

    /// [`Repository::create_epoch_with_context`] in this namespace.
    /// [`Action::Epoch`] with the epoch as the target's id.
    pub fn create_epoch(
        &self,
        id: &str,
        description: &str,
        root_intents: Vec<String>,
    ) -> Result<Epoch, RepoError> {
        self.change(
            "create_epoch",
            Action::Epoch,
            self.here().with_id(id),
            Reach::Nothing,
            None,
            || {
                self.view
                    .create_epoch_with_context(id, description, root_intents, self.context())
            },
            |_| None,
        )
    }

    /// [`Repository::create_epoch_scoped_with_context`] in this namespace.
    /// [`Action::Epoch`] with the epoch as the target's id.
    pub fn create_epoch_scoped(
        &self,
        id: &str,
        description: &str,
        root_intents: Vec<String>,
        scope: EpochScope,
    ) -> Result<Epoch, RepoError> {
        self.change(
            "create_epoch_scoped",
            Action::Epoch,
            self.here().with_id(id),
            Reach::Nothing,
            None,
            || {
                self.view.create_epoch_scoped_with_context(
                    id,
                    description,
                    root_intents,
                    scope,
                    self.context(),
                )
            },
            |_| None,
        )
    }

    /// [`Repository::seal_epoch_with_context`], for an epoch of this
    /// namespace. [`Action::Epoch`] with the epoch as the target's id.
    pub fn seal_epoch(&self, id: &str, summary: &str) -> Result<(), RepoError> {
        self.change(
            "seal_epoch",
            Action::Epoch,
            self.here().with_id(id),
            Reach::Nothing,
            None,
            || {
                self.epoch_here(id)?;
                self.view
                    .seal_epoch_with_context(id, summary, self.context())
            },
            |_| None,
        )
    }

    /// [`Repository::archive_epoch_with_context`], for an epoch of this
    /// namespace. [`Action::Epoch`] with the epoch as the target's id.
    pub fn archive_epoch(&self, id: &str) -> Result<(), RepoError> {
        self.change(
            "archive_epoch",
            Action::Epoch,
            self.here().with_id(id),
            Reach::Nothing,
            None,
            || {
                self.epoch_here(id)?;
                self.view.archive_epoch_with_context(id, self.context())
            },
            |_| None,
        )
    }

    /// [`Repository::list_epochs`]: those of this namespace.
    /// [`Action::Read`] in the namespace.
    pub fn list_epochs(&self) -> Result<Vec<EpochEntry>, RepoError> {
        self.read("list_epochs", self.here(), Reach::Nothing, |_| {
            self.view.list_epochs()
        })
    }

    /// [`Repository::get_epoch`], for an epoch of this namespace. Another
    /// namespace's reads as not found. [`Action::Read`] with the epoch as
    /// the target's id.
    pub fn get_epoch(&self, id: &str) -> Result<Epoch, RepoError> {
        self.read("get_epoch", self.here().with_id(id), Reach::Nothing, |_| {
            self.epoch_here(id)
        })
    }

    /// [`Repository::export_epoch`], for an epoch of this namespace.
    /// [`Action::Read`] with the epoch as the target's id.
    pub fn export_epoch(&self, id: &str) -> Result<serde_json::Value, RepoError> {
        self.read(
            "export_epoch",
            self.here().with_id(id),
            Reach::Nothing,
            |_| {
                self.epoch_here(id)?;
                self.view.export_epoch(id)
            },
        )
    }

    /// The epoch `id`, if it's this namespace's: one [`Self::list_epochs`]
    /// lists. Another namespace's reads as not found, as a missing one does.
    fn epoch_here(&self, id: &str) -> Result<Epoch, RepoError> {
        let epoch = self.view.get_epoch(id)?;
        if epoch.namespace.as_deref() != Some(self.namespace().as_str()) {
            return Err(RepoError::RefNotFound(format!("epoch not found: {id}")));
        }
        Ok(epoch)
    }

    // -----------------------------------------------------------------------
    // Taints, quarantines and watches: as the caller
    // -----------------------------------------------------------------------

    /// [`Repository::taint_with_context`]. [`Action::Taint`] at the path.
    pub fn taint(
        &self,
        ref_name: &str,
        path: &str,
        params: TaintParams,
    ) -> Result<String, RepoError> {
        self.change(
            "taint",
            Action::Taint,
            self.on(ref_name).with_path(path),
            Reach::Redacted,
            None,
            || {
                self.view
                    .taint_with_context(ref_name, path, params, self.context())
            },
            |_| None,
        )
    }

    /// [`Repository::untaint_with_context`], for a taint of this namespace,
    /// else a store-wide one. [`Action::Taint`] at the path, with the taint's
    /// name as the target's id, or [`Action::Admin`] for a store-wide taint,
    /// which applies in every namespace (DESIGN.md Plan F t-011).
    pub fn untaint(
        &self,
        ref_name: &str,
        path: &str,
        taint_name: &str,
        params: UntaintParams,
    ) -> Result<(), RepoError> {
        self.change(
            "untaint",
            self.resolving(path, taint_name, TaintKind::Taint),
            self.on(ref_name).with_path(path).with_id(taint_name),
            Reach::Redacted,
            None,
            || {
                self.view
                    .untaint_with_context(ref_name, path, taint_name, params, self.context())
            },
            |_| None,
        )
    }

    /// [`Repository::quarantine_with_context`]. [`Action::Taint`] at the
    /// path.
    pub fn quarantine(
        &self,
        ref_name: &str,
        path: &str,
        params: QuarantineParams,
    ) -> Result<String, RepoError> {
        self.change(
            "quarantine",
            Action::Taint,
            self.on(ref_name).with_path(path),
            Reach::Redacted,
            None,
            || {
                self.view
                    .quarantine_with_context(ref_name, path, params, self.context())
            },
            |_| None,
        )
    }

    /// [`Repository::unquarantine_with_context`], for a quarantine of this
    /// namespace, else a store-wide one. [`Action::Taint`] at the path, with
    /// the quarantine's name as the target's id, or [`Action::Admin`] for a
    /// store-wide one.
    pub fn unquarantine(
        &self,
        ref_name: &str,
        path: &str,
        taint_name: &str,
        params: UnquarantineParams,
    ) -> Result<(), RepoError> {
        self.change(
            "unquarantine",
            self.resolving(path, taint_name, TaintKind::Quarantine),
            self.on(ref_name).with_path(path).with_id(taint_name),
            Reach::Redacted,
            None,
            || {
                self.view.unquarantine_with_context(
                    ref_name,
                    path,
                    taint_name,
                    params,
                    self.context(),
                )
            },
            |_| None,
        )
    }

    /// [`Repository::watch_path_with_context`]. [`Action::Taint`] at the
    /// path.
    pub fn watch_path(
        &self,
        ref_name: &str,
        path: &str,
        params: WatchParams,
    ) -> Result<String, RepoError> {
        self.change(
            "watch_path",
            Action::Taint,
            self.on(ref_name).with_path(path),
            Reach::Redacted,
            None,
            || {
                self.view
                    .watch_path_with_context(ref_name, path, params, self.context())
            },
            |_| None,
        )
    }

    /// [`Repository::unwatch_with_context`], for a watch of this namespace,
    /// else a store-wide one. [`Action::Taint`] at the path, with the watch's
    /// name as the target's id, or [`Action::Admin`] for a store-wide one.
    pub fn unwatch(
        &self,
        ref_name: &str,
        path: &str,
        watch_name: &str,
        params: UnwatchParams,
    ) -> Result<(), RepoError> {
        self.change(
            "unwatch",
            self.resolving(path, watch_name, TaintKind::Watch),
            self.on(ref_name).with_path(path).with_id(watch_name),
            Reach::Redacted,
            None,
            || {
                self.view
                    .unwatch_with_context(ref_name, path, watch_name, params, self.context())
            },
            |_| None,
        )
    }

    /// The action resolving the `kind` taint named `name` on `path` is:
    /// [`Action::Taint`] for this namespace's, [`Action::Admin`] for a
    /// store-wide one, which applies in every namespace (DESIGN.md Plan F
    /// t-011). One that isn't there is [`Action::Taint`], and the operation
    /// reports it missing once allowed.
    fn resolving(&self, path: &str, name: &str, kind: TaintKind) -> Action {
        match self.view.taint_to_resolve(path, name, kind) {
            Ok(Some(taint)) if taint.namespace.is_none() => Action::Admin,
            _ => Action::Taint,
        }
    }

    /// [`Repository::get_taint`], or `None` for one under an excepted
    /// path. [`Action::Read`] with the taint as the target's id.
    pub fn get_taint(&self, id: &str) -> Result<Option<Taint>, RepoError> {
        self.read(
            "get_taint",
            self.here().with_id(id),
            Reach::Nothing,
            |permit| Ok(self.view.get_taint(id)?.filter(|t| !permit.hides(&t.path))),
        )
    }

    /// [`Repository::list_taints`], without those under excepted paths.
    /// [`Action::Read`] at the prefix, when given.
    pub fn list_taints(
        &self,
        path_prefix: Option<&str>,
        kind: Option<TaintKind>,
        include_resolved: bool,
    ) -> Result<Vec<Taint>, RepoError> {
        let target = match path_prefix {
            Some(prefix) => self.here().with_path(prefix),
            None => self.here(),
        };
        self.read("list_taints", target, Reach::Redacted, |permit| {
            let mut taints = self.view.list_taints(path_prefix, kind, include_resolved)?;
            taints.retain(|t| !permit.hides(&t.path));
            Ok(taints)
        })
    }

    /// [`Repository::check_taint`] for the caller's agent. [`Action::Read`]
    /// at the path.
    pub fn check_taint(&self, path: &str, confidence: f64) -> Result<TaintCheck, RepoError> {
        self.read(
            "check_taint",
            self.here().with_path(path),
            Reach::Redacted,
            |_| {
                self.view
                    .check_taint(path, &self.context().agent_id, confidence)
            },
        )
    }

    // -----------------------------------------------------------------------
    // Reminders and sessions
    // -----------------------------------------------------------------------

    /// A [`ReminderStore`] for the caller. Each of its operations is checked
    /// and recorded: [`Action::Reminder`] for a change and [`Action::Read`]
    /// for a read, with the reminder as the target's id. Its writes commit
    /// to the control ref as the caller.
    pub fn reminders(&self) -> ScopedReminders {
        ScopedReminders {
            scoped: self.clone(),
            store: ContextReminderStore::new(Arc::clone(&self.view), self.context().clone()),
        }
    }

    /// Start a session for the caller's agent on `working_branch`, scoped to
    /// this namespace. Params naming another namespace are refused.
    /// [`Action::Session`] on the branch.
    pub fn create_session(
        &self,
        working_branch: &str,
        params: CreateSessionParams,
    ) -> Result<Session, RepoError> {
        if params
            .scope_namespace
            .as_ref()
            .is_some_and(|ns| ns != self.namespace())
        {
            return Err(RepoError::InvalidOperation(format!(
                "a handle's sessions are scoped to its namespace, '{}'",
                self.namespace().as_str()
            )));
        }
        self.change(
            "create_session",
            Action::Session,
            self.on(working_branch),
            Reach::Nothing,
            None,
            || {
                let head = self.view.head(working_branch)?;
                self.view
                    .sessions()
                    .create(
                        &self.context().agent_id,
                        working_branch,
                        head,
                        CreateSessionParams {
                            scope_namespace: Some(self.namespace().clone()),
                            ..params
                        },
                    )
                    .map_err(session_error)
            },
            |_| None,
        )
    }

    /// The session `id`, if it is scoped to this namespace.
    /// [`Action::Session`] with the session as the target's id.
    pub fn get_session(&self, id: &str) -> Result<Option<Session>, RepoError> {
        self.look(
            "get_session",
            Action::Session,
            self.here().with_id(id),
            Reach::Nothing,
            None,
            |_| self.session_here(id),
        )
    }

    /// End the session `id`, if it is scoped to this namespace.
    /// [`Action::Session`] with the session as the target's id.
    pub fn end_session(&self, id: &str, status: SessionStatus) -> Result<(), RepoError> {
        self.change(
            "end_session",
            Action::Session,
            self.here().with_id(id),
            Reach::Nothing,
            None,
            || {
                if self.session_here(id)?.is_none() {
                    return Err(RepoError::InvalidOperation(format!(
                        "session not found: {id}"
                    )));
                }
                self.view.sessions().end(id, status).map_err(session_error)
            },
            |_| None,
        )
    }

    fn session_here(&self, id: &str) -> Result<Option<Session>, RepoError> {
        Ok(self
            .view
            .sessions()
            .get(id)
            .map_err(session_error)?
            .filter(|s| s.scope_namespace.as_ref() == Some(self.namespace())))
    }

    // -----------------------------------------------------------------------
    // Store-wide work: Action::Admin
    // -----------------------------------------------------------------------

    /// [`Repository::create_namespace`]. [`Action::Admin`] in the new
    /// namespace.
    pub fn create_namespace(&self, name: &str) -> Result<(), RepoError> {
        let ns = Namespace::new(name).map_err(|e| RepoError::InvalidOperation(e.to_string()))?;
        self.change(
            "create_namespace",
            Action::Admin,
            Target::new(ns),
            Reach::Nothing,
            None,
            || self.view.create_namespace(name),
            |_| None,
        )
    }

    /// [`Repository::list_namespaces`]. [`Action::Admin`].
    pub fn list_namespaces(&self) -> Result<Vec<Namespace>, RepoError> {
        self.look(
            "list_namespaces",
            Action::Admin,
            self.here(),
            Reach::Nothing,
            None,
            |_| self.view.list_namespaces(),
        )
    }

    /// [`Repository::delete_namespace`]. [`Action::Admin`] in the namespace
    /// deleted.
    pub fn delete_namespace(&self, name: &str) -> Result<bool, RepoError> {
        let ns = Namespace::new(name).map_err(|e| RepoError::InvalidOperation(e.to_string()))?;
        self.change(
            "delete_namespace",
            Action::Admin,
            Target::new(ns),
            Reach::Nothing,
            None,
            || self.view.delete_namespace(name),
            |_| None,
        )
    }

    /// [`Repository::stats`]. [`Action::Read`] on the ref. It lists paths,
    /// so any exception refuses it.
    pub fn stats(&self, ref_name: &str) -> Result<serde_json::Value, RepoError> {
        self.read("stats", self.on(ref_name), Reach::Whole, |_| {
            self.view.stats(ref_name)
        })
    }

    /// [`Repository::extract_history`]. [`Action::Admin`].
    pub fn extract_history(&self, batch_size: usize) -> Result<HistoryExtractReport, RepoError> {
        self.change(
            "extract_history",
            Action::Admin,
            self.here(),
            Reach::Nothing,
            None,
            || self.view.extract_history(batch_size),
            |_| None,
        )
    }

    /// [`Repository::history_report`] for this namespace: the commits the
    /// history rollups attribute to it. [`Action::Read`] in the namespace,
    /// or [`Action::Admin`] with `store`, whose store shape covers the whole
    /// store.
    pub fn history_report(
        &self,
        velocity_by: &str,
        milestone_limit: usize,
        refresh: bool,
        store: bool,
    ) -> Result<serde_json::Value, RepoError> {
        let action = if store { Action::Admin } else { Action::Read };
        self.look(
            "history_report",
            action,
            self.here(),
            Reach::Nothing,
            None,
            |_| {
                self.view.history_report(
                    Some(self.namespace().as_str()),
                    velocity_by,
                    milestone_limit,
                    refresh,
                    store,
                )
            },
        )
    }

    /// [`Repository::gc_dry_run`]. [`Action::Admin`].
    pub fn gc_dry_run(&self) -> Result<serde_json::Value, RepoError> {
        self.look(
            "gc_dry_run",
            Action::Admin,
            self.here(),
            Reach::Nothing,
            None,
            |_| self.view.gc_dry_run(),
        )
    }

    /// [`Repository::gc_sweep`]. [`Action::Admin`].
    pub fn gc_sweep(
        &self,
        policy: RetentionPolicy,
        mutate: bool,
        vacuum: bool,
    ) -> Result<serde_json::Value, RepoError> {
        self.change(
            "gc_sweep",
            Action::Admin,
            self.here(),
            Reach::Nothing,
            None,
            || self.view.gc_sweep(policy, mutate, vacuum),
            |_| None,
        )
    }

    /// [`Repository::gc_vacuum`]. [`Action::Admin`].
    pub fn gc_vacuum(&self) -> Result<serde_json::Value, RepoError> {
        self.change(
            "gc_vacuum",
            Action::Admin,
            self.here(),
            Reach::Nothing,
            None,
            || self.view.gc_vacuum(),
            |_| None,
        )
    }
}

/// A [`ReminderStore`] for one caller, from [`ScopedRepo::reminders`]. Each
/// operation goes through the handle's choke point. Writes commit to the
/// control ref as the caller.
#[derive(Clone)]
pub struct ScopedReminders {
    scoped: ScopedRepo,
    store: ContextReminderStore,
}

impl std::fmt::Debug for ScopedReminders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScopedReminders")
            .field("context", self.scoped.context())
            .finish_non_exhaustive()
    }
}

impl ScopedReminders {
    fn read<T>(
        &self,
        operation: &'static str,
        id: Option<&str>,
        run: impl FnOnce() -> Result<T, ReminderError>,
    ) -> Result<T, ReminderError> {
        let target = match id {
            Some(id) => self.scoped.here().with_id(id),
            None => self.scoped.here(),
        };
        self.scoped
            .read(operation, target, Reach::Nothing, |_| Ok(()))?;
        run()
    }

    fn change<T>(
        &self,
        operation: &'static str,
        action: Action,
        id: &str,
        run: impl FnOnce() -> Result<T, ReminderError>,
    ) -> Result<T, ReminderError> {
        // The choke point records failures by `RepoError` code; the caller
        // gets the store's own error back.
        let mut failure = None;
        let result = self.scoped.change(
            operation,
            action,
            self.scoped.here().with_id(id),
            Reach::Nothing,
            None,
            || {
                run().map_err(|e| {
                    let recorded = RepoError::InvalidOperation(e.to_string());
                    failure = Some(e);
                    recorded
                })
            },
            |_| None,
        );
        match (result, failure) {
            (Ok(value), _) => Ok(value),
            (Err(_), Some(original)) => Err(original),
            (Err(refused), None) => Err(refused.into()),
        }
    }

    /// The reminder `id`, if this handle sees it: it's this namespace's or
    /// store-wide (DESIGN.md Plan F t-011). Another namespace's reads as
    /// missing.
    fn visible(&self, id: &str) -> Result<Option<Reminder>, ReminderError> {
        let namespace = self.scoped.namespace().as_str();
        Ok(self.store.get(id)?.filter(|r| r.visible_in(namespace)))
    }

    /// The action changing `existing` is: [`Action::Reminder`] for this
    /// namespace's, [`Action::Admin`] for a store-wide one, which every
    /// namespace sees. One that isn't there is [`Action::Reminder`].
    fn changing(existing: Option<&Reminder>) -> Action {
        match existing {
            Some(r) if r.namespace.is_none() => Action::Admin,
            _ => Action::Reminder,
        }
    }

    /// `reminder` as an update of `existing` writes it: in the namespace
    /// `existing` has, whatever `reminder` says, so an update can't move a
    /// reminder to another namespace or make it store-wide.
    fn kept_in(existing: &Reminder, reminder: &Reminder) -> Reminder {
        Reminder {
            namespace: existing.namespace.clone(),
            ..reminder.clone()
        }
    }
}

/// A handle's reminders are its namespace's, and it sees the store-wide ones
/// too (DESIGN.md Plan F t-011). Another namespace's read as missing.
/// Changing a store-wide one is [`Action::Admin`].
impl ReminderStore for ScopedReminders {
    /// Saves `reminder` in this namespace. One naming another namespace is
    /// refused: a handle can't make another namespace's reminders, or a
    /// store-wide one.
    fn save(&self, reminder: &Reminder) -> Result<(), ReminderError> {
        let namespace = self.scoped.namespace().as_str();
        let reminder = match reminder.namespace.as_deref() {
            None => Reminder {
                namespace: Some(namespace.to_string()),
                ..reminder.clone()
            },
            Some(ns) if ns == namespace => reminder.clone(),
            Some(ns) => {
                return Err(ReminderError::Store(format!(
                    "a handle's reminders are in its namespace, '{namespace}', not '{ns}'"
                )));
            }
        };
        self.change("reminders.save", Action::Reminder, &reminder.id, || {
            self.store.save(&reminder)
        })
    }

    fn get(&self, id: &str) -> Result<Option<Reminder>, ReminderError> {
        self.read("reminders.get", Some(id), || self.visible(id))
    }

    fn update(&self, reminder: &Reminder) -> Result<(), ReminderError> {
        let existing = self.visible(&reminder.id)?;
        self.change(
            "reminders.update",
            Self::changing(existing.as_ref()),
            &reminder.id,
            || match &existing {
                Some(existing) => self.store.update(&Self::kept_in(existing, reminder)),
                None => Err(ReminderError::NotFound(reminder.id.clone())),
            },
        )
    }

    fn update_if_unchanged(
        &self,
        expected: &Reminder,
        new: &Reminder,
    ) -> Result<bool, ReminderError> {
        let existing = self.visible(&new.id)?;
        self.change(
            "reminders.update_if_unchanged",
            Self::changing(existing.as_ref()),
            &new.id,
            || match &existing {
                Some(existing) => self
                    .store
                    .update_if_unchanged(expected, &Self::kept_in(existing, new)),
                None => Err(ReminderError::NotFound(new.id.clone())),
            },
        )
    }

    fn delete(&self, id: &str) -> Result<bool, ReminderError> {
        let existing = self.visible(id)?;
        self.change(
            "reminders.delete",
            Self::changing(existing.as_ref()),
            id,
            || match existing {
                Some(_) => self.store.delete(id),
                None => Ok(false),
            },
        )
    }

    /// This namespace's reminders and the store-wide ones.
    fn list(&self, filter: &ReminderFilter) -> Result<Vec<Reminder>, ReminderError> {
        let namespace = self.scoped.namespace().as_str();
        self.read("reminders.list", None, || {
            let mut reminders = self.store.list(filter)?;
            reminders.retain(|r| r.visible_in(namespace));
            Ok(reminders)
        })
    }
}
