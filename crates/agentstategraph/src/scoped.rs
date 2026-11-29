//! `ScopedRepo`: one caller's handle on a repository (DESIGN.md Plan F t-001).
//!
//! A host that serves many users, agents and stores from one process builds
//! a [`CallContext`] from what it has verified and calls
//! [`Repository::scoped`]:
//!
//! ```ignore
//! let ctx = CallContext::new("agent/a")
//!     .with_principal("human/alice")
//!     .with_namespace(Namespace::new("team-a")?)
//!     .with_session(session_id);
//! let scoped = repo.scoped(ctx)?;
//! scoped.set_json("main", "/x", &json!(1), scoped.commit_options(IntentCategory::Refine, "x"))?;
//! ```
//!
//! Every operation acts in the context's namespace and joins its commits to
//! the context's session and epoch. Every commit records the context's
//! agent, principal, delegation chain and device, whatever the
//! [`CommitOptions`] passed in name: only their intent, reasoning,
//! confidence and tool calls are the call's. The taint check sees the
//! context's agent too, so a call can't name another to get past a taint.
//! Taints, epochs and reminders commit to the control ref as the caller.
//!
//! A `ScopedRepo` is cheap: it shares the repository's storage and
//! speculations. Make one per call, or keep one per caller. It is `Send` and
//! `Sync`, and holds no borrow of the repository.
//!
//! What it doesn't do yet: authorize (Plan F t-002), or keep reads by commit
//! id from reaching other namespaces (t-005). Store-wide operations (GC,
//! history extraction, namespaces, sync) stay on [`Repository`].

use std::sync::Arc;

use agentstategraph_core::{
    BlameEntry, Commit, DiffOp, Epoch, EpochEntry, EpochScope, Intent, IntentCategory, Namespace,
    Object, ObjectId, QueryFilters,
};
use agentstategraph_storage::{CommitTrace, CommitWalk};
use agentstategraph_taint::{
    QuarantineParams, Taint, TaintCheck, TaintKind, TaintParams, UnquarantineParams, UntaintParams,
    UnwatchParams, WatchParams,
};

use crate::context::CallContext;
use crate::repo::{CommitOptions, ContextReminderStore, MergePreview, RepoError, Repository};
use crate::speculation::{SpecComparison, SpecHandle};

/// One caller's handle on a [`Repository`], made by [`Repository::scoped`].
/// See the [module docs](self).
#[derive(Clone)]
pub struct ScopedRepo {
    /// A view of the repository that works in the caller's namespace,
    /// session and epoch, and stamps its commits with the caller.
    view: Arc<Repository>,
}

impl std::fmt::Debug for ScopedRepo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScopedRepo")
            .field("context", self.context())
            .field("namespace", self.namespace())
            .finish_non_exhaustive()
    }
}

impl ScopedRepo {
    pub(crate) fn new(view: Arc<Repository>) -> Self {
        debug_assert!(view.call_context().is_some(), "a scoped view has a caller");
        Self { view }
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

    /// The caller, once its delegation is checked to still hold.
    fn caller(&self) -> Result<&CallContext, RepoError> {
        let ctx = self.context();
        ctx.check_delegation(chrono::Utc::now())?;
        Ok(ctx)
    }

    /// `options` as the caller's. Done on the way in, so the checks a write
    /// runs before it commits (the taint hook) see the caller too.
    fn stamp(&self, options: CommitOptions) -> Result<CommitOptions, RepoError> {
        Ok(self.caller()?.stamp(options))
    }

    // -----------------------------------------------------------------------
    // State
    // -----------------------------------------------------------------------

    /// [`Repository::init`] in this namespace: create it and its `main` if
    /// they don't exist.
    pub fn init(&self) -> Result<ObjectId, RepoError> {
        self.view.init()
    }

    /// [`Repository::get`].
    pub fn get(&self, ref_name: &str, path: &str) -> Result<Object, RepoError> {
        self.view.get(ref_name, path)
    }

    /// [`Repository::get_json`].
    pub fn get_json(&self, ref_name: &str, path: &str) -> Result<serde_json::Value, RepoError> {
        self.view.get_json(ref_name, path)
    }

    /// [`Repository::get_json_many`].
    pub fn get_json_many(
        &self,
        ref_name: &str,
        paths: &[&str],
    ) -> Result<Vec<Option<serde_json::Value>>, RepoError> {
        self.view.get_json_many(ref_name, paths)
    }

    /// [`Repository::get_json_capped`].
    pub fn get_json_capped(
        &self,
        ref_name: &str,
        path: &str,
        max_depth: usize,
    ) -> Result<serde_json::Value, RepoError> {
        self.view.get_json_capped(ref_name, path, max_depth)
    }

    /// [`Repository::get_with_intent`].
    pub fn get_with_intent(
        &self,
        ref_name: &str,
        path: &str,
        intent: &Intent,
    ) -> Result<Object, RepoError> {
        self.view.get_with_intent(ref_name, path, intent)
    }

    /// [`Repository::get_json_with_intent`].
    pub fn get_json_with_intent(
        &self,
        ref_name: &str,
        path: &str,
        intent: &Intent,
    ) -> Result<serde_json::Value, RepoError> {
        self.view.get_json_with_intent(ref_name, path, intent)
    }

    /// [`Repository::list_paths`].
    pub fn list_paths(
        &self,
        ref_name: &str,
        prefix: &str,
        max_depth: Option<usize>,
    ) -> Result<Vec<String>, RepoError> {
        self.view.list_paths(ref_name, prefix, max_depth)
    }

    /// [`Repository::get_tree`].
    pub fn get_tree(&self, ref_name: &str, prefix: &str) -> Result<serde_json::Value, RepoError> {
        self.view.get_tree(ref_name, prefix)
    }

    /// [`Repository::search_values`].
    pub fn search_values(
        &self,
        ref_name: &str,
        query: &str,
        max_results: Option<usize>,
    ) -> Result<Vec<(String, String)>, RepoError> {
        self.view.search_values(ref_name, query, max_results)
    }

    /// [`Repository::set`], as the caller.
    pub fn set(
        &self,
        ref_name: &str,
        path: &str,
        value: &Object,
        options: CommitOptions,
    ) -> Result<ObjectId, RepoError> {
        self.view.set(ref_name, path, value, self.stamp(options)?)
    }

    /// [`Repository::set_json`], as the caller.
    pub fn set_json(
        &self,
        ref_name: &str,
        path: &str,
        value: &serde_json::Value,
        options: CommitOptions,
    ) -> Result<ObjectId, RepoError> {
        self.view
            .set_json(ref_name, path, value, self.stamp(options)?)
    }

    /// [`Repository::set_json_cas`], as the caller.
    pub fn set_json_cas(
        &self,
        ref_name: &str,
        expected_head: ObjectId,
        path: &str,
        value: &serde_json::Value,
        options: CommitOptions,
    ) -> Result<ObjectId, RepoError> {
        self.view
            .set_json_cas(ref_name, expected_head, path, value, self.stamp(options)?)
    }

    /// [`Repository::delete`], as the caller.
    pub fn delete(
        &self,
        ref_name: &str,
        path: &str,
        options: CommitOptions,
    ) -> Result<ObjectId, RepoError> {
        self.view.delete(ref_name, path, self.stamp(options)?)
    }

    // -----------------------------------------------------------------------
    // Branches and merges
    // -----------------------------------------------------------------------

    /// [`Repository::head`].
    pub fn head(&self, ref_name: &str) -> Result<ObjectId, RepoError> {
        self.view.head(ref_name)
    }

    /// [`Repository::list_branches`].
    pub fn list_branches(
        &self,
        prefix: Option<&str>,
    ) -> Result<Vec<(String, ObjectId)>, RepoError> {
        self.view.list_branches(prefix)
    }

    /// [`Repository::branch`].
    pub fn branch(&self, name: &str, from: &str) -> Result<ObjectId, RepoError> {
        self.caller()?;
        self.view.branch(name, from)
    }

    /// [`Repository::delete_branch`].
    pub fn delete_branch(&self, name: &str) -> Result<bool, RepoError> {
        self.caller()?;
        self.view.delete_branch(name)
    }

    /// [`Repository::delete_branch_if`].
    pub fn delete_branch_if(&self, name: &str, expected: ObjectId) -> Result<bool, RepoError> {
        self.caller()?;
        self.view.delete_branch_if(name, expected)
    }

    /// [`Repository::merge`], as the caller.
    pub fn merge(
        &self,
        source: &str,
        target: &str,
        options: CommitOptions,
    ) -> Result<ObjectId, RepoError> {
        self.view.merge(source, target, self.stamp(options)?)
    }

    /// [`Repository::merge_checked`], as the caller.
    pub fn merge_checked(
        &self,
        source: &str,
        target: &str,
        options: CommitOptions,
        allow_deletions: bool,
    ) -> Result<ObjectId, RepoError> {
        self.view
            .merge_checked(source, target, self.stamp(options)?, allow_deletions)
    }

    /// [`Repository::merge_unrelated`], as the caller.
    pub fn merge_unrelated(
        &self,
        source: &str,
        target: &str,
        options: CommitOptions,
    ) -> Result<ObjectId, RepoError> {
        self.view
            .merge_unrelated(source, target, self.stamp(options)?)
    }

    /// [`Repository::merge_base`].
    pub fn merge_base(&self, source: &str, target: &str) -> Result<ObjectId, RepoError> {
        self.view.merge_base(source, target)
    }

    /// [`Repository::get_json_at_merge_base`].
    pub fn get_json_at_merge_base(
        &self,
        source: &str,
        target: &str,
        path: &str,
    ) -> Result<Option<serde_json::Value>, RepoError> {
        self.view.get_json_at_merge_base(source, target, path)
    }

    /// [`Repository::preview_merge`].
    pub fn preview_merge(&self, source: &str, target: &str) -> Result<MergePreview, RepoError> {
        self.view.preview_merge(source, target)
    }

    /// [`Repository::diff`].
    pub fn diff(&self, ref_a: &str, ref_b: &str) -> Result<Vec<DiffOp>, RepoError> {
        self.view.diff(ref_a, ref_b)
    }

    // -----------------------------------------------------------------------
    // Speculations: the caller's own
    // -----------------------------------------------------------------------

    /// [`Repository::speculate`]. The speculation is this principal's in
    /// this namespace: any handle for the same principal and namespace
    /// reaches it, and no other caller does.
    pub fn speculate(
        &self,
        from_ref: &str,
        label: Option<String>,
    ) -> Result<SpecHandle, RepoError> {
        self.caller()?;
        self.view.speculate(from_ref, label)
    }

    /// [`Repository::spec_get`].
    pub fn spec_get(&self, handle: SpecHandle, path: &str) -> Result<Object, RepoError> {
        self.view.spec_get(handle, path)
    }

    /// [`Repository::spec_set`].
    pub fn spec_set(
        &self,
        handle: SpecHandle,
        path: &str,
        value: &Object,
    ) -> Result<(), RepoError> {
        self.caller()?;
        self.view.spec_set(handle, path, value)
    }

    /// [`Repository::spec_set_json`].
    pub fn spec_set_json(
        &self,
        handle: SpecHandle,
        path: &str,
        value: &serde_json::Value,
    ) -> Result<(), RepoError> {
        self.caller()?;
        self.view.spec_set_json(handle, path, value)
    }

    /// [`Repository::spec_delete`].
    pub fn spec_delete(&self, handle: SpecHandle, path: &str) -> Result<(), RepoError> {
        self.caller()?;
        self.view.spec_delete(handle, path)
    }

    /// [`Repository::compare_speculations`].
    pub fn compare_speculations(
        &self,
        handles: &[SpecHandle],
    ) -> Result<SpecComparison, RepoError> {
        self.view.compare_speculations(handles)
    }

    /// [`Repository::commit_speculation`], as the caller.
    pub fn commit_speculation(
        &self,
        handle: SpecHandle,
        options: CommitOptions,
    ) -> Result<ObjectId, RepoError> {
        self.view.commit_speculation(handle, self.stamp(options)?)
    }

    /// [`Repository::commit_speculation_cas`], as the caller.
    pub fn commit_speculation_cas(
        &self,
        handle: SpecHandle,
        expected_head: ObjectId,
        options: CommitOptions,
    ) -> Result<ObjectId, RepoError> {
        self.view
            .commit_speculation_cas(handle, expected_head, self.stamp(options)?)
    }

    /// [`Repository::discard_speculation`].
    pub fn discard_speculation(&self, handle: SpecHandle) -> Result<(), RepoError> {
        self.view.discard_speculation(handle)
    }

    /// [`Repository::list_speculations`]: the caller's own.
    pub fn list_speculations(&self) -> Vec<(SpecHandle, Option<String>)> {
        self.view.list_speculations()
    }

    // -----------------------------------------------------------------------
    // History
    // -----------------------------------------------------------------------

    /// [`Repository::log`].
    pub fn log(&self, ref_name: &str, limit: usize) -> Result<Vec<Commit>, RepoError> {
        self.view.log(ref_name, limit)
    }

    /// [`Repository::log_dag`].
    pub fn log_dag(&self, ref_name: &str, limit: usize) -> Result<CommitWalk, RepoError> {
        self.view.log_dag(ref_name, limit)
    }

    /// [`Repository::get_commit`]. A commit id still resolves in any
    /// namespace until Plan F t-005.
    pub fn get_commit(&self, id: &ObjectId) -> Result<Option<Commit>, RepoError> {
        self.view.get_commit(id)
    }

    /// [`Repository::commit_trace`].
    pub fn commit_trace(&self, commit_id: &ObjectId) -> Result<Option<CommitTrace>, RepoError> {
        self.view.commit_trace(commit_id)
    }

    /// [`Repository::query_commits`].
    pub fn query_commits(
        &self,
        ref_name: &str,
        filters: &QueryFilters,
        limit: usize,
    ) -> Result<Vec<Commit>, RepoError> {
        self.view.query_commits(ref_name, filters, limit)
    }

    /// [`Repository::query_commits_paged`].
    pub fn query_commits_paged(
        &self,
        ref_name: &str,
        filters: &QueryFilters,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Commit>, RepoError> {
        self.view
            .query_commits_paged(ref_name, filters, limit, offset)
    }

    /// [`Repository::blame`].
    pub fn blame(&self, ref_name: &str, path: &str) -> Result<BlameEntry, RepoError> {
        self.view.blame(ref_name, path)
    }

    /// [`Repository::blame_with_trace`].
    pub fn blame_with_trace(
        &self,
        ref_name: &str,
        path: &str,
    ) -> Result<(BlameEntry, Option<CommitTrace>), RepoError> {
        self.view.blame_with_trace(ref_name, path)
    }

    /// [`Repository::commit_graph`].
    pub fn commit_graph(
        &self,
        ref_name: &str,
        depth: usize,
    ) -> Result<Vec<serde_json::Value>, RepoError> {
        self.view.commit_graph(ref_name, depth)
    }

    /// [`Repository::intent_tree`].
    pub fn intent_tree(
        &self,
        ref_name: &str,
        root_commit_id: Option<&str>,
    ) -> Result<serde_json::Value, RepoError> {
        self.view.intent_tree(ref_name, root_commit_id)
    }

    // -----------------------------------------------------------------------
    // Epochs: control-ref commits as the caller
    // -----------------------------------------------------------------------

    /// [`Repository::create_epoch_with_context`] in this namespace.
    pub fn create_epoch(
        &self,
        id: &str,
        description: &str,
        root_intents: Vec<String>,
    ) -> Result<Epoch, RepoError> {
        self.view
            .create_epoch_with_context(id, description, root_intents, self.caller()?)
    }

    /// [`Repository::create_epoch_scoped_with_context`] in this namespace.
    pub fn create_epoch_scoped(
        &self,
        id: &str,
        description: &str,
        root_intents: Vec<String>,
        scope: EpochScope,
    ) -> Result<Epoch, RepoError> {
        self.view.create_epoch_scoped_with_context(
            id,
            description,
            root_intents,
            scope,
            self.caller()?,
        )
    }

    /// [`Repository::seal_epoch_with_context`].
    pub fn seal_epoch(&self, id: &str, summary: &str) -> Result<(), RepoError> {
        self.view
            .seal_epoch_with_context(id, summary, self.caller()?)
    }

    /// [`Repository::archive_epoch_with_context`].
    pub fn archive_epoch(&self, id: &str) -> Result<(), RepoError> {
        self.view.archive_epoch_with_context(id, self.caller()?)
    }

    /// [`Repository::list_epochs`]: those of this namespace.
    pub fn list_epochs(&self) -> Result<Vec<EpochEntry>, RepoError> {
        self.view.list_epochs()
    }

    /// [`Repository::get_epoch`].
    pub fn get_epoch(&self, id: &str) -> Result<Epoch, RepoError> {
        self.view.get_epoch(id)
    }

    /// [`Repository::export_epoch`].
    pub fn export_epoch(&self, id: &str) -> Result<serde_json::Value, RepoError> {
        self.view.export_epoch(id)
    }

    // -----------------------------------------------------------------------
    // Taints, quarantines and watches: as the caller
    // -----------------------------------------------------------------------

    /// [`Repository::taint_with_context`].
    pub fn taint(
        &self,
        ref_name: &str,
        path: &str,
        params: TaintParams,
    ) -> Result<String, RepoError> {
        self.view
            .taint_with_context(ref_name, path, params, self.caller()?)
    }

    /// [`Repository::untaint_with_context`].
    pub fn untaint(
        &self,
        ref_name: &str,
        path: &str,
        taint_name: &str,
        params: UntaintParams,
    ) -> Result<(), RepoError> {
        self.view
            .untaint_with_context(ref_name, path, taint_name, params, self.caller()?)
    }

    /// [`Repository::quarantine_with_context`].
    pub fn quarantine(
        &self,
        ref_name: &str,
        path: &str,
        params: QuarantineParams,
    ) -> Result<String, RepoError> {
        self.view
            .quarantine_with_context(ref_name, path, params, self.caller()?)
    }

    /// [`Repository::unquarantine_with_context`].
    pub fn unquarantine(
        &self,
        ref_name: &str,
        path: &str,
        taint_name: &str,
        params: UnquarantineParams,
    ) -> Result<(), RepoError> {
        self.view
            .unquarantine_with_context(ref_name, path, taint_name, params, self.caller()?)
    }

    /// [`Repository::watch_path_with_context`].
    pub fn watch_path(
        &self,
        ref_name: &str,
        path: &str,
        params: WatchParams,
    ) -> Result<String, RepoError> {
        self.view
            .watch_path_with_context(ref_name, path, params, self.caller()?)
    }

    /// [`Repository::unwatch_with_context`].
    pub fn unwatch(
        &self,
        ref_name: &str,
        path: &str,
        watch_name: &str,
        params: UnwatchParams,
    ) -> Result<(), RepoError> {
        self.view
            .unwatch_with_context(ref_name, path, watch_name, params, self.caller()?)
    }

    /// [`Repository::get_taint`].
    pub fn get_taint(&self, id: &str) -> Result<Option<Taint>, RepoError> {
        self.view.get_taint(id)
    }

    /// [`Repository::list_taints`].
    pub fn list_taints(
        &self,
        path_prefix: Option<&str>,
        kind: Option<TaintKind>,
        include_resolved: bool,
    ) -> Result<Vec<Taint>, RepoError> {
        self.view.list_taints(path_prefix, kind, include_resolved)
    }

    /// [`Repository::check_taint`] for the caller's agent.
    pub fn check_taint(&self, path: &str, confidence: f64) -> Result<TaintCheck, RepoError> {
        self.view
            .check_taint(path, &self.context().agent_id, confidence)
    }

    // -----------------------------------------------------------------------
    // Reminders
    // -----------------------------------------------------------------------

    /// A [`ReminderStore`](agentstategraph_reminders::ReminderStore) whose
    /// writes commit to the control ref as the caller. The delegation is
    /// checked here, when the store is made.
    pub fn reminders(&self) -> Result<ContextReminderStore, RepoError> {
        let caller = self.caller()?.clone();
        Ok(ContextReminderStore::new(Arc::clone(&self.view), caller))
    }
}
