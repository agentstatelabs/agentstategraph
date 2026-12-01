//! An async facade for tokio hosts (DESIGN.md Plan F t-006), behind the
//! `async` feature.
//!
//! Every [`Repository`] call blocks: it reads and writes storage
//! synchronously. On a tokio worker thread a slow call holds up every task on
//! that worker, so a host serving many requests from one runtime should run
//! the calls on the blocking pool. [`AsyncRepository`] and [`AsyncScopedRepo`]
//! do that: [`AsyncRepository::run`] runs any closure over the repository
//! there, and the common calls have async methods of their own.
//!
//! The storage needs nothing from the host's runtime: Postgres runs on a
//! runtime of its own (`PostgresStorage::run`), and SQLite is synchronous.
//! A panic in the closure resumes in the awaiting task, as if the call had
//! been made there.

use std::sync::Arc;

use agentstategraph_core::{Commit, ObjectId};

use crate::context::CallContext;
use crate::ops;
use crate::repo::{CommitOptions, RepoError, Repository};
use crate::scoped::ScopedRepo;

/// Run `work` on tokio's blocking pool and wait for it.
async fn blocking<T, F>(work: F) -> T
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(value) => value,
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        Err(e) => panic!("a repository call was cancelled: {e}"),
    }
}

/// A [`Repository`] whose calls run on tokio's blocking pool. Cheap to
/// clone: clones share the repository.
#[derive(Clone)]
pub struct AsyncRepository {
    repo: Arc<Repository>,
}

impl AsyncRepository {
    pub fn new(repo: Arc<Repository>) -> Self {
        Self { repo }
    }

    /// The repository, for a call made where blocking is fine.
    pub fn repository(&self) -> &Arc<Repository> {
        &self.repo
    }

    /// Run `call` over the repository on the blocking pool.
    pub async fn run<T, F>(&self, call: F) -> T
    where
        F: FnOnce(&Repository) -> T + Send + 'static,
        T: Send + 'static,
    {
        let repo = Arc::clone(&self.repo);
        blocking(move || call(&repo)).await
    }

    /// [`Repository::scoped`]: a handle whose calls run on the blocking pool.
    pub async fn scoped(&self, context: CallContext) -> Result<AsyncScopedRepo, RepoError> {
        let handle = self.run(move |repo| repo.scoped(context)).await?;
        Ok(AsyncScopedRepo {
            handle: Arc::new(handle),
        })
    }

    /// [`Repository::get_json`].
    pub async fn get_json(
        &self,
        ref_name: &str,
        path: &str,
    ) -> Result<serde_json::Value, RepoError> {
        let (ref_name, path) = (ref_name.to_string(), path.to_string());
        self.run(move |repo| repo.get_json(&ref_name, &path)).await
    }

    /// [`Repository::set_json`].
    pub async fn set_json(
        &self,
        ref_name: &str,
        path: &str,
        value: serde_json::Value,
        options: CommitOptions,
    ) -> Result<ObjectId, RepoError> {
        let (ref_name, path) = (ref_name.to_string(), path.to_string());
        self.run(move |repo| repo.set_json(&ref_name, &path, &value, options))
            .await
    }

    /// [`Repository::delete`].
    pub async fn delete(
        &self,
        ref_name: &str,
        path: &str,
        options: CommitOptions,
    ) -> Result<ObjectId, RepoError> {
        let (ref_name, path) = (ref_name.to_string(), path.to_string());
        self.run(move |repo| repo.delete(&ref_name, &path, options))
            .await
    }

    /// [`Repository::merge`].
    pub async fn merge(
        &self,
        source: &str,
        target: &str,
        options: CommitOptions,
    ) -> Result<ObjectId, RepoError> {
        let (source, target) = (source.to_string(), target.to_string());
        self.run(move |repo| repo.merge(&source, &target, options))
            .await
    }

    /// [`Repository::log`].
    pub async fn log(&self, ref_name: &str, limit: usize) -> Result<Vec<Commit>, RepoError> {
        let ref_name = ref_name.to_string();
        self.run(move |repo| repo.log(&ref_name, limit)).await
    }
}

/// A [`ScopedRepo`] whose calls run on tokio's blocking pool. Cheap to
/// clone: clones share the handle.
#[derive(Clone)]
pub struct AsyncScopedRepo {
    handle: Arc<ScopedRepo>,
}

impl AsyncScopedRepo {
    /// The handle, for a call made where blocking is fine.
    pub fn handle(&self) -> &Arc<ScopedRepo> {
        &self.handle
    }

    /// Run `call` over the handle on the blocking pool.
    pub async fn run<T, F>(&self, call: F) -> T
    where
        F: FnOnce(&ScopedRepo) -> T + Send + 'static,
        T: Send + 'static,
    {
        let handle = Arc::clone(&self.handle);
        blocking(move || call(&handle)).await
    }

    /// An operation of the shared JSON set ([`ops::call`]).
    pub async fn call(
        &self,
        operation: &str,
        request: serde_json::Value,
    ) -> Result<serde_json::Value, RepoError> {
        let operation = operation.to_string();
        self.run(move |handle| ops::call(handle, &operation, &request))
            .await
    }

    /// [`ScopedRepo::get_json`].
    pub async fn get_json(
        &self,
        ref_name: &str,
        path: &str,
    ) -> Result<serde_json::Value, RepoError> {
        let (ref_name, path) = (ref_name.to_string(), path.to_string());
        self.run(move |handle| handle.get_json(&ref_name, &path))
            .await
    }

    /// [`ScopedRepo::set_json`].
    pub async fn set_json(
        &self,
        ref_name: &str,
        path: &str,
        value: serde_json::Value,
        options: CommitOptions,
    ) -> Result<ObjectId, RepoError> {
        let (ref_name, path) = (ref_name.to_string(), path.to_string());
        self.run(move |handle| handle.set_json(&ref_name, &path, &value, options))
            .await
    }

    /// [`ScopedRepo::delete`].
    pub async fn delete(
        &self,
        ref_name: &str,
        path: &str,
        options: CommitOptions,
    ) -> Result<ObjectId, RepoError> {
        let (ref_name, path) = (ref_name.to_string(), path.to_string());
        self.run(move |handle| handle.delete(&ref_name, &path, options))
            .await
    }
}
