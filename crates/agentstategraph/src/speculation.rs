//! Speculative execution — first-class primitive for exploring alternatives.
//!
//! Agents don't execute linear scripts; they explore state spaces.
//! Speculations let an agent:
//!   1. Fork state cheaply (O(1) — just a pointer)
//!   2. Make changes in isolation
//!   3. Compare multiple speculations side-by-side
//!   4. Commit the winner or discard the losers
//!
//! Speculations are backed by the same object store (structural sharing),
//! so creating one is essentially free. Discarding one just drops the handle.

use std::collections::HashMap;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

use agentstategraph_core::{DiffOp, Object, ObjectId, ObjectResolver};
use agentstategraph_storage::ObjectStore;

use crate::tree::{self, TreeError};

/// Opaque handle to a speculation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SpecHandle(u64);

impl SpecHandle {
    /// Create a SpecHandle from a raw ID (for MCP deserialization).
    pub fn from_id(id: u64) -> Self {
        Self(id)
    }

    /// Get the raw ID (for MCP serialization).
    pub fn id(&self) -> u64 {
        self.0
    }
}

impl std::fmt::Display for SpecHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "spec-{}", self.0)
    }
}

static NEXT_SPEC_ID: AtomicU64 = AtomicU64::new(1);

/// Hard cap on the number of live speculations a `SpeculationManager` will
/// hold at once for one owner: the plain repository's, or each scoped
/// caller's (see [`crate::ScopedRepo`]). Each live spec pins its overlay +
/// state root in memory, so an unbounded caller (e.g. a misbehaving agent
/// looping on `speculate`) could exhaust memory. 1024 is well past any
/// realistic exploration depth while still bounded. Exceeding this cap
/// returns `SpecError::TooMany`.
pub const MAX_LIVE_SPECULATIONS: usize = 1024;

/// Who a speculation belongs to, when a [`crate::ScopedRepo`] made it: the
/// namespace it was made in and the principal that made it (DESIGN.md Plan F
/// t-001). One manager serves every scoped call on a repository, and a
/// caller sees only its own speculations there. One made through a plain
/// `Repository` has no owner, and only plain calls see it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct SpecOwner {
    pub(crate) namespace: agentstategraph_core::Namespace,
    pub(crate) principal: String,
}

/// A single speculation — an isolated, mutable fork of state.
struct Speculation {
    /// Who may use it; see [`SpecOwner`].
    owner: Option<SpecOwner>,
    /// Human-readable label.
    label: Option<String>,
    /// The ref this speculation was created from.
    base_ref: String,
    /// The state root we started from (for comparison).
    base_root: ObjectId,
    /// Current state root (updated as changes are made).
    current_root: ObjectId,
    /// Local overlay consulted on reads. Nothing populates it today:
    /// `set` writes a speculation's objects straight into the main store,
    /// where nothing references them until commit — which is why
    /// `Repository` pins an open speculation's roots for GC.
    overlay: HashMap<ObjectId, Object>,
}

/// Manages all active speculations for a repository.
///
/// Its public methods act on speculations without an owner, the only kind a
/// plain `Repository` makes. A speculation another caller owns reads as
/// [`SpecError::NotFound`], so a handle doesn't reveal what it belongs to.
pub struct SpeculationManager {
    specs: RwLock<HashMap<SpecHandle, Speculation>>,
}

/// A comparison between multiple speculations.
#[derive(Debug, Clone)]
pub struct SpecComparison {
    /// The base state all speculations forked from.
    pub base_ref: String,
    /// Per-speculation: (handle, label, diff from base).
    pub entries: Vec<SpecComparisonEntry>,
}

#[derive(Debug, Clone)]
pub struct SpecComparisonEntry {
    pub handle: SpecHandle,
    pub label: Option<String>,
    pub diff_from_base: Vec<DiffOp>,
}

/// Errors from speculation operations.
#[derive(Debug, thiserror::Error)]
pub enum SpecError {
    #[error("speculation not found: {0}")]
    NotFound(SpecHandle),

    #[error("too many live speculations: {live} (max {max})")]
    TooMany { live: usize, max: usize },

    #[error("tree error: {0}")]
    Tree(#[from] TreeError),

    #[error("storage error: {0}")]
    Storage(#[from] agentstategraph_storage::StorageError),
}

impl SpecError {
    /// A stable code for this kind of error; see `RepoError::code`.
    pub fn code(&self) -> &'static str {
        match self {
            SpecError::NotFound(_) => "speculation_not_found",
            SpecError::TooMany { .. } => "too_many_speculations",
            SpecError::Tree(e) => e.code(),
            SpecError::Storage(e) => e.code(),
        }
    }
}

impl Default for SpeculationManager {
    fn default() -> Self {
        Self::new()
    }
}

/// `handle`'s speculation, if `owner` may use it.
fn owned<'a>(
    specs: &'a HashMap<SpecHandle, Speculation>,
    handle: SpecHandle,
    owner: Option<&SpecOwner>,
) -> Result<&'a Speculation, SpecError> {
    specs
        .get(&handle)
        .filter(|spec| spec.owner.as_ref() == owner)
        .ok_or(SpecError::NotFound(handle))
}

/// [`owned`], for a change.
fn owned_mut<'a>(
    specs: &'a mut HashMap<SpecHandle, Speculation>,
    handle: SpecHandle,
    owner: Option<&SpecOwner>,
) -> Result<&'a mut Speculation, SpecError> {
    specs
        .get_mut(&handle)
        .filter(|spec| spec.owner.as_ref() == owner)
        .ok_or(SpecError::NotFound(handle))
}

/// Take `handle`'s speculation out of the manager, if `owner` may use it.
fn take(
    specs: &mut HashMap<SpecHandle, Speculation>,
    handle: SpecHandle,
    owner: Option<&SpecOwner>,
) -> Result<Speculation, SpecError> {
    owned(specs, handle, owner)?;
    Ok(specs.remove(&handle).expect("just found"))
}

impl SpeculationManager {
    pub fn new() -> Self {
        Self {
            specs: RwLock::new(HashMap::new()),
        }
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, HashMap<SpecHandle, Speculation>> {
        self.specs
            .read()
            .expect("SpeculationManager lock poisoned by earlier panic")
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, HashMap<SpecHandle, Speculation>> {
        self.specs
            .write()
            .expect("SpeculationManager lock poisoned by earlier panic")
    }

    /// Create a new speculation forked from a state root.
    ///
    /// Returns `SpecError::TooMany` if creating another speculation would
    /// exceed `MAX_LIVE_SPECULATIONS` — this prevents memory exhaustion
    /// from runaway speculative exploration (security threat model v2, F1).
    pub fn create(
        &self,
        base_ref: &str,
        base_root: ObjectId,
        label: Option<String>,
    ) -> Result<SpecHandle, SpecError> {
        self.create_as(None, base_ref, base_root, label)
    }

    /// [`Self::create`] for `owner`. The limit counts each owner's
    /// speculations apart, so one caller can't use up another's.
    pub(crate) fn create_as(
        &self,
        owner: Option<&SpecOwner>,
        base_ref: &str,
        base_root: ObjectId,
        label: Option<String>,
    ) -> Result<SpecHandle, SpecError> {
        let mut specs = self.write();
        let live = specs
            .values()
            .filter(|spec| spec.owner.as_ref() == owner)
            .count();
        if live >= MAX_LIVE_SPECULATIONS {
            return Err(SpecError::TooMany {
                live,
                max: MAX_LIVE_SPECULATIONS,
            });
        }
        let handle = SpecHandle(NEXT_SPEC_ID.fetch_add(1, Ordering::Relaxed));
        let spec = Speculation {
            owner: owner.cloned(),
            label,
            base_ref: base_ref.to_string(),
            base_root,
            current_root: base_root,
            overlay: HashMap::new(),
        };
        specs.insert(handle, spec);
        Ok(handle)
    }

    /// Get a value from a speculation's current state.
    pub fn get(
        &self,
        handle: SpecHandle,
        store: &dyn ObjectStore,
        path: &str,
    ) -> Result<Object, SpecError> {
        self.get_as(None, handle, store, path)
    }

    /// [`Self::get`] for `owner`.
    pub(crate) fn get_as(
        &self,
        owner: Option<&SpecOwner>,
        handle: SpecHandle,
        store: &dyn ObjectStore,
        path: &str,
    ) -> Result<Object, SpecError> {
        let specs = self.read();
        let spec = owned(&specs, handle, owner)?;
        let resolver = OverlayResolver {
            overlay: &spec.overlay,
            store,
        };
        let state_path = agentstategraph_core::StatePath::parse(path)
            .map_err(|e| TreeError::PathNotFound(e.to_string()))?;
        // Use tree_get but with overlay resolution
        let _root = resolver
            .resolve_to_object(&spec.current_root)
            .ok_or_else(|| TreeError::PathNotFound("root not found".to_string()))?;
        Ok(tree::tree_get(
            &OverlayObjectStore(&resolver),
            &spec.current_root,
            &state_path,
        )?)
    }

    /// Set a value within a speculation.
    pub fn set(
        &self,
        handle: SpecHandle,
        store: &dyn ObjectStore,
        path: &str,
        value: &Object,
    ) -> Result<(), SpecError> {
        self.set_as(None, handle, store, path, value)
    }

    /// [`Self::set`] for `owner`.
    pub(crate) fn set_as(
        &self,
        owner: Option<&SpecOwner>,
        handle: SpecHandle,
        store: &dyn ObjectStore,
        path: &str,
        value: &Object,
    ) -> Result<(), SpecError> {
        let mut specs = self.write();
        let spec = owned_mut(&mut specs, handle, owner)?;

        let state_path = agentstategraph_core::StatePath::parse(path)
            .map_err(|e| TreeError::PathNotFound(e.to_string()))?;

        // Store the value in the main store (it's content-addressed, so safe)
        let _value_id = store.put_object(value)?;

        // Perform the tree set using the main store
        let new_root = tree::tree_set(store, &spec.current_root, &state_path, value)?;
        spec.current_root = new_root;

        Ok(())
    }

    /// Delete a value within a speculation.
    pub fn delete(
        &self,
        handle: SpecHandle,
        store: &dyn ObjectStore,
        path: &str,
    ) -> Result<(), SpecError> {
        self.delete_as(None, handle, store, path)
    }

    /// [`Self::delete`] for `owner`.
    pub(crate) fn delete_as(
        &self,
        owner: Option<&SpecOwner>,
        handle: SpecHandle,
        store: &dyn ObjectStore,
        path: &str,
    ) -> Result<(), SpecError> {
        let mut specs = self.write();
        let spec = owned_mut(&mut specs, handle, owner)?;

        let state_path = agentstategraph_core::StatePath::parse(path)
            .map_err(|e| TreeError::PathNotFound(e.to_string()))?;

        let new_root = tree::tree_delete(store, &spec.current_root, &state_path)?;
        spec.current_root = new_root;

        Ok(())
    }

    /// Compare multiple speculations against their base state.
    pub fn compare(
        &self,
        handles: &[SpecHandle],
        store: &dyn ObjectStore,
    ) -> Result<SpecComparison, SpecError> {
        self.compare_as(None, handles, store)
    }

    /// [`Self::compare`] for `owner`.
    pub(crate) fn compare_as(
        &self,
        owner: Option<&SpecOwner>,
        handles: &[SpecHandle],
        store: &dyn ObjectStore,
    ) -> Result<SpecComparison, SpecError> {
        let specs = self.read();

        let mut entries = Vec::new();
        let mut base_ref = String::new();

        let resolver = StorageObjectResolver(store);

        for &handle in handles {
            let spec = owned(&specs, handle, owner)?;
            base_ref = spec.base_ref.clone();

            let diff_ops =
                agentstategraph_core::diff::diff(&resolver, &spec.base_root, &spec.current_root);

            entries.push(SpecComparisonEntry {
                handle,
                label: spec.label.clone(),
                diff_from_base: diff_ops,
            });
        }

        Ok(SpecComparison { base_ref, entries })
    }

    /// Commit a speculation — returns the final state root ObjectId.
    /// The speculation is consumed (removed from the manager).
    pub fn commit(&self, handle: SpecHandle) -> Result<(ObjectId, String), SpecError> {
        let spec = take(&mut self.write(), handle, None)?;
        Ok((spec.current_root, spec.base_ref))
    }

    /// Like [`SpeculationManager::commit`], but also returns the root the
    /// speculation forked from: `(current_root, base_root, base_ref)`. A
    /// caller landing the speculation needs the base to merge onto a head
    /// that has moved since the fork instead of reverting it.
    pub fn commit_with_base(
        &self,
        handle: SpecHandle,
    ) -> Result<(ObjectId, ObjectId, String), SpecError> {
        self.commit_with_base_as(None, handle)
    }

    /// [`Self::commit_with_base`] for `owner`.
    pub(crate) fn commit_with_base_as(
        &self,
        owner: Option<&SpecOwner>,
        handle: SpecHandle,
    ) -> Result<(ObjectId, ObjectId, String), SpecError> {
        let spec = take(&mut self.write(), handle, owner)?;
        Ok((spec.current_root, spec.base_root, spec.base_ref))
    }

    /// Discard a speculation — all changes are lost.
    /// Since we use structural sharing, this is essentially free.
    pub fn discard(&self, handle: SpecHandle) -> Result<(), SpecError> {
        self.discard_as(None, handle)
    }

    /// [`Self::discard`] for `owner`.
    pub(crate) fn discard_as(
        &self,
        owner: Option<&SpecOwner>,
        handle: SpecHandle,
    ) -> Result<(), SpecError> {
        take(&mut self.write(), handle, owner)?;
        Ok(())
    }

    /// Get the current state root of a speculation (for external use).
    pub fn current_root(&self, handle: SpecHandle) -> Result<ObjectId, SpecError> {
        self.current_root_as(None, handle)
    }

    /// [`Self::current_root`] for `owner`.
    pub(crate) fn current_root_as(
        &self,
        owner: Option<&SpecOwner>,
        handle: SpecHandle,
    ) -> Result<ObjectId, SpecError> {
        Ok(owned(&self.read(), handle, owner)?.current_root)
    }

    /// Whether `owner` may use `handle`'s speculation.
    pub(crate) fn owns(&self, owner: Option<&SpecOwner>, handle: SpecHandle) -> bool {
        owned(&self.read(), handle, owner).is_ok()
    }

    /// List all active speculations.
    pub fn list(&self) -> Vec<(SpecHandle, Option<String>)> {
        self.list_as(None)
    }

    /// [`Self::list`] for `owner`.
    pub(crate) fn list_as(&self, owner: Option<&SpecOwner>) -> Vec<(SpecHandle, Option<String>)> {
        self.read()
            .iter()
            .filter(|(_, spec)| spec.owner.as_ref() == owner)
            .map(|(&handle, spec)| (handle, spec.label.clone()))
            .collect()
    }

    /// How many active speculations, whoever owns them.
    pub fn count(&self) -> usize {
        self.read().len()
    }
}

/// Bridges the ObjectStore to ObjectResolver for diff operations.
struct StorageObjectResolver<'a>(&'a dyn ObjectStore);

impl<'a> ObjectResolver for StorageObjectResolver<'a> {
    fn resolve(&self, id: &ObjectId) -> Option<Object> {
        self.0.get_object(id).ok().flatten()
    }
}

/// Resolver that checks the speculation overlay first, then falls back to store.
struct OverlayResolver<'a> {
    overlay: &'a HashMap<ObjectId, Object>,
    store: &'a dyn ObjectStore,
}

impl<'a> OverlayResolver<'a> {
    fn resolve_to_object(&self, id: &ObjectId) -> Option<Object> {
        self.overlay
            .get(id)
            .cloned()
            .or_else(|| self.store.get_object(id).ok().flatten())
    }
}

/// Wrapper to make OverlayResolver usable as ObjectStore for tree operations.
struct OverlayObjectStore<'a>(&'a OverlayResolver<'a>);

impl<'a> ObjectStore for OverlayObjectStore<'a> {
    fn get_object(
        &self,
        id: &ObjectId,
    ) -> Result<Option<Object>, agentstategraph_storage::StorageError> {
        Ok(self.0.resolve_to_object(id))
    }

    fn put_object(&self, obj: &Object) -> Result<ObjectId, agentstategraph_storage::StorageError> {
        // Delegate to the underlying store
        self.0.store.put_object(obj)
    }

    fn has_object(&self, id: &ObjectId) -> Result<bool, agentstategraph_storage::StorageError> {
        Ok(self.0.overlay.contains_key(id) || self.0.store.has_object(id).unwrap_or(false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentstategraph_storage::SqliteStorage;

    fn setup() -> (SqliteStorage, ObjectId) {
        let store = SqliteStorage::in_memory().expect("in-memory sqlite");
        let root_id = tree::json_to_tree(
            &store,
            &serde_json::json!({
                "storage": {"type": "none", "mount": "/mnt"},
                "network": {"subnet": "10.0.0.0/24"},
                "nodes": 5
            }),
        )
        .unwrap();
        (store, root_id)
    }

    #[test]
    fn test_create_and_discard() {
        let (_store, root_id) = setup();
        let mgr = SpeculationManager::new();

        let h = mgr
            .create("main", root_id, Some("test".to_string()))
            .unwrap();
        assert_eq!(mgr.count(), 1);

        mgr.discard(h).unwrap();
        assert_eq!(mgr.count(), 0);
    }

    #[test]
    fn test_speculate_and_read() {
        let (store, root_id) = setup();
        let mgr = SpeculationManager::new();

        let h = mgr.create("main", root_id, None).unwrap();
        let obj = mgr.get(h, &store, "/storage/type").unwrap();
        assert_eq!(obj, Object::string("none"));
    }

    #[test]
    fn test_speculate_modify_and_read() {
        let (store, root_id) = setup();
        let mgr = SpeculationManager::new();

        let h = mgr.create("main", root_id, None).unwrap();
        mgr.set(h, &store, "/storage/type", &Object::string("nfs"))
            .unwrap();

        // Speculation has the new value
        let obj = mgr.get(h, &store, "/storage/type").unwrap();
        assert_eq!(obj, Object::string("nfs"));

        // Original state unchanged (check via direct tree access)
        let original = tree::tree_get(
            &store,
            &root_id,
            &agentstategraph_core::StatePath::parse("/storage/type").unwrap(),
        )
        .unwrap();
        assert_eq!(original, Object::string("none"));
    }

    #[test]
    fn test_multiple_speculations() {
        let (store, root_id) = setup();
        let mgr = SpeculationManager::new();

        let nfs = mgr
            .create("main", root_id, Some("NFS approach".to_string()))
            .unwrap();
        let ceph = mgr
            .create("main", root_id, Some("Ceph approach".to_string()))
            .unwrap();

        mgr.set(nfs, &store, "/storage/type", &Object::string("nfs"))
            .unwrap();
        mgr.set(
            nfs,
            &store,
            "/storage/mount",
            &Object::string("/shared/nfs"),
        )
        .unwrap();

        mgr.set(ceph, &store, "/storage/type", &Object::string("ceph"))
            .unwrap();
        mgr.set(ceph, &store, "/storage/replicas", &Object::int(3))
            .unwrap();

        // Each speculation has its own state
        assert_eq!(
            mgr.get(nfs, &store, "/storage/type").unwrap(),
            Object::string("nfs")
        );
        assert_eq!(
            mgr.get(ceph, &store, "/storage/type").unwrap(),
            Object::string("ceph")
        );

        assert_eq!(mgr.count(), 2);
    }

    #[test]
    fn test_compare_speculations() {
        let (store, root_id) = setup();
        let mgr = SpeculationManager::new();

        let nfs = mgr
            .create("main", root_id, Some("NFS".to_string()))
            .unwrap();
        let ceph = mgr
            .create("main", root_id, Some("Ceph".to_string()))
            .unwrap();

        mgr.set(nfs, &store, "/storage/type", &Object::string("nfs"))
            .unwrap();
        mgr.set(ceph, &store, "/storage/type", &Object::string("ceph"))
            .unwrap();

        let comparison = mgr.compare(&[nfs, ceph], &store).unwrap();
        assert_eq!(comparison.entries.len(), 2);

        // Both should have diffs from base
        assert!(!comparison.entries[0].diff_from_base.is_empty());
        assert!(!comparison.entries[1].diff_from_base.is_empty());

        assert_eq!(comparison.entries[0].label, Some("NFS".to_string()));
        assert_eq!(comparison.entries[1].label, Some("Ceph".to_string()));
    }

    #[test]
    fn test_commit_speculation() {
        let (store, root_id) = setup();
        let mgr = SpeculationManager::new();

        let h = mgr
            .create("main", root_id, Some("winner".to_string()))
            .unwrap();
        mgr.set(h, &store, "/storage/type", &Object::string("nfs"))
            .unwrap();

        let (committed_root, base_ref) = mgr.commit(h).unwrap();
        assert_eq!(base_ref, "main");
        assert_ne!(
            committed_root, root_id,
            "committed root should differ from base"
        );

        // Speculation is consumed
        assert_eq!(mgr.count(), 0);
        assert!(mgr.get(h, &store, "/storage/type").is_err());
    }

    #[test]
    fn test_discard_is_instant() {
        let (_store, root_id) = setup();
        let mgr = SpeculationManager::new();

        // Create many speculations
        let handles: Vec<_> = (0..100)
            .map(|i| {
                mgr.create("main", root_id, Some(format!("spec-{}", i)))
                    .unwrap()
            })
            .collect();

        assert_eq!(mgr.count(), 100);

        // Discard all — should be instant (just dropping handles)
        for h in handles {
            mgr.discard(h).unwrap();
        }
        assert_eq!(mgr.count(), 0);
    }

    #[test]
    fn test_delete_in_speculation() {
        let (store, root_id) = setup();
        let mgr = SpeculationManager::new();

        let h = mgr.create("main", root_id, None).unwrap();
        mgr.delete(h, &store, "/network").unwrap();

        // Network should be gone in speculation
        assert!(mgr.get(h, &store, "/network").is_err());

        // But still exists in base
        let original = tree::tree_get(
            &store,
            &root_id,
            &agentstategraph_core::StatePath::parse("/network").unwrap(),
        );
        assert!(original.is_ok());
    }

    #[test]
    fn test_list_speculations() {
        let (_store, root_id) = setup();
        let mgr = SpeculationManager::new();

        mgr.create("main", root_id, Some("alpha".to_string()))
            .unwrap();
        mgr.create("main", root_id, Some("beta".to_string()))
            .unwrap();
        mgr.create("main", root_id, None).unwrap();

        let list = mgr.list();
        assert_eq!(list.len(), 3);
    }

    #[test]
    fn test_max_live_speculations_cap() {
        let (_store, root_id) = setup();
        let mgr = SpeculationManager::new();

        // Create up to the cap — these should all succeed.
        for i in 0..MAX_LIVE_SPECULATIONS {
            mgr.create("main", root_id, Some(format!("spec-{}", i)))
                .expect("within cap");
        }
        assert_eq!(mgr.count(), MAX_LIVE_SPECULATIONS);

        // The (cap+1)th must be rejected with TooMany carrying the exact counts.
        let err = mgr
            .create("main", root_id, Some("overflow".to_string()))
            .expect_err("over cap should be rejected");
        match err {
            SpecError::TooMany { live, max } => {
                assert_eq!(live, MAX_LIVE_SPECULATIONS);
                assert_eq!(max, MAX_LIVE_SPECULATIONS);
            }
            other => panic!("expected TooMany, got {:?}", other),
        }
    }
}
