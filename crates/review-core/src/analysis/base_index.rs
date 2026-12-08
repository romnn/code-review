//! Exact evidence shared by analyses of the same base tree.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::mem::size_of;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, TryLockError};

use super::build::LazyBlobs;
use super::check_cancelled;
use super::copies::{BaseLine, BaseLines, BaseScope, MAX_ANCHOR_OCCURRENCES, lines, text};
use crate::error::Error;
use crate::git::{Blob, MAX_TEXT_BLOB_BYTES, TreeBlob};
use crate::ids::ObjectId;
use crate::text::anchorable;

const BASE_INDEX_BYTES: usize = 512 << 20;

/// The single tree index that the review's memo shares with its clones.
///
/// A builder owns the catalog until it installs the replacement.
/// Contending readers scan independently.
#[derive(Debug, Clone)]
pub(super) struct SharedBaseIndex {
    slot: Arc<Mutex<Slot>>,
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
    index: Option<BaseIndex>,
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

    /// Populates revision-local evidence, returning false when the base needs an exact scan.
    pub(super) fn populate(
        &self,
        scope: &BaseScope<'_>,
        blobs: &mut LazyBlobs,
        evidence: &mut BaseLines,
    ) -> Result<bool, Error> {
        check_cancelled(scope.cancelled)?;
        let tree = blobs.repo().tree_of(scope.base)?;
        let origins = self.project(&tree, blobs, evidence, scope.base_obsolete)?;
        let Some(origins) = origins else {
            return Ok(false);
        };
        evidence.read_origins(origins, blobs, scope.cancelled)?;
        Ok(true)
    }

    fn project(
        &self,
        tree: &ObjectId,
        blobs: &mut LazyBlobs,
        evidence: &mut BaseLines,
        base_obsolete: &dyn Fn(&ObjectId) -> bool,
    ) -> Result<Option<super::copies::IndexedOrigins>, Error> {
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
            Slot::Kept(kept) if &kept.tree == tree => {
                return kept
                    .index
                    .as_ref()
                    .map(|index| evidence.project_index(index))
                    .transpose();
            }
            Slot::Empty | Slot::Kept(_) => {}
        }
        let previous = std::mem::replace(&mut *slot, Slot::Building);
        drop(slot);
        let building = BuildSlot(Some(&self.slot));
        let previous = match previous {
            Slot::Kept(kept) => kept.index.map(|index| index.catalog),
            _ => None,
        };
        #[cfg(test)]
        self.builds.fetch_add(1, Ordering::Relaxed);
        let obsolete = || base_obsolete(tree);
        let index = BaseIndex::rebuild(&obsolete, tree, blobs, previous, self.limit)?;
        check_cancelled(&obsolete)?;
        let origins = index
            .as_ref()
            .map(|index| evidence.project_index(index))
            .transpose()?;
        if let Some(index) = &index {
            tracing::info!(base_index_bytes = index.charged_bytes, "built base index");
        }
        building.install(Kept {
            tree: tree.clone(),
            index,
        });
        Ok(origins)
    }
}

/// Trimmed witness counts and exact copy anchors from all eligible paths of one base tree.
#[derive(Debug, Default)]
pub(super) struct BaseIndex {
    catalog: BlobCatalog,
    counts: Vec<u8>,
    anchors: Vec<Anchors>,
    origins: Vec<TreeBlob>,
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
        if budget
            .take(size_of::<Kept>() + tree.as_str().len() + catalog.charged_bytes())
            .is_none()
        {
            return Ok(None);
        }
        let mut index = Self {
            catalog,
            ..Self::default()
        };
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
                if index
                    .catalog
                    .summarize(&entry.oid, content, &mut budget)
                    .is_none()
                {
                    return Ok(None);
                }
            }
            if index.add_path(entry, &mut budget).is_none() {
                return Ok(None);
            }
        }
        index.charged_bytes = limit - budget.0;
        Ok(Some(index))
    }

    fn add_path(&mut self, entry: &TreeBlob, budget: &mut Budget) -> Option<()> {
        let summary = self.catalog.summaries.get(&entry.oid)?;
        let lines = &self.catalog.lines;
        budget.grow_vec(&mut self.counts, lines.trimmed.len())?;
        self.counts.resize(lines.trimmed.len(), 0);
        budget.grow_vec(&mut self.anchors, lines.exact.len())?;
        self.anchors
            .resize_with(lines.exact.len(), || Anchors::Absent);
        if summary.is_empty() {
            return Some(());
        }
        let file = u32::try_from(self.origins.len()).ok()?;
        let needed = self.origins.len() + 1;
        budget.grow_vec(&mut self.origins, needed)?;
        budget.take(entry.oid.as_str().len() + entry.path.as_ref().map_or(0, String::len))?;
        self.origins.push(entry.clone());
        // Every path contributes its occurrences, even when it shares a summary with another.
        for &BlobLine { exact, line } in summary {
            let &trimmed = lines.trim_by_exact.get(exact as usize)?;
            let count = self.counts.get_mut(trimmed as usize)?;
            *count = count.saturating_add(1);
            self.anchors
                .get_mut(exact as usize)?
                .push(AnchorPosition { file, line }, budget)?;
        }
        Some(())
    }

    pub(super) fn count(&self, trimmed: &str) -> u8 {
        self.catalog
            .lines
            .trimmed
            .get(trimmed)
            .and_then(|&id| self.counts.get(id as usize))
            .copied()
            .unwrap_or_default()
    }

    pub(super) fn anchors(&self, exact: &str) -> Option<Vec<BaseLine>> {
        let positions = match self
            .catalog
            .lines
            .exact
            .get(exact)
            .and_then(|&id| self.anchors.get(id as usize))
        {
            None | Some(Anchors::Absent) => &[],
            Some(Anchors::One(position)) => std::slice::from_ref(position),
            Some(Anchors::Rare(positions)) => positions.as_slice(),
            Some(Anchors::Common) => return None,
        };
        Some(
            positions
                .iter()
                .map(|position| BaseLine {
                    file: position.file as usize,
                    line: position.line as usize,
                })
                .collect(),
        )
    }

    pub(super) fn origin(&self, file: usize) -> Option<&TreeBlob> {
        self.origins.get(file)
    }
}

/// The summaries and the line IDs they refer to, kept together across base changes.
#[derive(Debug, Default)]
struct BlobCatalog {
    summaries: HashMap<ObjectId, Vec<BlobLine>>,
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
        let referenced: HashSet<_> = entries.iter().map(|entry| &entry.oid).collect();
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
        for summary in self.summaries.values() {
            check_cancelled(obsolete)?;
            for line in summary {
                exact.keep(line.exact);
            }
        }
        exact.number();
        let mut exact_id = 0;
        self.lines.trim_by_exact.retain(|&trimmed_id| {
            let keep = exact.get(exact_id).is_some();
            exact_id += 1;
            if keep {
                trimmed.keep(trimmed_id);
            }
            keep
        });
        trimmed.number();
        for trimmed_id in &mut self.lines.trim_by_exact {
            trimmed.rewrite(trimmed_id);
        }
        self.lines.trim_by_exact.shrink_to_fit();
        self.lines.text_bytes =
            exact.compact(&mut self.lines.exact) + trimmed.compact(&mut self.lines.trimmed);

        for summary in self.summaries.values_mut() {
            check_cancelled(obsolete)?;
            for line in summary {
                exact.rewrite(&mut line.exact);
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
                    oid.as_str().len() + summary.capacity() * size_of::<BlobLine>()
                })
                .sum::<usize>()
    }

    fn summarize(&mut self, oid: &ObjectId, content: Blob, budget: &mut Budget) -> Option<()> {
        budget.grow_map(&mut self.summaries)?;
        budget.take(oid.as_str().len())?;
        let mut summary = Vec::new();
        if let Blob::Content(bytes) = content
            && text(&bytes)
        {
            for (line, exact) in lines(&bytes).enumerate() {
                let Some(exact) = exact.filter(|line| anchorable(line)) else {
                    continue;
                };
                let exact = self.lines.intern(exact, budget)?;
                let line = u32::try_from(line).ok()?;
                let needed = summary.len() + 1;
                budget.grow_vec(&mut summary, needed)?;
                summary.push(BlobLine { exact, line });
            }
        }
        self.summaries.insert(oid.clone(), summary);
        Some(())
    }
}

/// The new IDs of the surviving entries of one dense line table.
struct Remap(Vec<u32>);

impl Remap {
    const DEAD: u32 = u32::MAX;

    fn new(count: usize) -> Self {
        Self(vec![Self::DEAD; count])
    }

    fn keep(&mut self, old: u32) {
        if let Some(id) = self.0.get_mut(old as usize) {
            *id = 0;
        }
    }

    fn number(&mut self) {
        for (next, id) in (0..).zip(self.0.iter_mut().filter(|id| **id != Self::DEAD)) {
            *id = next;
        }
    }

    fn get(&self, old: usize) -> Option<u32> {
        self.0.get(old).copied().filter(|&id| id != Self::DEAD)
    }

    fn rewrite(&self, id: &mut u32) {
        if let Some(next) = self.get(*id as usize) {
            *id = next;
        }
    }

    fn compact(&self, table: &mut HashMap<Box<str>, u32>) -> usize {
        let mut text_bytes = 0;
        table.retain(|text, id| {
            let Some(next) = self.get(*id as usize) else {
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

#[derive(Debug, Clone, Copy)]
struct BlobLine {
    exact: u32,
    line: u32,
}

#[derive(Debug, Default)]
struct InternedLines {
    exact: HashMap<Box<str>, u32>,
    trimmed: HashMap<Box<str>, u32>,
    trim_by_exact: Vec<u32>,
    text_bytes: usize,
}

impl InternedLines {
    fn intern(&mut self, exact: &str, budget: &mut Budget) -> Option<u32> {
        if let Some(&id) = self.exact.get(exact) {
            return Some(id);
        }
        let trimmed = exact.trim();
        let trimmed_id = if let Some(&id) = self.trimmed.get(trimmed) {
            id
        } else {
            let id = u32::try_from(self.trimmed.len()).ok()?;
            budget.grow_map(&mut self.trimmed)?;
            budget.take(trimmed.len())?;
            self.text_bytes += trimmed.len();
            self.trimmed.insert(trimmed.into(), id);
            id
        };
        let id = u32::try_from(self.exact.len()).ok()?;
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
            + self.trim_by_exact.capacity() * size_of::<u32>()
            + self.text_bytes
    }
}

#[derive(Debug, Clone, Copy)]
struct AnchorPosition {
    file: u32,
    line: u32,
}

#[derive(Debug)]
enum Anchors {
    Absent,
    One(AnchorPosition),
    Rare(Vec<AnchorPosition>),
    Common,
}

impl Anchors {
    fn push(&mut self, position: AnchorPosition, budget: &mut Budget) -> Option<()> {
        match self {
            Self::Absent => *self = Self::One(position),
            Self::One(first) => {
                let mut positions = Vec::new();
                budget.grow_vec(&mut positions, 2)?;
                positions.extend([*first, position]);
                *self = Self::Rare(positions);
            }
            Self::Rare(positions) if positions.len() == MAX_ANCHOR_OCCURRENCES => {
                budget.0 += positions.capacity() * size_of::<AnchorPosition>();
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
    fn take(&mut self, bytes: usize) -> Option<()> {
        self.0 = self.0.checked_sub(bytes)?;
        Some(())
    }

    fn grow_vec<T>(&mut self, values: &mut Vec<T>, needed: usize) -> Option<()> {
        let old = values.capacity();
        if needed > old {
            let planned = needed.max(old * 2);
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
