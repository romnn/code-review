//! Scoped Git reuse for one analysis, correspondence, or history replay: one lazily started
//! `git cat-file --batch` reader, a small bounded `snapshot -> tree` map, and bounded tree-pair
//! `git diff-tree --stdin` lookahead windows.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use super::{DiffRenames, LazyBlobReader, RawChange, Repo};
use crate::error::Error;
use crate::ids::ObjectId;

/// Maximum immutable `snapshot -> tree` mappings retained before clearing.
const TREE_MAP_LIMIT: usize = 512;

/// Maximum unique snapshot pairs requested in one speculative `git diff-tree --stdin` window.
///
/// Keeps buffered raw diffs small and bounds redundant work when a Git warning triggers fallback.
const DIFF_WINDOW_PAIRS: usize = 16;

/// Small bounded `snapshot -> root tree` map shared across replay and live completion.
#[derive(Debug, Clone, Default)]
pub(crate) struct TreeMap {
    entries: Arc<Mutex<HashMap<ObjectId, ObjectId>>>,
}

impl TreeMap {
    /// Returns the cached root tree OID of `snapshot`, if known.
    pub(crate) fn cached(&self, snapshot: &ObjectId) -> Option<ObjectId> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(snapshot)
            .cloned()
    }

    /// Resolves and memoizes the immutable root tree OID of `snapshot`.
    pub(crate) fn tree_of(&self, repo: &Repo, snapshot: &ObjectId) -> Result<ObjectId, Error> {
        if let Some(tree) = self.cached(snapshot) {
            return Ok(tree);
        }
        let tree = repo.tree_of(snapshot)?;
        self.remember(snapshot.clone(), tree.clone());
        Ok(tree)
    }

    /// Records a resolved `snapshot -> tree` mapping, clearing the map when full.
    pub(crate) fn remember(&self, snapshot: ObjectId, tree: ObjectId) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if entries.len() >= TREE_MAP_LIMIT && !entries.contains_key(&snapshot) {
            entries.clear();
        }
        entries.insert(snapshot, tree);
    }
}

/// Bounded diff-prefetch window for one [`DiffRenames`] policy.
#[derive(Default)]
struct PolicyWindow {
    upcoming: Vec<(ObjectId, ObjectId)>,
    cursor: usize,
    last_miss: Option<usize>,
    window_active: bool,
    buffered: HashMap<(ObjectId, ObjectId), Vec<RawChange>>,
}

impl PolicyWindow {
    fn set_upcoming(&mut self, pairs: Vec<(ObjectId, ObjectId)>) {
        self.upcoming = pairs;
        self.cursor = 0;
        self.last_miss = None;
        self.window_active = false;
        self.buffered.clear();
    }

    fn take(
        &mut self,
        repo: &Repo,
        renames: DiffRenames,
        trees: Option<&TreeMap>,
        base: &ObjectId,
        head: &ObjectId,
    ) -> Option<Vec<RawChange>> {
        if let Some(changes) = self.buffered.remove(&(base.clone(), head.clone())) {
            return Some(changes);
        }
        let offset =
            self.upcoming
                .get(self.cursor..)?
                .iter()
                .position(|(planned_base, planned_head)| {
                    planned_base == base && planned_head == head
                })?;
        let index = self.cursor + offset;
        let previous_consumed = self.window_active && self.buffered.is_empty();
        // Dispose of any unused diffs from the previous window before advancing.
        self.buffered.clear();

        // Batch only once two adjacent planned misses occur, or when continuing straight after a
        // previous window whose buffered diffs were all consumed; otherwise require two adjacent
        // misses again so mostly warm replays do not keep prefetching unused diffs.
        let consecutive = self.last_miss.is_some_and(|prev| index == prev + 1)
            || (previous_consumed && index == self.cursor);
        if !consecutive {
            self.window_active = false;
            self.last_miss = Some(index);
            self.cursor = index + 1;
            return None;
        }
        self.last_miss = None;

        let mut end = index;
        let mut batch: Vec<(ObjectId, ObjectId)> = Vec::new();
        let mut seen: HashSet<(&ObjectId, &ObjectId)> = HashSet::new();
        while let Some((pair_base, pair_head)) = self.upcoming.get(end) {
            if seen.insert((pair_base, pair_head)) {
                if batch.len() == DIFF_WINDOW_PAIRS {
                    break;
                }
                batch.push((pair_base.clone(), pair_head.clone()));
            }
            end += 1;
        }
        self.cursor = end;
        if batch.len() < 2 {
            self.window_active = false;
            return None;
        }

        let resolved = resolve_batch_trees(repo, trees, &batch);
        let resolved_pairs: Vec<(usize, &ObjectId, &ObjectId)> = batch
            .iter()
            .enumerate()
            .filter_map(|(batch_index, (pair_base, pair_head))| {
                Some((
                    batch_index,
                    resolved.get(pair_base)?,
                    resolved.get(pair_head)?,
                ))
            })
            .collect();
        if resolved_pairs.len() < 2 {
            self.window_active = false;
            return None;
        }
        let tree_pairs: Vec<(&ObjectId, &ObjectId)> = resolved_pairs
            .iter()
            .map(|&(_, base_tree, head_tree)| (base_tree, head_tree))
            .collect();
        let Some(diffs) = repo.try_diff_tree_batch(&tree_pairs, renames) else {
            self.window_active = false;
            return None;
        };
        self.window_active = true;
        for (&(batch_index, _, _), changes) in resolved_pairs.iter().zip(diffs) {
            if let Some(pair) = batch.get(batch_index) {
                self.buffered.insert(pair.clone(), changes);
            }
        }
        self.buffered.remove(&(base.clone(), head.clone()))
    }
}

fn resolve_batch_trees(
    repo: &Repo,
    trees: Option<&TreeMap>,
    batch: &[(ObjectId, ObjectId)],
) -> HashMap<ObjectId, ObjectId> {
    let mut resolved = HashMap::with_capacity(batch.len() * 2);
    let mut missing: Vec<&ObjectId> = Vec::new();
    let mut queued: HashSet<&ObjectId> = HashSet::new();
    for (base, head) in batch {
        for oid in [base, head] {
            if resolved.contains_key(oid) || !queued.insert(oid) {
                continue;
            }
            if let Some(tree) = trees.and_then(|map| map.cached(oid)) {
                resolved.insert(oid.clone(), tree);
            } else {
                missing.push(oid);
            }
        }
    }
    if !missing.is_empty() {
        for (snapshot, tree) in repo.resolve_trees(&missing) {
            if let Some(map) = trees {
                map.remember(snapshot.clone(), tree.clone());
            }
            resolved.insert(snapshot, tree);
        }
    }
    resolved
}

/// Scoped Git state owned by one analysis, correspondence, or replay.
///
/// Reuses a single lazily started `git cat-file --batch` reader across calls and optionally
/// prefetches bounded windows of raw diffs through Git's tree-pair `--stdin` protocol.
pub(crate) struct GitSession {
    blobs: LazyBlobReader,
    trees: Option<TreeMap>,
    configured: PolicyWindow,
    fixed: PolicyWindow,
}

impl GitSession {
    /// Creates a session with one lazy blob reader and no diff lookahead.
    pub(crate) fn new(repo: &Repo) -> Self {
        Self {
            blobs: LazyBlobReader::new(repo),
            trees: None,
            configured: PolicyWindow::default(),
            fixed: PolicyWindow::default(),
        }
    }

    /// Creates a session backed by the review memo's shared bounded [`TreeMap`].
    pub(crate) fn with_trees(repo: &Repo, trees: TreeMap) -> Self {
        Self {
            blobs: LazyBlobReader::new(repo),
            trees: Some(trees),
            configured: PolicyWindow::default(),
            fixed: PolicyWindow::default(),
        }
    }

    /// Supplies upcoming analysis and correspondence snapshot pairs for bounded window prefetching.
    pub(crate) fn plan_diffs(
        &mut self,
        analysis_pairs: Vec<(ObjectId, ObjectId)>,
        correspond_pairs: Vec<(ObjectId, ObjectId)>,
    ) {
        self.configured.set_upcoming(analysis_pairs);
        self.fixed.set_upcoming(correspond_pairs);
    }

    /// Returns the underlying repository.
    pub(crate) fn repo(&self) -> &Repo {
        self.blobs.repo()
    }

    /// Returns the session's shared lazy blob reader.
    pub(crate) fn blobs(&mut self) -> &mut LazyBlobReader {
        &mut self.blobs
    }

    /// Lists changed entries with configured rename detection, serving from the bounded tree-pair
    /// window when active and falling back to [`Repo::diff_tree`].
    pub(crate) fn diff_tree(
        &mut self,
        base: &ObjectId,
        head: &ObjectId,
    ) -> Result<Vec<RawChange>, Error> {
        if let Some(changes) = self.try_diff_tree_bounded(base, head) {
            return Ok(changes);
        }
        self.blobs.repo().diff_tree(base, head)
    }

    /// Returns raw changes for `(base, head)` only when served by the bounded tree-pair batch
    /// window, returning `None` instead of running the unbounded single-pair fallback.
    pub(crate) fn try_diff_tree_bounded(
        &mut self,
        base: &ObjectId,
        head: &ObjectId,
    ) -> Option<Vec<RawChange>> {
        let repo = self.blobs.repo();
        self.configured.take(
            repo,
            DiffRenames::Configured,
            self.trees.as_ref(),
            base,
            head,
        )
    }

    /// Restores a bounded raw diff taken from [`Self::try_diff_tree_bounded`] when speculative
    /// preparation could not reserve budget for its key list.
    pub(crate) fn restore_diff_tree(
        &mut self,
        base: ObjectId,
        head: ObjectId,
        changes: Vec<RawChange>,
    ) {
        self.configured.buffered.insert((base, head), changes);
    }

    /// Lists changed entries with fixed rename detection (`-l1000`), serving from the bounded
    /// tree-pair window when active and falling back to [`Repo::diff_tree_fixed`].
    pub(crate) fn diff_tree_fixed(
        &mut self,
        base: &ObjectId,
        head: &ObjectId,
    ) -> Result<Vec<RawChange>, Error> {
        let repo = self.blobs.repo();
        if let Some(changes) =
            self.fixed
                .take(repo, DiffRenames::Fixed, self.trees.as_ref(), base, head)
        {
            return Ok(changes);
        }
        repo.diff_tree_fixed(base, head)
    }

    /// Returns the planned analysis snapshot pair at `index`, when a replay plan is attached.
    pub(crate) fn planned_analysis(&self, index: usize) -> Option<(&ObjectId, &ObjectId)> {
        self.configured
            .upcoming
            .get(index)
            .map(|(base, head)| (base, head))
    }
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre;

    use super::*;
    use crate::testing;

    /// Advancing past a diff window discards unused prefetched entries (so revisited or skipped
    /// pairs never accumulate), and an isolated miss does not trigger speculative batching.
    #[test]
    fn policy_window_discards_unused_entries_and_skips_isolated_misses() -> eyre::Result<()> {
        let dir = testing::committed(&[("a.rs", "fn a() { 0 }\n")])?;
        let mut commits = vec![ObjectId::parse(&testing::git(
            dir.path(),
            &["rev-parse", "HEAD"],
        )?)?];
        for step in 1..=20 {
            std::fs::write(dir.path().join("a.rs"), format!("fn a() {{ {step} }}\n"))?;
            testing::git(dir.path(), &["add", "."])?;
            testing::git(dir.path(), &["commit", "-m", &format!("c{step}")])?;
            commits.push(ObjectId::parse(&testing::git(
                dir.path(),
                &["rev-parse", "HEAD"],
            )?)?);
        }
        let repo = Repo::discover(dir.path())?;
        let base = &commits[0];
        let pairs: Vec<(ObjectId, ObjectId)> = commits[1..]
            .iter()
            .map(|head| (base.clone(), head.clone()))
            .collect();

        // Isolated miss at index 0 leaves the buffer empty (no speculative prefetch).
        let trees = TreeMap::default();
        let mut session = GitSession::with_trees(&repo, trees);
        session.plan_diffs(pairs.clone(), Vec::new());
        let (first_base, first_head) = &pairs[0];
        let first = session.diff_tree(first_base, first_head)?;
        assert_eq!(first, repo.diff_tree(first_base, first_head)?);
        assert_eq!(session.configured.buffered.len(), 0);

        // Consecutive miss at index 1 opens one bounded window (pairs 1..17).
        let (second_base, second_head) = &pairs[1];
        let second = session.diff_tree(second_base, second_head)?;
        assert_eq!(second, repo.diff_tree(second_base, second_head)?);
        assert_eq!(session.configured.buffered.len(), DIFF_WINDOW_PAIRS - 1);

        // Skip pairs 2..16 (simulating warm cache hits) and request pair 17: unused entries from
        // the first window are discarded and no new window opens until two adjacent misses occur.
        let (next_base, next_head) = &pairs[17];
        let next_window = session.diff_tree(next_base, next_head)?;
        assert_eq!(next_window, repo.diff_tree(next_base, next_head)?);
        assert!(!session.configured.buffered.contains_key(&pairs[2]));
        assert_eq!(session.configured.buffered.len(), 0);
        assert!(!session.configured.window_active);

        // An adjacent miss at pair 18 opens the next bounded window (pairs 18..20).
        let (adjacent_base, adjacent_head) = &pairs[18];
        let adjacent = session.diff_tree(adjacent_base, adjacent_head)?;
        assert_eq!(adjacent, repo.diff_tree(adjacent_base, adjacent_head)?);
        assert_eq!(session.configured.buffered.len(), 1);
        assert!(session.configured.buffered.contains_key(&pairs[19]));

        // Consuming every buffered entry of a window continues straight into the next window.
        let mut cold = GitSession::with_trees(&repo, TreeMap::default());
        cold.plan_diffs(pairs.clone(), Vec::new());
        for (pair_base, pair_head) in &pairs[..=16] {
            let diff = cold.diff_tree(pair_base, pair_head)?;
            assert_eq!(diff, repo.diff_tree(pair_base, pair_head)?);
        }
        assert_eq!(cold.configured.buffered.len(), 0);
        let (cont_base, cont_head) = &pairs[17];
        let cont = cold.diff_tree(cont_base, cont_head)?;
        assert_eq!(cont, repo.diff_tree(cont_base, cont_head)?);
        assert_eq!(cold.configured.buffered.len(), 2);

        // A failed batch stops continuation without recording its last planned slot as a miss.
        let bogus_tree = ObjectId::parse(&"1".repeat(40))?;
        let bad_trees = TreeMap::default();
        bad_trees.remember(bogus_tree.clone(), bogus_tree.clone());
        let mut failing_pairs = pairs.clone();
        failing_pairs[3] = (bogus_tree, commits[4].clone());
        let mut failing = GitSession::with_trees(&repo, bad_trees);
        failing.plan_diffs(failing_pairs, Vec::new());
        let (p0_base, p0_head) = &pairs[0];
        let (p1_base, p1_head) = &pairs[1];
        failing.diff_tree(p0_base, p0_head)?;
        failing.diff_tree(p1_base, p1_head)?;
        assert_eq!(failing.configured.buffered.len(), 0);
        assert!(!failing.configured.window_active);
        assert_eq!(failing.configured.last_miss, None);
        let after_failed = failing.diff_tree(next_base, next_head)?;
        assert_eq!(after_failed, repo.diff_tree(next_base, next_head)?);
        assert_eq!(failing.configured.buffered.len(), 0);
        Ok(())
    }
}
