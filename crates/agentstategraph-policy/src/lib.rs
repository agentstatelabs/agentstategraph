//! Policy primitive for AgentStateGraph.
//!
//! Fourth-primitive sibling crate, parallel to `agentstategraph-tasks`.
//! Implements the authorization + change-cost primitive of the Policy v1
//! design (§§2-7 and §22; user guide: `docs/POLICY_GUIDE.md`). Ships the engine
//! surface only — MCP tools, CLI, and Lens UI live in their respective
//! consumer crates.
//!
//! # What this crate is
//!
//! - `Policy` schema (situation-matching rules + procedure + change-cost
//!   gating fields)
//! - `PolicyStore` — a handle bound to a `Repository` + prefix with
//!   `propose` / `ratify` / `supersede` / `evaluate` / `evaluate_change`
//! - `Selector` — a tagged-enum boolean expression over a `Situation`
//! - `Decision` — the evaluator's result, including `RequireApproval`
//!   with a `FallbackAction` ("what to do while it waits")
//!
//! # What this crate is NOT
//!
//! - Not an enforcement layer (soft model — see POLICY_V1.md §11), except
//!   for scoped calls: [`PolicyAuthorizer`] makes the store's policies
//!   decide every call a guarded repository's handles make (DESIGN.md Plan
//!   F t-004), and [`Guarded`] opens such a repository from JSON options
//!   for the C ABI and the language bindings
//! - Not a Rego/Cedar clone (the selector is a minimal DSL; external
//!   policy engines are a future escape hatch)
//! - Not an MCP tool or CLI — those belong to consumers
//!
//! # Example
//!
//! ```rust,no_run
//! use agentstategraph::Repository;
//! use agentstategraph_storage::SqliteStorage;
//! use agentstategraph_policy::{PolicyStore, Situation, Selector};
//! use std::sync::Arc;
//!
//! let repo = Arc::new(Repository::new(Box::new(SqliteStorage::in_memory().expect("in-memory sqlite"))));
//! repo.init().unwrap();
//! let store = PolicyStore::new(repo, "/policies", "claude-code");
//! // propose, ratify, evaluate ...
//! let _ = store.evaluate("main", &Situation::new(), "restart_pod", "agent-1");
//! ```

pub mod authorizer;
pub mod error;
pub mod evaluator;
pub mod external;
pub mod guarded;
pub mod paths;
pub mod selector;
pub mod store;
pub mod types;
pub mod verifier;

pub use authorizer::PolicyAuthorizer;
pub use error::PolicyError;
pub use external::{ExternalError, ExternalEvaluator, ExternalEvaluatorRegistry};
pub use guarded::{DEFAULT_AUDIT_CAPACITY, Guarded};
pub use selector::{Selector, Situation};
pub use store::PolicyStore;
pub use types::{
    ApprovalRule, AuthorizedAction, ChangeProposal, Decision, EvaluatorSource,
    ExternalEvaluatorRef, FallbackAction, Policy, PolicySignature, ProcedureStep, Severity,
};
pub use verifier::{SignatureVerificationError, SignatureVerifier};
