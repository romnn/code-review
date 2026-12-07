//! Exact evidence shared by analyses of the same base tree.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::mem::size_of;
use std::sync::{Arc, Mutex, PoisonError};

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
/// The lock covers rebuilding and reading out a revision's evidence.
/// This lets a rebuild release the old aggregate before it allocates the new one.
#[derive(Debug, Clone)]
pub(super) struct SharedBaseIndex {
    kept: Arc<Mutex<Option<Kept>>>,
    limit: usize,
}

impl Default for SharedBaseIndex {
    fn default() -> Self {
        Self {
            kept: Arc::default(),
            limit: BASE_INDEX_BYTES,
        }
    }
}

#[derive(Debug)]
struct Kept {
    tree: ObjectId,
    /// None when the tree's complete index exceeded the budget.
    index: Option<BaseIndex>,
}

impl SharedBaseIndex {
    #[cfg(test)]
    pub(super) fn with_limit(limit: usize) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }

    pub(super) fn charged_bytes(&self) -> Option<usize> {
        self.kept
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()?
            .index
            .as_ref()
            .map(|index| index.charged_bytes)
    }

    #[cfg(test)]
    pub(super) fn is_indexed(&self) -> bool {
        self.charged_bytes().is_some()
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
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        check_cancelled(scope.cancelled)?;
        if kept.as_ref().is_none_or(|kept| kept.tree != tree) {
            let previous = kept.take().and_then(|kept| kept.index);
            let index = BaseIndex::rebuild(scope, &tree, blobs, previous, self.limit)?;
            check_cancelled(scope.cancelled)?;
            *kept = Some(Kept { tree, index });
        }
        let Some(index) = kept.as_ref().and_then(|kept| kept.index.as_ref()) else {
            return Ok(false);
        };
        evidence.read_index(index, blobs, scope.cancelled)?;
        Ok(true)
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
}

impl BaseIndex {
    fn rebuild(
        scope: &BaseScope<'_>,
        tree: &ObjectId,
        blobs: &mut LazyBlobs,
        previous: Option<Self>,
        limit: usize,
    ) -> Result<Option<Self>, Error> {
        let catalog = previous.map(|index| index.catalog);
        let entries = blobs.repo().tree_blobs(tree)?;
        check_cancelled(scope.cancelled)?;
        if let Some(mut catalog) = catalog {
            catalog.keep_referenced(&entries);
            if let Some(index) = Self::build(scope, tree, blobs, &entries, catalog, limit)?
                && !index.garbage_dominates()
            {
                return Ok(Some(index));
            }
            check_cancelled(scope.cancelled)?;
        }
        Self::build(scope, tree, blobs, &entries, BlobCatalog::default(), limit)
    }

    fn build(
        scope: &BaseScope<'_>,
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
            check_cancelled(scope.cancelled)?;
            if entry.size > MAX_TEXT_BLOB_BYTES {
                continue;
            }
            if !index.catalog.summaries.contains_key(&entry.oid) {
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

    fn garbage_dominates(&self) -> bool {
        let used = self
            .anchors
            .iter()
            .filter(|anchors| !matches!(anchors, Anchors::Absent))
            .count();
        used < self.catalog.lines.exact.len().div_ceil(2)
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
    fn keep_referenced(&mut self, entries: &[TreeBlob]) {
        let referenced: HashSet<_> = entries.iter().map(|entry| &entry.oid).collect();
        self.summaries.retain(|oid, _| referenced.contains(oid));
        self.summaries.shrink_to_fit();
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
