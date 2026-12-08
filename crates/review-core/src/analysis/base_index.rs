//! Exact evidence shared by analyses of the same base tree.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::mem::size_of;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, TryLockError};

use super::build::LazyBlobs;
use super::copies::{BaseLine, LineId, MAX_ANCHOR_OCCURRENCES, OriginFile, lines, text};
use super::{Checkpoints, check_cancelled};
use crate::error::Error;
use crate::git::{Blob, MAX_TEXT_BLOB_BYTES, Repo, TreeBlob, TreeMap};
use crate::ids::ObjectId;
use crate::text::anchorable;

const BASE_INDEX_BYTES: usize = 512 << 20;
const ARC_HEADER_BYTES: usize = 2 * size_of::<usize>();

/// The single tree index that the review's memo shares with its clones.
///
/// A builder owns the catalog until it installs the replacement.
/// Contending readers scan independently.
#[derive(Debug, Clone)]
pub(super) struct SharedBaseIndex {
    slot: Arc<Mutex<Slot>>,
    trees: TreeMap,
    limit: usize,
    #[cfg(test)]
    builds: Arc<AtomicUsize>,
    #[cfg(test)]
    contentions: Arc<AtomicUsize>,
}

impl Default for SharedBaseIndex {
    fn default() -> Self {
        Self {
            slot: Arc::default(),
            trees: TreeMap::default(),
            limit: BASE_INDEX_BYTES,
            #[cfg(test)]
            builds: Arc::default(),
            #[cfg(test)]
            contentions: Arc::default(),
        }
    }
}

#[derive(Debug, Default)]
enum Slot {
    #[default]
    Empty,
    Building,
    Kept(Box<Kept>),
}

#[derive(Debug)]
struct Kept {
    tree: ObjectId,
    /// None when the tree's complete index exceeded the budget.
    index: Option<Arc<BaseIndex>>,
}

/// Reserves the slot without holding its mutex across Git or cancellation callbacks.
struct BuildSlot<'a>(Option<&'a Mutex<Slot>>);

impl BuildSlot<'_> {
    fn install(mut self, kept: Kept) {
        if let Some(slot) = self.0.take() {
            let kept = Box::new(kept);
            *slot.lock().unwrap_or_else(PoisonError::into_inner) = Slot::Kept(kept);
        }
    }
}

impl Drop for BuildSlot<'_> {
    fn drop(&mut self) {
        if let Some(slot) = self.0.take() {
            *slot.lock().unwrap_or_else(PoisonError::into_inner) = Slot::Empty;
        }
    }
}

impl SharedBaseIndex {
    #[cfg(test)]
    pub(super) fn with_limit(limit: usize) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(super) fn charged_bytes(&self) -> Option<usize> {
        let slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        let Slot::Kept(kept) = &*slot else {
            return None;
        };
        Some(kept.index.as_ref()?.charged_bytes)
    }

    #[cfg(test)]
    pub(super) fn is_indexed(&self) -> bool {
        self.charged_bytes().is_some()
    }

    #[cfg(test)]
    pub(super) fn builds(&self) -> usize {
        self.builds.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn contentions(&self) -> usize {
        self.contentions.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn summary_reads(&self) -> Option<usize> {
        let slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        let Slot::Kept(kept) = &*slot else {
            return None;
        };
        Some(kept.index.as_ref()?.summary_reads)
    }

    #[cfg(test)]
    pub(super) fn while_locked<T>(&self, work: impl FnOnce() -> T) -> T {
        let _slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        work()
    }

    #[cfg(test)]
    pub(super) fn lock_is_free(&self) -> bool {
        self.slot.try_lock().is_ok()
    }

    /// Returns the shared bounded `snapshot -> tree` map for replay and live completion.
    pub(super) fn trees(&self) -> TreeMap {
        self.trees.clone()
    }

    /// Resolves and memoizes the immutable root tree OID of `snapshot`.
    pub(super) fn tree_of(&self, repo: &Repo, snapshot: &ObjectId) -> Result<ObjectId, Error> {
        self.trees.tree_of(repo, snapshot)
    }

    /// Returns the shared index for `base`, or `None` when the base needs an exact scan.
    pub(super) fn get_or_build(
        &self,
        base: &ObjectId,
        blobs: &mut LazyBlobs,
        base_obsolete: &dyn Fn(&ObjectId) -> bool,
    ) -> Result<Option<Arc<BaseIndex>>, Error> {
        let tree = self.tree_of(blobs.repo(), base)?;
        let mut slot = match self.slot.try_lock() {
            Ok(slot) => slot,
            Err(TryLockError::WouldBlock) => {
                #[cfg(test)]
                self.contentions.fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            }
            Err(TryLockError::Poisoned(err)) => err.into_inner(),
        };
        match &*slot {
            Slot::Building => return Ok(None),
            Slot::Kept(kept) if kept.tree == tree => {
                return Ok(kept.index.as_ref().map(Arc::clone));
            }
            Slot::Empty | Slot::Kept(_) => {}
        }
        let previous = match std::mem::replace(&mut *slot, Slot::Building) {
            Slot::Kept(mut kept) => match kept.index.take().map(Arc::try_unwrap) {
                Some(Ok(index)) => Some(index),
                Some(Err(index)) => {
                    kept.index = Some(index);
                    *slot = Slot::Kept(kept);
                    return Ok(None);
                }
                None => None,
            },
            Slot::Empty | Slot::Building => None,
        };
        drop(slot);
        let building = BuildSlot(Some(&self.slot));
        let previous = previous.map(|index| index.catalog);
        let reused_catalog = previous.is_some();
        #[cfg(test)]
        self.builds.fetch_add(1, Ordering::Relaxed);
        let obsolete = || base_obsolete(&tree);
        let index =
            BaseIndex::rebuild(&obsolete, &tree, blobs, previous, self.limit)?.map(Arc::new);
        check_cancelled(&obsolete)?;
        if let Some(index) = &index {
            tracing::info!(base_index_bytes = index.charged_bytes, "built base index");
        }
        let result = index.as_ref().map(Arc::clone);
        // A reused catalog can use up the budget before a fresh build would.
        if index.is_some() || !reused_catalog {
            building.install(Kept { tree, index });
        }
        Ok(result)
    }
}

/// One eligible file of the base tree, pairing its optional UTF-8 path with its exact line IDs.
#[derive(Debug)]
struct OriginEntry {
    path: Option<String>,
    lines: Arc<Vec<Option<LineId>>>,
}

/// Trimmed witness counts, exact copy anchors, and origin line tables for one base tree.
#[derive(Debug, Default)]
pub(super) struct BaseIndex {
    catalog: BlobCatalog,
    counts: Vec<u8>,
    anchors: Vec<Anchors>,
    origins: Vec<OriginEntry>,
    charged_bytes: usize,
    #[cfg(test)]
    summary_reads: usize,
}

impl BaseIndex {
    fn rebuild(
        obsolete: &dyn Fn() -> bool,
        tree: &ObjectId,
        blobs: &mut LazyBlobs,
        previous: Option<BlobCatalog>,
        limit: usize,
    ) -> Result<Option<Self>, Error> {
        check_cancelled(obsolete)?;
        let entries = blobs.repo().tree_blobs(tree)?;
        check_cancelled(obsolete)?;
        let mut catalog = previous.unwrap_or_default();
        catalog.keep_referenced(&entries, obsolete)?;
        Self::build(obsolete, tree, blobs, &entries, catalog, limit)
    }

    fn build(
        obsolete: &dyn Fn() -> bool,
        tree: &ObjectId,
        blobs: &mut LazyBlobs,
        entries: &[TreeBlob],
        catalog: BlobCatalog,
        limit: usize,
    ) -> Result<Option<Self>, Error> {
        let mut budget = Budget(limit);
        let fixed_bytes = size_of::<Kept>() + ARC_HEADER_BYTES + size_of::<Self>();
        if budget
            .take(fixed_bytes + tree.as_str().len() + catalog.charged_bytes())
            .is_none()
        {
            return Ok(None);
        }
        let mut index = Self {
            catalog,
            ..Self::default()
        };
        let checkpoints = Checkpoints::new(obsolete);
        for entry in entries {
            check_cancelled(obsolete)?;
            if entry.size > MAX_TEXT_BLOB_BYTES {
                continue;
            }
            if !index.catalog.summaries.contains_key(&entry.oid) {
                #[cfg(test)]
                {
                    index.summary_reads += 1;
                }
                let content = blobs.read(&entry.oid)?;
                if !index
                    .catalog
                    .summarize(&entry.oid, content, &mut budget, &checkpoints)?
                {
                    return Ok(None);
                }
            }
            if !index.add_path(entry, &mut budget, &checkpoints)? {
                return Ok(None);
            }
        }
        index.charged_bytes = budget.spent(limit);
        Ok(Some(index))
    }

    fn add_path(
        &mut self,
        entry: &TreeBlob,
        budget: &mut Budget,
        checkpoints: &Checkpoints<'_>,
    ) -> Result<bool, Error> {
        let Some(summary) = self.catalog.summaries.get(&entry.oid) else {
            return Ok(false);
        };
        let Some(summary) = summary else {
            return Ok(true);
        };
        let lines = &self.catalog.lines;
        let Ok(file) = u32::try_from(self.origins.len()) else {
            return Ok(false);
        };
        let needed = self.origins.len() + 1;
        if budget
            .grow_vec(&mut self.counts, lines.trimmed.len())
            .is_none()
            || budget
                .grow_vec(&mut self.anchors, lines.exact.len())
                .is_none()
            || budget.grow_vec(&mut self.origins, needed).is_none()
            || budget
                .take(entry.path.as_ref().map_or(0, String::len))
                .is_none()
        {
            return Ok(false);
        }
        self.counts.resize(lines.trimmed.len(), 0);
        self.anchors
            .resize_with(lines.exact.len(), || Anchors::Absent);
        self.origins.push(OriginEntry {
            path: entry.path.clone(),
            lines: Arc::clone(summary),
        });
        // Every path contributes its occurrences, even when it shares a summary with another.
        for (line, exact) in summary.iter().enumerate() {
            checkpoints.step()?;
            let Some(exact) = *exact else {
                continue;
            };
            let Some(&trimmed) = lines.trim_by_exact.get(exact.index()) else {
                return Ok(false);
            };
            let Some(trimmed) = trimmed else {
                continue;
            };
            let (Some(count), Some(anchors), Ok(line)) = (
                self.counts.get_mut(trimmed.index()),
                self.anchors.get_mut(exact.index()),
                u32::try_from(line),
            ) else {
                return Ok(false);
            };
            *count = count.saturating_add(1);
            if anchors.push(BaseLine { file, line }, budget).is_none() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn count(&self, trimmed: &str) -> u8 {
        self.catalog
            .lines
            .trimmed
            .get(trimmed)
            .and_then(|&id| self.counts.get(id.index()))
            .copied()
            .unwrap_or_default()
    }

    pub(super) fn exact_id(&self, exact: &str) -> Option<LineId> {
        self.catalog.lines.exact.get(exact).copied()
    }

    pub(super) fn anchors(&self, exact: LineId) -> Option<&[BaseLine]> {
        match self.anchors.get(exact.index()) {
            None | Some(Anchors::Absent | Anchors::Common) => None,
            Some(Anchors::One(position)) => Some(std::slice::from_ref(position)),
            Some(Anchors::Rare(positions)) => Some(positions.as_slice()),
        }
    }

    pub(super) fn origin(&self, file: u32) -> Option<OriginFile<'_>> {
        let entry = self.origins.get(file as usize)?;
        Some(OriginFile {
            path: entry.path.as_deref(),
            lines: entry.lines.as_slice(),
        })
    }
}

/// The summaries and the line IDs they refer to, kept together across base changes.
#[derive(Debug, Default)]
struct BlobCatalog {
    summaries: HashMap<ObjectId, Option<Arc<Vec<Option<LineId>>>>>,
    lines: InternedLines,
}

impl BlobCatalog {
    fn keep_referenced(
        &mut self,
        entries: &[TreeBlob],
        obsolete: &dyn Fn() -> bool,
    ) -> Result<(), Error> {
        if self.summaries.is_empty() {
            return Ok(());
        }
        let before = self.summaries.len();
        let referenced: HashSet<_> = entries
            .iter()
            .filter(|entry| entry.size <= MAX_TEXT_BLOB_BYTES)
            .map(|entry| &entry.oid)
            .collect();
        self.summaries.retain(|oid, _| referenced.contains(oid));
        if self.summaries.len() == before {
            return Ok(());
        }
        self.summaries.shrink_to_fit();
        self.compact_lines(obsolete)
    }

    /// Drops dead IDs and rewrites surviving summaries in place.
    fn compact_lines(&mut self, obsolete: &dyn Fn() -> bool) -> Result<(), Error> {
        let mut exact = Remap::new(self.lines.exact.len());
        let mut trimmed = Remap::new(self.lines.trimmed.len());
        let checkpoints = Checkpoints::new(obsolete);
        for summary in self.summaries.values().flatten() {
            check_cancelled(obsolete)?;
            for line in summary.iter() {
                checkpoints.step()?;
                if let Some(line) = *line {
                    exact.keep(line);
                }
            }
        }
        exact.number();
        let mut exact_index = 0;
        self.lines.trim_by_exact.retain(|&trimmed_id| {
            let keep = exact.get(exact_index).is_some();
            exact_index += 1;
            if keep && let Some(trimmed_id) = trimmed_id {
                trimmed.keep(trimmed_id);
            }
            keep
        });
        trimmed.number();
        for trimmed_id in self.lines.trim_by_exact.iter_mut().flatten() {
            trimmed.rewrite(trimmed_id);
        }
        self.lines.trim_by_exact.shrink_to_fit();
        self.lines.text_bytes =
            exact.compact(&mut self.lines.exact) + trimmed.compact(&mut self.lines.trimmed);

        for summary in self.summaries.values_mut().flatten() {
            check_cancelled(obsolete)?;
            for line in Arc::make_mut(summary) {
                checkpoints.step()?;
                if let Some(line) = line {
                    exact.rewrite(line);
                }
            }
        }
        Ok(())
    }

    fn charged_bytes(&self) -> usize {
        table_bytes(&self.summaries)
            + self.lines.charged_bytes()
            + self
                .summaries
                .iter()
                .map(|(oid, summary)| {
                    oid.as_str().len()
                        + summary.as_ref().map_or(0, |lines| {
                            ARC_HEADER_BYTES
                                + size_of::<Vec<Option<LineId>>>()
                                + lines.capacity() * size_of::<Option<LineId>>()
                        })
                })
                .sum::<usize>()
    }

    fn summarize(
        &mut self,
        oid: &ObjectId,
        content: Blob,
        budget: &mut Budget,
        checkpoints: &Checkpoints<'_>,
    ) -> Result<bool, Error> {
        if budget.grow_map(&mut self.summaries).is_none()
            || budget.take(oid.as_str().len()).is_none()
        {
            return Ok(false);
        }
        // A blob with no anchorable line can neither witness a move nor anchor a copy.
        let mut summary = None;
        if let Blob::Content(bytes) = content
            && text(&bytes)
        {
            for line in lines(&bytes) {
                checkpoints.step()?;
                if line.is_some_and(anchorable) {
                    summary = Some(Vec::new());
                    break;
                }
            }
            if let Some(summary) = &mut summary {
                if budget
                    .take(ARC_HEADER_BYTES + size_of::<Vec<Option<LineId>>>())
                    .is_none()
                {
                    return Ok(false);
                }
                for exact in lines(&bytes) {
                    checkpoints.step()?;
                    let id = if let Some(exact) = exact {
                        let Some(id) = self.lines.intern(exact, budget) else {
                            return Ok(false);
                        };
                        Some(id)
                    } else {
                        None
                    };
                    let needed = summary.len() + 1;
                    if budget.grow_vec(summary, needed).is_none() {
                        return Ok(false);
                    }
                    summary.push(id);
                }
            }
        }
        self.summaries.insert(oid.clone(), summary.map(Arc::new));
        Ok(true)
    }
}

/// The new IDs of the surviving entries of one dense line table.
struct Remap(Vec<Option<LineId>>);

impl Remap {
    fn new(count: usize) -> Self {
        Self(vec![None; count])
    }

    fn keep(&mut self, old: LineId) {
        if let Some(id) = self.0.get_mut(old.index()) {
            *id = Some(old);
        }
    }

    fn number(&mut self) {
        for (next, id) in (0..).zip(self.0.iter_mut().filter(|id| id.is_some())) {
            *id = LineId::from_index(next);
        }
    }

    fn get(&self, old: usize) -> Option<LineId> {
        self.0.get(old).copied().flatten()
    }

    fn rewrite(&self, id: &mut LineId) {
        if let Some(next) = self.get(id.index()) {
            *id = next;
        }
    }

    fn compact(&self, table: &mut HashMap<Box<str>, LineId>) -> usize {
        let mut text_bytes = 0;
        table.retain(|text, id| {
            let Some(next) = self.get(id.index()) else {
                return false;
            };
            *id = next;
            text_bytes += text.len();
            true
        });
        table.shrink_to_fit();
        text_bytes
    }
}

#[derive(Debug, Default)]
struct InternedLines {
    exact: HashMap<Box<str>, LineId>,
    trimmed: HashMap<Box<str>, LineId>,
    trim_by_exact: Vec<Option<LineId>>,
    text_bytes: usize,
}

impl InternedLines {
    fn intern(&mut self, exact: &str, budget: &mut Budget) -> Option<LineId> {
        if let Some(&id) = self.exact.get(exact) {
            return Some(id);
        }
        let trimmed_id = if anchorable(exact) {
            let trimmed = exact.trim();
            let id = if let Some(&id) = self.trimmed.get(trimmed) {
                id
            } else {
                let id = LineId::from_index(self.trimmed.len())?;
                budget.grow_map(&mut self.trimmed)?;
                budget.take(trimmed.len())?;
                self.text_bytes += trimmed.len();
                self.trimmed.insert(trimmed.into(), id);
                id
            };
            Some(id)
        } else {
            None
        };
        let id = LineId::from_index(self.exact.len())?;
        budget.grow_map(&mut self.exact)?;
        budget.grow_vec(&mut self.trim_by_exact, self.exact.len() + 1)?;
        budget.take(exact.len())?;
        self.text_bytes += exact.len();
        self.exact.insert(exact.into(), id);
        self.trim_by_exact.push(trimmed_id);
        Some(id)
    }

    fn charged_bytes(&self) -> usize {
        table_bytes(&self.exact)
            + table_bytes(&self.trimmed)
            + self.trim_by_exact.capacity() * size_of::<Option<LineId>>()
            + self.text_bytes
    }
}

#[derive(Debug)]
enum Anchors {
    Absent,
    One(BaseLine),
    Rare(Vec<BaseLine>),
    Common,
}

impl Anchors {
    fn push(&mut self, position: BaseLine, budget: &mut Budget) -> Option<()> {
        match self {
            Self::Absent => *self = Self::One(position),
            Self::One(first) => {
                let mut positions = Vec::new();
                budget.grow_vec(&mut positions, 2)?;
                positions.extend([*first, position]);
                *self = Self::Rare(positions);
            }
            Self::Rare(positions) if positions.len() == MAX_ANCHOR_OCCURRENCES => {
                budget.refund(positions.capacity() * size_of::<BaseLine>());
                *self = Self::Common;
            }
            Self::Rare(positions) => {
                let needed = positions.len() + 1;
                budget.grow_vec(positions, needed)?;
                positions.push(position);
            }
            Self::Common => {}
        }
        Some(())
    }
}

/// The bytes left for retained index allocations, including unused collection capacity.
struct Budget(usize);

impl Budget {
    fn spent(&self, limit: usize) -> usize {
        limit - self.0
    }

    fn refund(&mut self, bytes: usize) {
        self.0 += bytes;
    }

    fn take(&mut self, bytes: usize) -> Option<()> {
        self.0 = self.0.checked_sub(bytes)?;
        Some(())
    }

    fn grow_vec<T>(&mut self, values: &mut Vec<T>, needed: usize) -> Option<()> {
        let old = values.capacity();
        if needed > old {
            // Round to the next power of two so a compacted vector never overshoots a fresh one.
            let planned = needed.checked_next_power_of_two()?;
            if (planned - old) * size_of::<T>() > self.0 {
                return None;
            }
            values.try_reserve_exact(planned - values.len()).ok()?;
            self.take((values.capacity() - old) * size_of::<T>())?;
        }
        Some(())
    }

    fn grow_map<K: Eq + Hash, V>(&mut self, map: &mut HashMap<K, V>) -> Option<()> {
        if map.len() == map.capacity() {
            let old = table_bytes(map);
            let planned = table_bytes_for::<K, V>(map.len() + 1);
            if planned.saturating_sub(old) > self.0 {
                return None;
            }
            map.try_reserve(1).ok()?;
            self.take(table_bytes(map).saturating_sub(old))?;
        }
        Some(())
    }
}

fn table_bytes<K, V>(map: &HashMap<K, V>) -> usize {
    table_bytes_for::<K, V>(map.capacity())
}

/// Estimates the bucket allocation behind the standard map's reported capacity.
///
/// The small tables have four or eight buckets.
/// Larger tables use power-of-two bucket counts and leave one slot in eight empty.
fn table_bytes_for<K, V>(capacity: usize) -> usize {
    let buckets = match capacity {
        0 => return 0,
        1..=3 => 4,
        4..=7 => 8,
        _ => (capacity + capacity.div_ceil(7)).next_power_of_two(),
    };
    (size_of::<(K, V)>() + 1) * buckets + 16
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use color_eyre::eyre;

    use super::{BaseIndex, BlobCatalog, Budget, Checkpoints, LazyBlobs, SharedBaseIndex};
    use crate::error::Error;
    use crate::git::{Blob, Repo, TreeBlob};
    use crate::ids::ObjectId;
    use crate::testing::{committed, git};

    #[test]
    fn a_budget_rejection_after_catalog_reuse_allows_a_fresh_build() -> eyre::Result<()> {
        let survivor = ["survivor();\n", &"\n".repeat(512)].concat();
        let common = "common();\n".repeat(super::MAX_ANCHOR_OCCURRENCES + 1);
        let old = committed(&[("z-survivor.txt", &survivor)])?;
        let new = committed(&[("a-common.txt", &common), ("z-survivor.txt", &survivor)])?;
        let old_repo = Repo::discover(old.path())?;
        let new_repo = Repo::discover(new.path())?;
        let old_base = ObjectId::parse(&git(old.path(), &["rev-parse", "HEAD"])?)?;
        let new_base = ObjectId::parse(&git(new.path(), &["rev-parse", "HEAD"])?)?;
        let mut old_blobs = LazyBlobs::new(&old_repo);
        let mut new_blobs = LazyBlobs::new(&new_repo);
        let fresh = SharedBaseIndex::default()
            .get_or_build(&new_base, &mut new_blobs, &|_| false)?
            .ok_or_else(|| eyre::eyre!("missing fresh index"))?;
        let index = SharedBaseIndex::with_limit(fresh.charged_bytes);

        assert!(
            index
                .get_or_build(&old_base, &mut old_blobs, &|_| false)?
                .is_some()
        );
        // A fresh build frees the common anchor positions before charging the survivor's summary.
        assert!(
            index
                .get_or_build(&new_base, &mut new_blobs, &|_| false)?
                .is_none()
        );
        assert!(
            index
                .get_or_build(&new_base, &mut new_blobs, &|_| false)?
                .is_some()
        );
        assert_eq!(index.summary_reads(), Some(2));

        let too_small = SharedBaseIndex::with_limit(fresh.charged_bytes - 1);
        for _ in 0..2 {
            assert!(
                too_small
                    .get_or_build(&new_base, &mut new_blobs, &|_| false)?
                    .is_none()
            );
        }
        assert_eq!(too_small.builds(), 1);
        Ok(())
    }

    #[test]
    fn dense_index_walks_check_cancellation_within_a_blob() -> eyre::Result<()> {
        let oid = ObjectId::parse(&"1".repeat(40))?;
        let blank = "\n".repeat(2 * Checkpoints::INTERVAL);
        let dense = ["source();\n", &blank].concat();
        let checks = &Cell::new(0);
        let cancel_at = |limit| {
            checks.set(0);
            move || {
                checks.set(checks.get() + 1);
                checks.get() == limit
            }
        };
        for bytes in [blank.as_bytes(), dense.as_bytes()] {
            assert!(matches!(
                BlobCatalog::default().summarize(
                    &oid,
                    Blob::Content(bytes.to_vec()),
                    &mut Budget(usize::MAX),
                    &Checkpoints::new(&cancel_at(2)),
                ),
                Err(Error::AnalysisCancelled)
            ));
        }

        let mut index = BaseIndex::default();
        let mut budget = Budget(usize::MAX);
        assert!(index.catalog.summarize(
            &oid,
            Blob::Content(dense.as_bytes().to_vec()),
            &mut budget,
            &Checkpoints::new(&|| false),
        )?);
        let entry = TreeBlob {
            oid,
            path: Some("source.txt".to_owned()),
            size: u64::try_from(dense.len())?,
        };
        assert!(matches!(
            index.add_path(&entry, &mut budget, &Checkpoints::new(&cancel_at(2))),
            Err(Error::AnalysisCancelled)
        ));
        drop(index.origins);
        // The second walk starts after the first walk and both summary boundary checks.
        let before_rewrite = 2 + dense.lines().count().div_ceil(Checkpoints::INTERVAL);
        for limit in [3, before_rewrite + 1] {
            assert!(matches!(
                index.catalog.compact_lines(&cancel_at(limit)),
                Err(Error::AnalysisCancelled)
            ));
        }
        Ok(())
    }
}
