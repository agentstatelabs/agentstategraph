//! Commit generations and the walks they bound (DESIGN.md Plan F t-006).
//!
//! A commit's generation is the length of the longest path from it back to a
//! root, a root being 0, as [`crate::repo`]'s merge-base search has always
//! counted it. A child's generation is above every parent's, so a walk that
//! takes commits highest generation first has seen every descendant of a
//! commit by the time it reaches it. That lets two walks stop early:
//!
//! - **The merge base** is the first commit the walk reaches from both
//!   sides. It used to read both histories whole.
//! - **What a ref move orphans** is what the walk reaches from the old head
//!   and not from the new one, and the walk stops once everything left is
//!   reachable from the new head. The seal check used to walk the whole
//!   history from the new head.
//!
//! The storage keeps generations in a derived table
//! ([`CommitStore::commit_generations_supported`]). They're filled when first
//! needed: a walk to the nearest commits that have one, then one write. A
//! commit whose history reaches a commit the store doesn't hold (a shallow
//! boundary) gets a generation for the walk at hand but isn't stored, since
//! the missing commit's own history could make it larger.
//!
//! [`CommitStore::commit_generations_supported`]: agentstategraph_storage::CommitStore::commit_generations_supported

use std::collections::{BinaryHeap, HashMap, HashSet};

use agentstategraph_core::ObjectId;

use crate::repo::{EpochViolation, RepoError, Repository};

/// How many commits [`Repository::generations_of`] reads one at a time
/// before it walks the rest of the history in bulk.
const FILL_STEPS: usize = 512;

/// Reached from the first side of a walk.
const FIRST: u8 = 1;
/// Reached from the second side.
const SECOND: u8 = 2;

impl Repository {
    /// Whether the storage keeps generations, so the bounded walks apply.
    pub(crate) fn generations_supported(&self) -> bool {
        self.taint_storage().commit_generations_supported()
    }

    /// The generation of each of `ids`, filling and storing any the storage
    /// doesn't have yet. Call only when [`Self::generations_supported`].
    pub(crate) fn generations_of(
        &self,
        ids: &[ObjectId],
    ) -> Result<HashMap<ObjectId, u64>, RepoError> {
        let store = self.taint_storage();
        let mut known: HashMap<ObjectId, u64> = HashMap::new();
        let mut wanted: Vec<ObjectId> = Vec::new();
        for (id, generation) in ids.iter().zip(store.commit_generations(ids)?) {
            match generation {
                Some(g) => {
                    known.insert(*id, g);
                }
                None => wanted.push(*id),
            }
        }
        if wanted.is_empty() {
            return Ok(known);
        }

        // An iterative post-order walk down to commits with a stored
        // generation, a commit at a time: what a store that keeps up needs,
        // the commits since the last walk. Past FILL_STEPS commits the
        // history is mostly unfilled (a store from before generations, or one
        // just synced), and one bulk walk of it is cheaper than a lookup per
        // commit.
        let stored = known.clone();
        let mut partial: HashSet<ObjectId> = HashSet::new();
        let mut parents_of: HashMap<ObjectId, Vec<ObjectId>> = HashMap::new();
        let mut fresh: Vec<(ObjectId, u64)> = Vec::new();
        let mut stack: Vec<(ObjectId, bool)> = wanted.iter().map(|id| (*id, false)).collect();
        let mut steps = 0usize;
        while let Some((id, expanded)) = stack.pop() {
            if known.contains_key(&id) {
                continue;
            }
            if expanded {
                let parents = &parents_of[&id];
                let generation = parents
                    .iter()
                    .map(|p| known.get(p).copied().unwrap_or(0) + 1)
                    .max()
                    .unwrap_or(0);
                if parents.iter().any(|p| partial.contains(p)) {
                    partial.insert(id);
                } else {
                    fresh.push((id, generation));
                }
                known.insert(id, generation);
                continue;
            }
            steps += 1;
            if steps > FILL_STEPS {
                // From the stored generations only: what this walk computed
                // includes commits above a missing one, which mustn't be
                // taken as settled.
                return self.fill_generations_in_bulk(ids, stored);
            }
            let Some(commit) = store.get_commit(&id)? else {
                // Not here: a root for this walk, and nothing above it is
                // stored.
                partial.insert(id);
                known.insert(id, 0);
                continue;
            };
            let unknown: Vec<ObjectId> = commit
                .parents
                .iter()
                .filter(|p| !known.contains_key(*p))
                .copied()
                .collect();
            for (p, generation) in unknown.iter().zip(store.commit_generations(&unknown)?) {
                if let Some(g) = generation {
                    known.insert(*p, g);
                }
            }
            stack.push((id, true));
            stack.extend(
                commit
                    .parents
                    .iter()
                    .filter(|p| !known.contains_key(*p))
                    .map(|p| (*p, false)),
            );
            parents_of.insert(id, commit.parents);
        }
        // Storing them only saves the next walk, so a failure doesn't fail
        // this one: a GC sweep, say, holding the write lock while it asks
        // for merge bases.
        for chunk in fresh.chunks(10_000) {
            if let Err(e) = store.set_commit_generations(chunk) {
                tracing::debug!(error = %e, "couldn't store commit generations");
                break;
            }
        }
        Ok(known)
    }

    /// [`Self::generations_of`] for a mostly unfilled history: one bulk walk
    /// of each wanted commit's whole history ([`CommitStore::list_commits_dag`],
    /// a single query on Postgres and SQLite), the generations it holds
    /// looked up in batches, and the rest computed and stored. `known` has
    /// what was found so far.
    ///
    /// [`CommitStore::list_commits_dag`]: agentstategraph_storage::CommitStore::list_commits_dag
    fn fill_generations_in_bulk(
        &self,
        ids: &[ObjectId],
        mut known: HashMap<ObjectId, u64>,
    ) -> Result<HashMap<ObjectId, u64>, RepoError> {
        let store = self.taint_storage();
        let mut parents_of: HashMap<ObjectId, Vec<ObjectId>> = HashMap::new();
        for id in ids {
            if known.contains_key(id) || parents_of.contains_key(id) {
                continue;
            }
            let walk = store.list_commits_dag(id, usize::MAX)?;
            for commit in walk.commits {
                parents_of.entry(commit.id).or_insert(commit.parents);
            }
        }
        let unfilled: Vec<ObjectId> = parents_of
            .keys()
            .filter(|id| !known.contains_key(*id))
            .copied()
            .collect();
        for chunk in unfilled.chunks(10_000) {
            for (id, generation) in chunk.iter().zip(store.commit_generations(chunk)?) {
                if let Some(g) = generation {
                    known.insert(*id, g);
                }
            }
        }
        // Post-order over the walked commits. A parent neither walked nor
        // with a stored generation isn't in the store.
        let mut partial: HashSet<ObjectId> = HashSet::new();
        let mut fresh: Vec<(ObjectId, u64)> = Vec::new();
        let mut stack: Vec<(ObjectId, bool)> = ids.iter().map(|id| (*id, false)).collect();
        while let Some((id, expanded)) = stack.pop() {
            if known.contains_key(&id) {
                continue;
            }
            let Some(parents) = parents_of.get(&id) else {
                partial.insert(id);
                known.insert(id, 0);
                continue;
            };
            if expanded {
                let generation = parents
                    .iter()
                    .map(|p| known.get(p).copied().unwrap_or(0) + 1)
                    .max()
                    .unwrap_or(0);
                if parents.iter().any(|p| partial.contains(p)) {
                    partial.insert(id);
                } else {
                    fresh.push((id, generation));
                }
                known.insert(id, generation);
                continue;
            }
            stack.push((id, true));
            stack.extend(
                parents
                    .iter()
                    .filter(|p| !known.contains_key(*p))
                    .map(|p| (*p, false)),
            );
        }
        for chunk in fresh.chunks(10_000) {
            if let Err(e) = store.set_commit_generations(chunk) {
                tracing::debug!(error = %e, "couldn't store commit generations");
                break;
            }
        }
        Ok(known)
    }

    /// The merge base of `a` and `b` by a walk in generation order: the
    /// common ancestor with the highest generation, the larger id breaking a
    /// tie, as the full search picks it. `None` when they share no history.
    pub(crate) fn merge_base_by_generation(
        &self,
        a: &ObjectId,
        b: &ObjectId,
    ) -> Result<Option<ObjectId>, RepoError> {
        let mut walk = Walk::new(self, &[(*a, FIRST), (*b, SECOND)])?;
        while let Some((id, flags)) = walk.next()? {
            if flags == FIRST | SECOND {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    /// The commits reachable from `old` and not from `new`: what moving a
    /// ref from `old` to `new` would orphan. The walk stops once every commit
    /// left to visit is reachable from `new`, so it reads the commits since
    /// the two diverged, not the history before.
    pub(crate) fn orphaned_by_move(
        &self,
        old: &ObjectId,
        new: &ObjectId,
    ) -> Result<Vec<ObjectId>, RepoError> {
        let mut walk = Walk::new(self, &[(*old, FIRST), (*new, SECOND)])?;
        let mut orphaned = Vec::new();
        while walk.has_any_without(SECOND) {
            let Some((id, flags)) = walk.next()? else {
                break;
            };
            if flags == FIRST {
                orphaned.push(id);
            }
        }
        Ok(orphaned)
    }

    /// [`Self::check_epoch_seal_violations`] for a move of the active
    /// namespace's ref from `old` to `new`, asking only about the commits the
    /// move would orphan, through the sealed-commit index. A sealed commit
    /// the store holds but that `old` didn't reach either was orphaned
    /// before, not by this move, so it isn't reported here.
    pub(crate) fn seal_violations_of_move(
        &self,
        old: &ObjectId,
        new: &ObjectId,
    ) -> Result<Vec<EpochViolation>, RepoError> {
        let orphaned = self.orphaned_by_move(old, new)?;
        if orphaned.is_empty() {
            return Ok(Vec::new());
        }
        let ns = self.active_namespace()?;
        let mut by_epoch: HashMap<String, Vec<ObjectId>> = HashMap::new();
        for (commit, epoch) in self.taint_storage().sealed_epochs_of(&orphaned)? {
            by_epoch.entry(epoch).or_default().push(commit);
        }
        let mut violations = Vec::new();
        for (epoch_id, mut commits) in by_epoch {
            let Some(epoch) = self.taint_storage().get_epoch(&epoch_id)? else {
                continue;
            };
            let sealed = matches!(
                epoch.status,
                agentstategraph_core::EpochStatus::Sealed
                    | agentstategraph_core::EpochStatus::Archived
            );
            if sealed && Self::epoch_binds_namespace(&epoch, &ns) {
                commits.sort();
                violations.push((
                    epoch.created_at,
                    EpochViolation {
                        epoch_id,
                        unreachable_commits: commits,
                    },
                ));
            }
        }
        // Most recent first, as the epochs are listed.
        violations.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.epoch_id.cmp(&b.1.epoch_id)));
        Ok(violations.into_iter().map(|(_, v)| v).collect())
    }
}

/// A walk of the commit graph in generation order, highest first, carrying
/// which sides reached each commit. A commit's flags are final when it's
/// taken: every descendant has a higher generation and was taken first.
struct Walk<'a> {
    repo: &'a Repository,
    heap: BinaryHeap<(u64, ObjectId)>,
    flags: HashMap<ObjectId, u8>,
}

impl<'a> Walk<'a> {
    fn new(repo: &'a Repository, starts: &[(ObjectId, u8)]) -> Result<Self, RepoError> {
        let ids: Vec<ObjectId> = starts.iter().map(|(id, _)| *id).collect();
        let generations = repo.generations_of(&ids)?;
        let mut walk = Walk {
            repo,
            heap: BinaryHeap::new(),
            flags: HashMap::new(),
        };
        for (id, flag) in starts {
            let entry = walk.flags.entry(*id).or_insert(0);
            if *entry == 0 {
                walk.heap.push((generations[id], *id));
            }
            *entry |= flag;
        }
        Ok(walk)
    }

    /// Whether a commit still to be taken lacks `flag`.
    fn has_any_without(&self, flag: u8) -> bool {
        self.heap
            .iter()
            .any(|(_, id)| self.flags.get(id).copied().unwrap_or(0) & flag == 0)
    }

    /// Take the next commit and pass its flags to its parents.
    fn next(&mut self) -> Result<Option<(ObjectId, u8)>, RepoError> {
        let Some((_, id)) = self.heap.pop() else {
            return Ok(None);
        };
        let flags = self.flags[&id];
        let parents = match self.repo.taint_storage().get_commit(&id)? {
            Some(commit) => commit.parents,
            None => Vec::new(),
        };
        if !parents.is_empty() {
            let generations = self.repo.generations_of(&parents)?;
            for p in parents {
                let entry = self.flags.entry(p).or_insert(0);
                if *entry == 0 {
                    self.heap.push((generations[&p], p));
                }
                *entry |= flags;
            }
        }
        Ok(Some((id, flags)))
    }
}
