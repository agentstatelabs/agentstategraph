//! stategraph — AI-native versioned state store for intent-based systems.
//!
//! This is the high-level API crate that ties together agentstategraph-core
//! (types, algorithms) and agentstategraph-storage (pluggable backends)
//! into a usable Repository interface.
//!
//! # Quick Start
//!
//! ```rust,ignore
//! use agentstategraph::Repository;
//! use agentstategraph_storage::SqliteStorage;
//! use agentstategraph_core::{IntentCategory, Intent};
//!
//! let storage = SqliteStorage::in_memory().expect("in-memory sqlite");
//! let mut repo = Repository::new(Box::new(storage));
//! ```

#[cfg(feature = "async")]
pub mod async_repo;
pub mod authz;
pub mod context;
pub mod control;
pub mod control_repo;
mod generations;
pub mod ops;
pub mod repo;
pub mod scoped;
pub mod session;
pub mod speculation;
#[cfg(feature = "sync")]
pub mod sync;
pub mod taint;
mod telemetry;
pub mod tree;
pub mod watch;

// Re-export core and storage for convenience
pub use agentstategraph_core as core;
pub use agentstategraph_storage as storage;

// Re-export primary types
pub use agentstategraph_storage::CommitTrace;
#[cfg(feature = "async")]
pub use async_repo::{AsyncRepository, AsyncScopedRepo};
pub use authz::{
    Action, AllowAll, AuditError, AuditEvent, AuditMode, AuditOutcome, AuditSink, Authorizer,
    Decision, DenyAll, GuardedRepository, MemoryAuditSink, NoAudit, OwnNamespaceOnly, Target,
};
pub use context::CallContext;
pub use control_repo::ControlReport;
pub use repo::{
    CommitOptions, ContextReminderStore, HistoryExtractReport, META_PATH_PREFIX,
    META_SCHEMA_VERSION_PATH, POLICIES_PATH, RepoError, Repository, RetentionPolicy,
    SCHEMA_VERSION,
};
pub use scoped::{ScopedReminders, ScopedRepo};
pub use session::{CreateSessionParams, Session, SessionError, SessionManager};
pub use speculation::{SpecComparison, SpecHandle, SpeculationManager};
pub use telemetry::{emit_commit_events, link_commits_to_traces};
pub use watch::{PathPattern, SubscriptionId, WatchEvent, WatchManager};
