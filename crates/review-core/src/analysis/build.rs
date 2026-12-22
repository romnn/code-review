//! Computing an [`Analysis`] from a snapshot pair.

use std::cell::{Cell, OnceCell};
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use parking_lot::{Mutex, MutexGuard};
use serde::Serialize;

use super::base_index::SharedBaseIndex;
use super::edits::{self, FirstGap, Key, ScriptSide, Token, plain_tokens};
use super::{
    ANALYSIS_FORMAT, Alignment, Analysis, Chunk, Copied, Edit, EditKind, EntrySide, FileChange,
    FileUnit, LineRange, Move, MoveKind, MoveSide, NoiseCategory, Proof, Unit, UnitKind, copies,
    hex_digest, json_digest, moves, noise, prose,
};
use crate::error::Error;
use crate::git::{
    Blob, ChangeStatus, EntryType, GitSession, LazyBlobReader, RawChange, RawSide, Repo, TreeMap,
};
use crate::ids::{ObjectId, UnitIndex};
use crate::syntax::{self, Language};
use crate::text::{self, split_lines};

/// Git's binary detection window: a NUL byte in the first 8000 bytes means binary.
const BINARY_PROBE_BYTES: usize = 8000;

/// How a PDF starts.
const PDF_HEADER: &[u8] = b"%PDF-";

/// Lines of context on each side that identify a chunk among identical changes.
pub(crate) const CONTEXT_LINES: usize = 3;

/// Computes the analysis of the changes from `base` to `head`.
///
/// # Errors
///
/// Returns an error when git fails or an object is missing.
pub fn analyze(repo: &Repo, base: &ObjectId, head: &ObjectId) -> Result<Analysis, Error> {
    analyze_with_cache(repo, base, head, Alignment::Code, None)
}

/// Prepared per-file inputs for analyzing `(base, head)` under `alignment`, plus a digest that
/// identifies those effective Git inputs (format, pair, alignment, ordered raw changes, resolved
/// generated attributes and effective languages) for validating a cached provisional analysis.
pub(crate) struct PreparedAnalysis {
    keys: Vec<FileEvidenceKey>,
    inputs_digest: String,
}

impl PreparedAnalysis {
    /// Returns the digest of the effective Git inputs prepared for this snapshot pair.
    pub(crate) fn inputs_digest(&self) -> &str {
        &self.inputs_digest
    }

    /// Returns the ordered file keys prepared for this snapshot pair.
    pub(crate) fn keys(&self) -> &[FileEvidenceKey] {
        &self.keys
    }
}

/// Computes the exact heap estimate of the [`PreparedAnalysis`] that `changes` will produce,
/// before running `check-attr` or hashing its inputs.
pub(crate) fn prepared_estimated_bytes_from_changes(changes: &[RawChange]) -> usize {
    let side_bytes = |side: &Option<RawSide>| {
        side.as_ref()
            .map_or(0, |side| side.path.len() + side.oid.as_str().len())
    };
    let keys_bytes: usize = changes
        .iter()
        .map(|change| {
            size_of::<FileEvidenceKey>() + side_bytes(&change.old) + side_bytes(&change.new)
        })
        .sum();
    // SHA-256 hex digest is 64 bytes.
    size_of::<PreparedAnalysis>() + 64 + keys_bytes
}

/// Result of bounded speculative preparation from already-fetched raw `changes`.
pub(crate) enum BoundedPrepare {
    Ready(PreparedAnalysis),
    /// Bounded `check-attr` exceeded its stdout cap or failed; returns `changes` for mandatory
    /// front preparation.
    Deferred(Vec<RawChange>),
}

/// Computes the effective Git inputs (`diff_tree` and `generated_attributes`) and their digest
/// for `(base, head)` under `alignment`.
///
/// # Errors
///
/// Returns an error when git fails or the inputs cannot be encoded.
pub(crate) fn prepare_analysis(
    git: &mut GitSession,
    base: &ObjectId,
    head: &ObjectId,
    alignment: Alignment,
) -> Result<PreparedAnalysis, Error> {
    let changes = tracing::info_span!("diff_tree").in_scope(|| git.diff_tree(base, head))?;
    let keys = file_evidence_keys(git.repo(), base, head, alignment, changes)?;
    let inputs_digest = inputs_digest(base, head, alignment, &keys)?;
    Ok(PreparedAnalysis {
        keys,
        inputs_digest,
    })
}

/// Attempts speculative preparation from already-fetched raw `changes` while capping each
/// `git check-attr` stdout read at `max_attr_stdout_bytes`.
pub(crate) fn try_prepare_analysis_bounded(
    repo: &Repo,
    base: &ObjectId,
    head: &ObjectId,
    alignment: Alignment,
    changes: Vec<RawChange>,
    max_attr_stdout_bytes: usize,
) -> BoundedPrepare {
    let generated = tracing::info_span!("attributes").in_scope(|| {
        let (head_paths, base_paths) = attribute_paths(&changes);
        let mut generated =
            repo.try_generated_attributes_bounded(head, &head_paths, max_attr_stdout_bytes)?;
        generated.extend(repo.try_generated_attributes_bounded(
            base,
            &base_paths,
            max_attr_stdout_bytes,
        )?);
        Some(generated)
    });
    let Some(generated) = generated else {
        return BoundedPrepare::Deferred(changes);
    };
    let keys = build_file_evidence_keys(changes, alignment, &generated);
    match inputs_digest(base, head, alignment, &keys) {
        Ok(inputs_digest) => BoundedPrepare::Ready(PreparedAnalysis {
            keys,
            inputs_digest,
        }),
        Err(_) => BoundedPrepare::Deferred(keys.into_iter().map(|key| key.change).collect()),
    }
}

/// Computes an analysis whose chunks `alignment` cuts, reusing pre-move file-local evidence
/// from `cache` when available.
///
/// Git's full rename classification, attribute queries, global move detection, formatting proofs
/// and edit scripts still run over the whole assembled review on every call.
///
/// # Errors
///
/// Returns the errors of [`analyze`].
pub(crate) fn analyze_with_cache(
    repo: &Repo,
    base: &ObjectId,
    head: &ObjectId,
    alignment: Alignment,
    cache: Option<&SharedEvidenceCache>,
) -> Result<Analysis, Error> {
    let mut git = match cache {
        Some(cache) => GitSession::with_trees(repo, cache.trees()),
        None => GitSession::new(repo),
    };
    analyze_in(&mut git, base, head, alignment, cache)
}

/// Computes an analysis through an existing [`GitSession`], reusing its lazy blob reader and any
/// prefetched raw diff window across preparation, diff building, and completion.
///
/// # Errors
///
/// Returns the errors of [`analyze`].
pub(crate) fn analyze_in(
    git: &mut GitSession,
    base: &ObjectId,
    head: &ObjectId,
    alignment: Alignment,
    cache: Option<&SharedEvidenceCache>,
) -> Result<Analysis, Error> {
    let prepared = prepare_analysis(git, base, head, alignment)?;
    analyze_prepared(git, base, head, alignment, prepared, cache)
}

/// Finishes an analysis from already-prepared Git inputs, avoiding duplicate `diff_tree` and
/// attribute queries after a provisional cache miss.
///
/// # Errors
///
/// Returns the errors of [`analyze`].
pub(crate) fn analyze_prepared(
    git: &mut GitSession,
    base: &ObjectId,
    head: &ObjectId,
    alignment: Alignment,
    prepared: PreparedAnalysis,
    cache: Option<&SharedEvidenceCache>,
) -> Result<Analysis, Error> {
    Ok(build_diff(git, base, head, alignment, prepared, cache)?
        .into_completed(&|| false, &|_| false, git.blobs())?
        .into_analysis())
}

/// The effective Git inputs that determined one ordered diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffKey(Arc<str>);

impl DiffKey {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// The ordered files and units of a snapshot pair, before move and copy detection.
#[derive(Debug, Clone)]
pub struct AnalysisDraft {
    base: ObjectId,
    head: ObjectId,
    alignment: Alignment,
    files: Vec<FileChange>,
    coverage: Vec<copies::FileCoverage>,
    units: Vec<Unit>,
    regions: HashMap<UnitIndex, usize>,
    repo: Repo,
    index: Option<SharedBaseIndex>,
    parses: Option<SharedParseCache>,
    pub(crate) base_tree: Option<ObjectId>,
    key: DiffKey,
}

/// A sealed analysis and the identity of the draft it annotates.
#[derive(Debug, Clone)]
pub struct CompletedDiff {
    pub(crate) analysis: Arc<Analysis>,
    pub(crate) key: DiffKey,
}

impl CompletedDiff {
    /// The exact prepared diff annotated by this result.
    #[must_use]
    pub fn key(&self) -> &DiffKey {
        &self.key
    }

    fn into_analysis(self) -> Analysis {
        Arc::unwrap_or_clone(self.analysis)
    }
}

impl AnalysisDraft {
    /// The changed entries, in display order.
    #[must_use]
    pub fn files(&self) -> &[FileChange] {
        &self.files
    }

    /// The review units, in the same order and with the same evidence as in the complete analysis.
    #[must_use]
    pub fn units(&self) -> &[Unit] {
        &self.units
    }

    #[cfg(test)]
    pub(super) fn coverage(&self) -> &[copies::FileCoverage] {
        &self.coverage
    }

    pub(crate) fn diff(&self) -> super::Diff<'_> {
        super::Diff {
            base: &self.base,
            head: &self.head,
            alignment: self.alignment,
            files: &self.files,
            units: &self.units,
            moves: &[],
            copies: &[],
        }
    }

    /// The base snapshot of the draft.
    #[must_use]
    pub fn base(&self) -> &ObjectId {
        &self.base
    }

    /// The base tree used to share index builds across captures.
    #[must_use]
    pub fn base_tree(&self) -> &ObjectId {
        self.base_tree.as_ref().unwrap_or(&self.base)
    }

    /// The identity of this ordered diff.
    #[must_use]
    pub fn key(&self) -> &DiffKey {
        &self.key
    }

    pub(crate) fn matches_units(&self, analysis: &Analysis) -> bool {
        self.base == analysis.base
            && self.head == analysis.head
            && self.alignment == analysis.alignment
            && self.files == analysis.files
            && self.units.len() == analysis.units.len()
            && self
                .units
                .iter()
                .zip(&analysis.units)
                .all(|(draft, sealed)| {
                    draft.file == sealed.file
                        && draft.kind == sealed.kind
                        && draft.proof == sealed.proof
                })
    }

    pub(crate) fn needs_detection(&self) -> bool {
        copies::could_have_evidence(&self.units)
    }

    /// Detects moves and copies and seals the analysis.
    ///
    /// Checks `cancelled` between blob reads and detector steps.
    /// A shared index build can finish while `base_obsolete` says its tree is still needed.
    ///
    /// # Errors
    ///
    /// Returns [`Error::AnalysisCancelled`] when superseded, or an error when the evidence
    /// cannot be read or the analysis cannot be encoded.
    pub fn complete(
        &self,
        cancelled: &dyn Fn() -> bool,
        base_obsolete: &dyn Fn(&ObjectId) -> bool,
    ) -> Result<CompletedDiff, Error> {
        super::check_cancelled(cancelled)?;
        let mut blobs = LazyBlobs::new(&self.repo);
        self.clone()
            .into_completed(cancelled, base_obsolete, &mut blobs)
    }

    /// Seals a draft whose files and units can be taken over by the result.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::complete`].
    pub(crate) fn into_completed(
        mut self,
        cancelled: &dyn Fn() -> bool,
        base_obsolete: &dyn Fn(&ObjectId) -> bool,
        blobs: &mut LazyBlobs,
    ) -> Result<CompletedDiff, Error> {
        let stopped = Cell::new(false);
        let cancelled = &|| {
            stopped.set(stopped.get() || cancelled());
            stopped.get()
        };
        super::check_cancelled(cancelled)?;
        let Annotations { moves, copies } = if self.needs_detection() {
            detect_moves(
                &copies::BaseScope {
                    base: &self.base,
                    index: self.index.as_ref(),
                    cancelled,
                    base_obsolete,
                },
                &self.files,
                &self.coverage,
                &mut self.units,
                &self.regions,
                blobs,
                self.parses.as_ref(),
            )?
        } else {
            Annotations::default()
        };
        let analysis = tracing::info_span!("seal").in_scope(|| {
            let mut analysis = Analysis {
                format: ANALYSIS_FORMAT,
                base: self.base,
                head: self.head,
                alignment: self.alignment,
                files: self.files,
                units: self.units,
                moves,
                copies,
                digest: String::new(),
            };
            let mut digests = HashMap::new();
            let evidence: Vec<String> = analysis
                .moves
                .iter()
                .map(|found| {
                    analysis
                        .move_evidence(found, &mut digests)
                        .unwrap_or_default()
                })
                .collect();
            for (found, evidence) in analysis.moves.iter_mut().zip(evidence) {
                found.evidence = evidence;
            }
            analysis.sealed()
        })?;
        super::check_cancelled(cancelled)?;
        Ok(CompletedDiff {
            analysis: Arc::new(analysis),
            key: self.key,
        })
    }
}

/// Builds the ordered files and units of a pinned snapshot pair.
///
/// # Errors
///
/// Returns an error when git fails or an object is missing.
#[cfg(test)]
pub(crate) fn analyze_diff(
    repo: &Repo,
    base: &ObjectId,
    head: &ObjectId,
    alignment: Alignment,
    cache: Option<&SharedEvidenceCache>,
) -> Result<AnalysisDraft, Error> {
    let mut git = GitSession::new(repo);
    let prepared = prepare_analysis(&mut git, base, head, alignment)?;
    build_diff(&mut git, base, head, alignment, prepared, cache)
}

pub(crate) fn build_diff(
    git: &mut GitSession,
    base: &ObjectId,
    head: &ObjectId,
    alignment: Alignment,
    prepared: PreparedAnalysis,
    cache: Option<&SharedEvidenceCache>,
) -> Result<AnalysisDraft, Error> {
    let repo = git.repo().clone();
    let parses = cache.map(SharedEvidenceCache::parses);
    build_diff_with(&repo, base, head, alignment, prepared, cache, |_, key| {
        compute_file_with(key, git.blobs(), parses.as_ref(), true)
    })
}

/// Assembles an [`AnalysisDraft`] from `prepared`, serving file-evidence cache hits in order and
/// calling `resolve` on each cache miss.
pub(crate) fn build_diff_with(
    repo: &Repo,
    base: &ObjectId,
    head: &ObjectId,
    alignment: Alignment,
    prepared: PreparedAnalysis,
    cache: Option<&SharedEvidenceCache>,
    mut resolve: impl FnMut(usize, &FileEvidenceKey) -> Result<CachedFile, Error>,
) -> Result<AnalysisDraft, Error> {
    let PreparedAnalysis {
        keys,
        inputs_digest,
    } = prepared;
    let hits = match cache {
        Some(cache) => cache.lookup_batch(&keys),
        None => vec![None; keys.len()],
    };
    let hit_count = hits.iter().filter(|hit| hit.is_some()).count();
    let miss_count = keys.len().saturating_sub(hit_count);

    let mut builder = Builder {
        files: Vec::with_capacity(keys.len()),
        coverage: Vec::with_capacity(keys.len()),
        units: Vec::new(),
        regions: HashMap::new(),
    };
    tracing::info_span!("files", hits = hit_count, misses = miss_count).in_scope(|| {
        for (idx, (key, hit)) in keys.into_iter().zip(hits).enumerate() {
            if let Some(file) = hit {
                builder.emit_file(key.change, key.language, &file);
            } else {
                let file = resolve(idx, &key)?;
                if let Some(cache) = cache {
                    let file = Arc::new(file);
                    builder.emit_file(key.change.clone(), key.language, &file);
                    cache.insert(key, file);
                } else {
                    builder.emit_file(key.change, key.language, &file);
                }
            }
        }
        Ok::<_, Error>(())
    })?;

    Ok(AnalysisDraft {
        base: base.clone(),
        head: head.clone(),
        alignment,
        files: builder.files,
        coverage: builder.coverage,
        units: builder.units,
        regions: builder.regions,
        repo: repo.clone(),
        index: cache.map(|cache| cache.base.clone()),
        parses: cache.map(|cache| cache.parses.clone()),
        base_tree: None,
        key: DiffKey(inputs_digest.into()),
    })
}

/// Splits changed entries into paths whose `.gitattributes` come from `head` versus deletions
/// whose attributes come from `base`.
fn attribute_paths(changes: &[RawChange]) -> (Vec<&str>, Vec<&str>) {
    let head_paths = changes
        .iter()
        .filter_map(|change| change.new.as_ref().map(|side| side.path.as_str()))
        .collect();
    let base_paths = changes
        .iter()
        .filter(|change| change.new.is_none())
        .filter_map(|change| change.old.as_ref().map(|side| side.path.as_str()))
        .collect();
    (head_paths, base_paths)
}

/// Builds sorted per-file evidence keys from raw `changes` and resolved `generated` attributes.
fn build_file_evidence_keys(
    mut changes: Vec<RawChange>,
    alignment: Alignment,
    generated: &HashMap<String, bool>,
) -> Vec<FileEvidenceKey> {
    changes.sort_by(|left, right| display_path(left).cmp(display_path(right)));
    changes
        .into_iter()
        .map(|change| {
            let path = display_path(&change);
            let is_generated = generated.get(path).copied().unwrap_or(false);
            let language = Language::from_path(path);
            FileEvidenceKey {
                change,
                alignment,
                is_generated,
                language,
            }
        })
        .collect()
}

/// Resolves attribute queries on already-fetched `changes` to produce ordered per-file cache keys.
fn file_evidence_keys(
    repo: &Repo,
    base: &ObjectId,
    head: &ObjectId,
    alignment: Alignment,
    changes: Vec<RawChange>,
) -> Result<Vec<FileEvidenceKey>, Error> {
    let generated = tracing::info_span!("attributes").in_scope(|| {
        let (head_paths, base_paths) = attribute_paths(&changes);
        let mut generated = repo.generated_attributes(head, &head_paths)?;
        generated.extend(repo.generated_attributes(base, &base_paths)?);
        Ok::<_, Error>(generated)
    })?;
    Ok(build_file_evidence_keys(changes, alignment, &generated))
}

/// Computes the SHA-256 digest of the effective Git inputs for `(base, head)`.
fn inputs_digest(
    base: &ObjectId,
    head: &ObjectId,
    alignment: Alignment,
    keys: &[FileEvidenceKey],
) -> Result<String, Error> {
    #[derive(Serialize)]
    struct Inputs<'a> {
        format: u32,
        base: &'a ObjectId,
        head: &'a ObjectId,
        alignment: Alignment,
        keys: &'a [FileEvidenceKey],
    }

    json_digest(&Inputs {
        format: ANALYSIS_FORMAT,
        base,
        head,
        alignment,
        keys,
    })
    .map_err(|source| Error::Encode {
        what: "analysis inputs",
        source,
    })
}

#[derive(Default)]
struct Annotations {
    moves: Vec<Move>,
    copies: Vec<Copied>,
}

/// Detects the moves and copies of the assembled review with the base tree's lines as evidence,
/// then runs formatting proofs and move edit scripts over them with fresh budgets.
fn detect_moves(
    scope: &copies::BaseScope<'_>,
    files: &[FileChange],
    coverage: &[copies::FileCoverage],
    units: &mut [Unit],
    regions: &HashMap<UnitIndex, usize>,
    blobs: &mut LazyBlobs,
    parses: Option<&SharedParseCache>,
) -> Result<Annotations, Error> {
    let mut annotations = tracing::info_span!("moves")
        .in_scope(|| moves_and_copies(scope, blobs, files, coverage, units, regions))?;
    let mut proof = MoveProof {
        blobs,
        parses,
        cancelled: scope.cancelled,
        texts: HashMap::new(),
        budget: MOVE_PROOF_BUDGET,
    };
    for found in &mut annotations.moves {
        super::check_cancelled(scope.cancelled)?;
        if found.kind == MoveKind::MovedWithEdits
            && move_is_formatting_only(found, units, files, &mut proof)?
        {
            found.kind = MoveKind::Moved;
        }
    }
    moves::cover(units, &annotations.moves);
    let MoveProof {
        blobs,
        parses,
        texts,
        ..
    } = proof;
    let mut sources = MoveSources {
        blobs,
        parses,
        cancelled: scope.cancelled,
        texts,
        parsed: HashMap::new(),
        chunk_lines: HashMap::new(),
        budget: MOVE_SCRIPT_BUDGET,
    };
    tracing::info_span!("move_edits", moves = annotations.moves.len()).in_scope(|| {
        for found in &mut annotations.moves {
            super::check_cancelled(scope.cancelled)?;
            if found.kind == MoveKind::MovedWithEdits {
                found.edits = move_edits(found, units, files, &mut sources)?;
            }
        }
        Ok::<_, Error>(())
    })?;
    super::check_cancelled(scope.cancelled)?;
    Ok(annotations)
}

/// Detects the moves among `units` and the copies into them, with the base tree's lines as the
/// evidence against moves and for copies. A failed tree read leaves the diff unsealed.
fn moves_and_copies(
    scope: &copies::BaseScope<'_>,
    blobs: &mut LazyBlobs,
    files: &[FileChange],
    coverage: &[copies::FileCoverage],
    units: &[Unit],
    regions: &HashMap<UnitIndex, usize>,
) -> Result<Annotations, Error> {
    super::check_cancelled(scope.cancelled)?;
    let revision = moves::Revision::of(units, regions);
    let base_lines = copies::BaseLines::scan(scope, blobs, files, coverage, units)?;
    super::check_cancelled(scope.cancelled)?;
    let moves = revision.detect(|text| base_lines.witness(text), scope.cancelled)?;
    super::check_cancelled(scope.cancelled)?;
    let copies = base_lines.copies(
        units,
        &moves,
        |unit| revision.added_stays(unit),
        scope.cancelled,
    )?;
    Ok(Annotations { moves, copies })
}

fn display_path(change: &RawChange) -> &str {
    change
        .new
        .as_ref()
        .or(change.old.as_ref())
        .map_or("", |side| side.path.as_str())
}

/// Lazily started [`crate::git::BlobReader`] used by analysis and base indexing.
pub(super) type LazyBlobs = LazyBlobReader;

/// The content of one side of an entry, as far as analysis can use it.
enum SideContent {
    Text(String),
    Opaque(FileUnit),
    Submodule,
    /// A symlink and its target.
    Symlink(String),
}

struct Builder {
    files: Vec<FileChange>,
    coverage: Vec<copies::FileCoverage>,
    units: Vec<Unit>,
    /// Each chunk unit's region in its file, see [`regions`].
    regions: HashMap<UnitIndex, usize>,
}

fn read_side(blobs: &mut LazyBlobs, side: &RawSide) -> Result<SideContent, Error> {
    match side.mode.entry_type() {
        EntryType::Submodule => return Ok(SideContent::Submodule),
        EntryType::Symlink => {
            let target = match blobs.read(&side.oid)? {
                Blob::Content(bytes) => escape_bytes(&bytes),
                Blob::Oversized { size } => format!("({size} bytes)"),
            };
            return Ok(SideContent::Symlink(target));
        }
        EntryType::File | EntryType::Other => {}
    }
    Ok(match blobs.read(&side.oid)? {
        Blob::Oversized { .. } => SideContent::Opaque(FileUnit::Oversized),
        Blob::Content(bytes) => {
            let probe = bytes.get(..BINARY_PROBE_BYTES).unwrap_or(&bytes);
            if probe.contains(&0) {
                SideContent::Opaque(FileUnit::Binary)
            } else {
                match String::from_utf8(bytes) {
                    Ok(text) => SideContent::Text(text),
                    Err(_) => SideContent::Opaque(FileUnit::NotUtf8),
                }
            }
        }
    })
}

fn metadata_units(change: &RawChange) -> (Vec<FileUnit>, bool) {
    let RawChange { old, new, status } = change;
    let mut file_units = Vec::new();
    if matches!(status, ChangeStatus::Renamed { .. }) {
        file_units.push(FileUnit::Rename);
    }
    let old_type = old.as_ref().map(|side| side.mode.entry_type());
    let new_type = new.as_ref().map(|side| side.mode.entry_type());
    let type_changed =
        matches!((old_type, new_type), (Some(before), Some(after)) if before != after);
    if type_changed {
        file_units.push(FileUnit::Type);
    } else if let (Some(old), Some(new)) = (old, new)
        && old.mode != new.mode
    {
        file_units.push(FileUnit::Mode);
    }
    (file_units, type_changed)
}

/// Computes pre-move file-local evidence for `key` using `blobs` and optional syntax `parses`.
pub(crate) fn compute_file_with(
    key: &FileEvidenceKey,
    blobs: &mut LazyBlobs,
    parses: Option<&SharedParseCache>,
    parallel_pair: bool,
) -> Result<CachedFile, Error> {
    let RawChange { old, new, .. } = &key.change;
    let path = display_path(&key.change);
    let (mut file_units, type_changed) = metadata_units(&key.change);
    let old_type = old.as_ref().map(|side| side.mode.entry_type());
    let new_type = new.as_ref().map(|side| side.mode.entry_type());
    let oids_differ = old.as_ref().map(|side| &side.oid) != new.as_ref().map(|side| &side.oid);
    let mut old_content = old
        .as_ref()
        .map(|side| read_side(blobs, side))
        .transpose()?;
    let mut new_content = new
        .as_ref()
        .map(|side| read_side(blobs, side))
        .transpose()?;
    let old_target = link_target(old_content.as_ref());
    let new_target = link_target(new_content.as_ref());
    if type_changed {
        // The type unit covers the metadata; content stays its own evidence.
        // A side that is a regular file is diffed against an empty other side, so introduced or
        // removed code is always shown, while symlink targets and submodule commits appear in
        // the type unit's description.
        let regular = |content: Option<_>| {
            content.filter(|content| {
                !matches!(content, SideContent::Submodule | SideContent::Symlink(_))
            })
        };
        old_content = regular(old_content);
        new_content = regular(new_content);
    }
    let content = content_change(old_content, new_content, oids_differ || type_changed);
    let coverage = file_coverage(old_type, new_type, oids_differ, &content);
    let texts = match content {
        ContentChange::None => None,
        ContentChange::Unit(unit) => {
            file_units.push(unit);
            None
        }
        ContentChange::Text(file_texts) => Some(file_texts),
    };

    let head_text = texts
        .as_ref()
        .and_then(|file_texts| file_texts.new.as_deref());
    let noise = noise::classify(path, key.is_generated, head_text);
    let mut units = Vec::with_capacity(file_units.len());
    for kind in file_units {
        units.push(CachedUnit {
            kind: UnitKind::File(kind),
            proof: Proof::Unproven,
            region: None,
        });
    }
    let mut formatting_only = false;
    if let Some(file_texts) = &texts {
        let file_chunks = chunks_with_pair(
            key.language,
            key.alignment,
            file_texts.old.as_deref().map(|text| TextSide {
                text,
                oid: old.as_ref().map(|side| &side.oid),
            }),
            file_texts.new.as_deref().map(|text| TextSide {
                text,
                oid: new.as_ref().map(|side| &side.oid),
            }),
            parses,
            parallel_pair,
        );
        formatting_only = file_chunks.formatting_only;
        units.reserve(file_chunks.chunks.len());
        for FileChunk {
            chunk,
            proof,
            region,
        } in file_chunks.chunks
        {
            units.push(CachedUnit {
                kind: UnitKind::Chunk(chunk),
                proof,
                region: Some(region),
            });
        }
    }
    if units.is_empty() {
        // Every changed entry yields at least one unit, so nothing can escape review.
        units.push(CachedUnit {
            kind: UnitKind::File(FileUnit::Other),
            proof: Proof::Unproven,
            region: None,
        });
    }
    Ok(CachedFile {
        old_target,
        new_target,
        noise,
        formatting_only,
        coverage,
        units,
    })
}

impl Builder {
    /// Emits `cached` into the assembled review with fresh file and unit indices.
    fn emit_file(&mut self, change: RawChange, language: Option<Language>, cached: &CachedFile) {
        let RawChange { old, new, status } = change;
        let file_index = self.files.len();
        let mut indices = Vec::with_capacity(cached.units.len());
        for unit in &cached.units {
            let index = self.push_unit(file_index, unit.kind.clone(), unit.proof);
            if let Some(region) = unit.region {
                self.regions.insert(index, region);
            }
            indices.push(index);
        }
        self.files.push(FileChange {
            old: old.map(|side| entry_side(side, cached.old_target.clone())),
            new: new.map(|side| entry_side(side, cached.new_target.clone())),
            status,
            language,
            noise: cached.noise,
            formatting_only: cached.formatting_only,
            units: indices,
        });
        self.coverage.push(cached.coverage);
    }

    fn push_unit(&mut self, file: usize, kind: UnitKind, proof: Proof) -> UnitIndex {
        let index = UnitIndex::new(self.units.len());
        self.units.push(Unit {
            file,
            kind,
            proof,
            moved: false,
        });
        index
    }
}

fn entry_side(side: RawSide, link_target: Option<String>) -> EntrySide {
    let RawSide { path, mode, oid } = side;
    EntrySide {
        path,
        mode,
        oid,
        link_target,
    }
}

/// Escapes bytes into a lossless, printable form: valid UTF-8 stays as is, except that `\\`
/// and `"` get a backslash, and invalid or control bytes become `\xNN`.
///
/// Distinct byte strings always escape differently, so two symlink targets that differ only in
/// undecodable bytes never look alike.
pub(crate) fn escape_bytes(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut escaped = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        for character in chunk.valid().chars() {
            match character {
                '\\' => escaped.push_str(r"\\"),
                '"' => escaped.push_str(r#"\""#),
                // Writing to a `String` cannot fail.
                control if control.is_ascii_control() => {
                    write!(escaped, r"\x{:02x}", u32::from(control)).ok();
                }
                other => escaped.push(other),
            }
        }
        for byte in chunk.invalid() {
            write!(escaped, r"\x{byte:02x}").ok();
        }
    }
    escaped
}

fn link_target(content: Option<&SideContent>) -> Option<String> {
    match content {
        Some(SideContent::Symlink(target)) => Some(target.clone()),
        _ => None,
    }
}

/// The text of both sides of an entry.
struct FileTexts {
    old: Option<String>,
    new: Option<String>,
}

enum ContentChange {
    None,
    Unit(FileUnit),
    Text(FileTexts),
}

/// Decides how the content of an entry changed, given both sides (absent for an addition or
/// deletion).
fn content_change(
    old: Option<SideContent>,
    new: Option<SideContent>,
    oids_differ: bool,
) -> ContentChange {
    use SideContent::{Opaque, Submodule, Symlink, Text};

    let opaque = |unit: FileUnit| {
        if oids_differ {
            ContentChange::Unit(unit)
        } else {
            ContentChange::None
        }
    };
    match (old, new) {
        (None, None) => ContentChange::None,
        (Some(Submodule), _) | (_, Some(Submodule)) => opaque(FileUnit::Submodule),
        (Some(Symlink(_)), _) | (_, Some(Symlink(_))) => opaque(FileUnit::Symlink),
        (Some(Opaque(unit)), _) | (_, Some(Opaque(unit))) => opaque(unit),
        (None, Some(Text(new))) if new.is_empty() => ContentChange::Unit(FileUnit::EmptyAdded),
        (Some(Text(old)), None) if old.is_empty() => ContentChange::Unit(FileUnit::EmptyDeleted),
        // A PDF is one document, so a change that would show one's bytes as lines of text is
        // one binary unit instead. Only such a change is classified anew: every other outcome
        // stays what earlier formats made it, so its review state carries.
        (old, new) if oids_differ && [old.as_ref(), new.as_ref()].into_iter().any(is_pdf_text) => {
            ContentChange::Unit(FileUnit::Binary)
        }
        (old, new) if oids_differ => {
            let text = |content| match content {
                Some(Text(text)) => Some(text),
                _ => None,
            };
            ContentChange::Text(FileTexts {
                old: text(old),
                new: text(new),
            })
        }
        _ => ContentChange::None,
    }
}

/// Classifies how one changed entry's base and head blobs participate in head witness counting.
///
/// Once the removing chunk accounts for a candidate's sole eligible base occurrence, an unchanged
/// line in a fully covered head blob cannot add another occurrence; only the added lines can.
/// Both alignments keep lines outside chunks byte-identical and emit every changed line, including
/// noise, generated, formatting-only, CRLF, and missing-final-newline changes.
/// When a symlink or gitlink is replaced by regular text, `old_content` is cleared so the chunks
/// are whole-file additions covering every line of `new`.
/// Deleted entries, submodules, empty additions, and unchanged regular blobs contribute zero;
/// every remaining head blob (symlinks, non-regular modes, binary/PDF, non-UTF-8, oversized) is
/// scanned directly.
fn file_coverage(
    old_type: Option<EntryType>,
    new_type: Option<EntryType>,
    oids_differ: bool,
    content: &ContentChange,
) -> copies::FileCoverage {
    let base_from_chunks = old_type == Some(EntryType::File)
        && matches!(content, ContentChange::Text(texts) if texts.old.is_some());
    let head = match new_type {
        None | Some(EntryType::Submodule) => copies::HeadCoverage::Zero,
        Some(EntryType::Symlink | EntryType::Other) => copies::HeadCoverage::Scan,
        Some(EntryType::File) => match content {
            ContentChange::Text(texts)
                if texts.new.is_some() && old_type != Some(EntryType::Other) =>
            {
                copies::HeadCoverage::FromChunks
            }
            ContentChange::Unit(FileUnit::EmptyAdded) => copies::HeadCoverage::Zero,
            ContentChange::None if !oids_differ && old_type == Some(EntryType::File) => {
                copies::HeadCoverage::Zero
            }
            ContentChange::None | ContentChange::Unit(_) | ContentChange::Text(_) => {
                copies::HeadCoverage::Scan
            }
        },
    };
    copies::FileCoverage {
        base_from_chunks,
        head,
    }
}

/// Whether `content` is the text of a PDF.
fn is_pdf_text(content: Option<&SideContent>) -> bool {
    matches!(content, Some(SideContent::Text(text)) if text.as_bytes().starts_with(PDF_HEADER))
}

/// Key for pre-move file-local evidence: the full raw change (both paths, modes, IDs and
/// status), plus alignment, the freshly resolved generated-file flag and effective language.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub(crate) struct FileEvidenceKey {
    change: RawChange,
    alignment: Alignment,
    is_generated: bool,
    language: Option<Language>,
}

impl FileEvidenceKey {
    /// Returns the raw Git change described by this key.
    pub(crate) fn change(&self) -> &RawChange {
        &self.change
    }

    /// Approximate heap bytes retained by this key.
    pub(crate) fn estimated_bytes(&self) -> usize {
        let side_bytes = |side: &Option<RawSide>| {
            side.as_ref()
                .map_or(0, |side| side.path.len() + side.oid.as_str().len())
        };
        size_of::<Self>() + side_bytes(&self.change.old) + side_bytes(&self.change.new)
    }
}

/// Pre-move file-local evidence for one entry, before move detection assigns [`Unit::moved`].
#[derive(Debug, Clone)]
pub(crate) struct CachedFile {
    old_target: Option<String>,
    new_target: Option<String>,
    noise: Option<NoiseCategory>,
    formatting_only: bool,
    coverage: copies::FileCoverage,
    units: Vec<CachedUnit>,
}

/// One pre-move unit within a [`CachedFile`].
#[derive(Debug, Clone)]
struct CachedUnit {
    kind: UnitKind,
    proof: Proof,
    /// Chunk region within its file, absent for file-level units.
    region: Option<usize>,
}

/// One entry in a [`ByteLru`], tracked with its byte estimate and LRU tick.
#[derive(Debug)]
struct LruEntry<V> {
    value: Arc<V>,
    bytes: usize,
    tick: u64,
}

/// Maximum bytes of pre-move file-local evidence kept in memory across captures of a review.
const FILE_EVIDENCE_CACHE_LIMIT: usize = 64 << 20;

/// Charged entry budget for parsed syntax data kept across captures and revisions of a review.
///
/// Matches [`FILE_EVIDENCE_CACHE_LIMIT`] so a review retains its active working set of parsed
/// files within a bounded charged entry budget; hash-table and recency-tree slack are not
/// included in the estimate.
const PARSE_CACHE_LIMIT: usize = 64 << 20;

/// Bounded file-local, syntax parse, and base tree evidence shared across clones and captures of
/// a review.
///
/// Each cache takes its own lock only for lookups and inserts, never while parsing or reading Git
/// blobs.
#[derive(Debug, Clone, Default)]
pub(crate) struct SharedEvidenceCache {
    inner: Arc<Mutex<FileEvidenceCache>>,
    base: SharedBaseIndex,
    parses: SharedParseCache,
}

impl SharedEvidenceCache {
    /// Returns the shared bounded `snapshot -> tree` map for replay and live completion.
    pub(crate) fn trees(&self) -> TreeMap {
        self.base.trees()
    }

    /// Resolves and memoizes the immutable root tree OID of `snapshot`.
    pub(crate) fn tree_of(&self, repo: &Repo, snapshot: &ObjectId) -> Result<ObjectId, Error> {
        self.base.tree_of(repo, snapshot)
    }

    #[cfg(test)]
    fn base_index_bytes(&self) -> Option<usize> {
        self.base.charged_bytes()
    }

    #[cfg(test)]
    fn with_limit(limit: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(FileEvidenceCache::with_limit(limit))),
            ..Self::default()
        }
    }

    /// Returns the shared bounded syntax-parse cache.
    pub(crate) fn parses(&self) -> SharedParseCache {
        self.parses.clone()
    }

    /// Checks whether `key` is currently cached without updating LRU recency.
    pub(crate) fn peek_hit(&self, key: &FileEvidenceKey) -> bool {
        self.lock().entries.contains_key(key)
    }

    fn lookup_batch(&self, keys: &[FileEvidenceKey]) -> Vec<Option<Arc<CachedFile>>> {
        let mut cache = self.lock();
        keys.iter().map(|key| cache.get(key)).collect()
    }

    fn insert(&self, key: FileEvidenceKey, file: Arc<CachedFile>) {
        let bytes = entry_bytes(&key, &file);
        self.lock().insert(key, file, bytes);
    }

    #[cfg(test)]
    fn hits(&self) -> usize {
        self.lock().hits
    }

    fn lock(&self) -> MutexGuard<'_, FileEvidenceCache> {
        self.inner.lock()
    }
}

/// Inner state of [`SharedEvidenceCache`]'s file-local LRU.
type FileEvidenceCache = ByteLru<FileEvidenceKey, CachedFile>;

/// Byte-bounded least-recently-used cache shared behind a mutex.
#[derive(Debug)]
struct ByteLru<K, V> {
    entries: HashMap<Arc<K>, LruEntry<V>>,
    order: BTreeMap<u64, Arc<K>>,
    retained_bytes: usize,
    limit: usize,
    clock: u64,
    #[cfg(test)]
    hits: usize,
}

impl Default for FileEvidenceCache {
    fn default() -> Self {
        Self::with_limit(FILE_EVIDENCE_CACHE_LIMIT)
    }
}

impl<K, V> ByteLru<K, V> {
    fn with_limit(limit: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: BTreeMap::new(),
            retained_bytes: 0,
            limit,
            clock: 0,
            #[cfg(test)]
            hits: 0,
        }
    }
}

impl<K: Eq + std::hash::Hash, V> ByteLru<K, V> {
    fn get(&mut self, key: &K) -> Option<Arc<V>> {
        let (stored_key, entry) = self.entries.get_key_value(key)?;
        let stored_key = Arc::clone(stored_key);
        let old_tick = entry.tick;
        let value = Arc::clone(&entry.value);
        self.order.remove(&old_tick);
        self.clock += 1;
        #[cfg(test)]
        {
            self.hits += 1;
        }
        let tick = self.clock;
        if let Some(entry) = self.entries.get_mut(&stored_key) {
            entry.tick = tick;
        }
        self.order.insert(tick, stored_key);
        Some(value)
    }

    fn insert(&mut self, key: K, value: Arc<V>, bytes: usize) {
        if bytes > self.limit {
            return;
        }
        if let Some(old) = self.entries.remove(&key) {
            self.order.remove(&old.tick);
            self.retained_bytes = self.retained_bytes.saturating_sub(old.bytes);
        }
        while self.retained_bytes.saturating_add(bytes) > self.limit {
            let Some((_, oldest)) = self.order.pop_first() else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.retained_bytes = self.retained_bytes.saturating_sub(evicted.bytes);
            }
        }
        self.clock += 1;
        let tick = self.clock;
        let key = Arc::new(key);
        self.order.insert(tick, Arc::clone(&key));
        self.entries.insert(key, LruEntry { value, bytes, tick });
        self.retained_bytes += bytes;
    }
}

/// Bounded syntax parse cache shared across clones, captures, and revisions of a review.
///
/// Entries are keyed by `(blob OID, language)` and charged an estimate covering the cached
/// [`syntax::ParsedFile`] capacities (canonical bytes, tokens, and gap ranges) plus its key,
/// slot, and `Arc` headers.
/// The lock is held only for lookups and inserts, never while parsing or shrinking buffers.
#[derive(Clone)]
pub(crate) struct SharedParseCache {
    inner: Arc<Mutex<ByteLru<ParsedKey, syntax::ParsedFile>>>,
    limit: usize,
}

impl Default for SharedParseCache {
    fn default() -> Self {
        Self::with_limit(PARSE_CACHE_LIMIT)
    }
}

impl std::fmt::Debug for SharedParseCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SharedParseCache")
            .field("limit", &self.limit)
            .finish_non_exhaustive()
    }
}

/// Canonical bytes of an original file held across move-proof hybrids.
///
/// Borrows from a cached parse when shared with the LRU, or owns only the `canonical` buffer
/// when uniquely owned (uncached or unadmitted) so `tokens` and `gaps` are dropped before parsing
/// the hybrids.
enum OriginalCanonical {
    Cached(Arc<syntax::ParsedFile>),
    Owned(Vec<u8>),
}

impl OriginalCanonical {
    fn from_parse(parsed: Arc<syntax::ParsedFile>) -> Option<Self> {
        match Arc::try_unwrap(parsed) {
            Ok(owned) => Some(Self::Owned(owned.canonical?)),
            Err(shared) => {
                shared.canonical.as_ref()?;
                Some(Self::Cached(shared))
            }
        }
    }

    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Cached(parsed) => parsed.canonical.as_deref().unwrap_or_default(),
            Self::Owned(bytes) => bytes,
        }
    }
}

impl SharedParseCache {
    fn with_limit(limit: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ByteLru::with_limit(limit))),
            limit,
        }
    }

    fn get(&self, oid: &ObjectId, language: Language) -> Option<Arc<syntax::ParsedFile>> {
        let key = ParsedKey {
            oid: oid.clone(),
            language,
        };
        self.lock().get(&key)
    }

    /// Admits `parsed` into the LRU if it fits the charged entry budget; an unadmitted parse is
    /// returned uniquely owned by the caller.
    fn insert(
        &self,
        oid: &ObjectId,
        language: Language,
        mut parsed: syntax::ParsedFile,
    ) -> Arc<syntax::ParsedFile> {
        let overhead = parse_entry_overhead(oid);
        if overhead.saturating_add(parsed.used_bytes()) > self.limit {
            return Arc::new(parsed);
        }
        parsed.shrink_to_fit();
        let bytes = overhead.saturating_add(parsed.allocated_bytes());
        let parsed = Arc::new(parsed);
        let key = ParsedKey {
            oid: oid.clone(),
            language,
        };
        self.lock().insert(key, Arc::clone(&parsed), bytes);
        parsed
    }

    fn lock(&self) -> MutexGuard<'_, ByteLru<ParsedKey, syntax::ParsedFile>> {
        self.inner.lock()
    }
}

/// Fixed per-entry overhead in [`SharedParseCache`]: the LRU slot, key, OID bytes, and `Arc`
/// headers.
fn parse_entry_overhead(oid: &ObjectId) -> usize {
    size_of::<LruEntry<syntax::ParsedFile>>()
        + size_of::<ParsedKey>()
        + oid.as_str().len()
        + 4 * size_of::<usize>()
}

/// Admits a freshly parsed `side` into `cache` when keyed by a blob OID.
fn store_side(
    cache: Option<&SharedParseCache>,
    language: Language,
    side: TextSide<'_>,
    parsed: syntax::ParsedFile,
) -> Arc<syntax::ParsedFile> {
    match (cache, side.oid) {
        (Some(cache), Some(oid)) => cache.insert(oid, language, parsed),
        _ => Arc::new(parsed),
    }
}

/// Parses `side` as `language` and admits it into `cache` when keyed by a blob OID.
fn parse_and_store(
    cache: Option<&SharedParseCache>,
    language: Language,
    side: TextSide<'_>,
) -> Option<Arc<syntax::ParsedFile>> {
    let parsed = syntax::parse(language, side.text)?;
    Some(store_side(cache, language, side, parsed))
}

/// Reuses `(oid, language)` from `cache`, or parses and admits it on miss.
fn fetch_blob(
    cache: Option<&SharedParseCache>,
    oid: &ObjectId,
    language: Language,
    text: &str,
) -> Option<Arc<syntax::ParsedFile>> {
    if let Some(cache) = cache
        && let Some(parsed) = cache.get(oid, language)
    {
        return Some(parsed);
    }
    parse_and_store(
        cache,
        language,
        TextSide {
            text,
            oid: Some(oid),
        },
    )
}

/// Approximate heap footprint of one cached file and its key.
pub(crate) fn file_entry_bytes(key: &FileEvidenceKey, file: &CachedFile) -> usize {
    entry_bytes(key, file)
}

/// Approximate heap footprint of one cached file and its key.
fn entry_bytes(key: &FileEvidenceKey, file: &CachedFile) -> usize {
    let key_bytes = key.estimated_bytes();
    let target_bytes = file.old_target.as_ref().map_or(0, String::len)
        + file.new_target.as_ref().map_or(0, String::len);
    let unit_bytes: usize = file
        .units
        .iter()
        .map(|unit| {
            size_of::<CachedUnit>()
                + match &unit.kind {
                    UnitKind::Chunk(chunk) => {
                        chunk.added.len()
                            + chunk.removed.len()
                            + chunk.context.len()
                            + size_of_val(chunk.edits.as_slice())
                    }
                    UnitKind::File(_) => 0,
                }
        })
        .sum();
    size_of::<LruEntry<CachedFile>>()
        + size_of::<CachedFile>()
        + key_bytes
        + target_bytes
        + unit_bytes
}

#[derive(Clone)]
struct FileChunks {
    chunks: Vec<FileChunk>,
    /// Whether the whole file is proven formatting-only.
    formatting_only: bool,
}

/// A chunk, with what the analysis learns of it that the chunk does not keep.
#[derive(Clone)]
struct FileChunk {
    chunk: Chunk,
    /// What it is proven to be, by the whole-file proof or its own.
    proof: Proof,
    /// Its region in the file, see [`regions`].
    region: usize,
}

/// How many bytes the proofs that moves with edits differ only in formatting may parse, across
/// a revision; the first move past the budget and every move after it keep their edits.
const MOVE_PROOF_BUDGET: usize = 64 << 20;

/// Whether the move with edits `found` differs only in formatting, by the same proof as a
/// chunk's: its source block written into the target file in place of its target block leaves
/// the target file's syntax tree as it is, and its target block written into the source file in
/// place of the source block leaves that file's. Both files must be in one language the proof
/// supports and parse; a re-indent that changes what the code means, as in Python, changes a
/// tree, so it stays an edit.
fn move_is_formatting_only(
    found: &Move,
    units: &[Unit],
    files: &[FileChange],
    proof: &mut MoveProof<'_>,
) -> Result<bool, Error> {
    let side = |unit: UnitIndex| {
        let unit = units.get(unit.get())?;
        Some((unit.chunk()?, files.get(unit.file)?))
    };
    let (Some((source_chunk, source_file)), Some((target_chunk, target_file))) =
        (side(found.source.unit), side(found.target.unit))
    else {
        return Ok(false);
    };
    let (Some(language), Some(target_language)) = (source_file.language, target_file.language)
    else {
        return Ok(false);
    };
    let (Some(old), Some(new)) = (source_file.old.as_ref(), target_file.new.as_ref()) else {
        return Ok(false);
    };
    if language != target_language {
        return Ok(false);
    }
    // The canonical form keeps every byte but whitespace and optional trailing commas, so two
    // spans whose other bytes differ never prove equivalent; leaving spans that differ by such a
    // comma unproven too saves parsing both files for every real edit.
    let lines = |text: &str, side: MoveSide| {
        split_lines(text)
            .get(side.offset..side.offset + side.len)
            .map(<[&str]>::concat)
    };
    let (Some(source), Some(target)) = (
        lines(&source_chunk.removed, found.source),
        lines(&target_chunk.added, found.target),
    ) else {
        return Ok(false);
    };
    let code = |text: &str| -> String {
        text.chars()
            .filter(|letter| !letter.is_whitespace())
            .collect()
    };
    if code(&source) != code(&target) || proof.budget == 0 {
        return Ok(false);
    }
    let (Some(old_text), Some(new_text)) = (proof.text(&old.oid)?, proof.text(&new.oid)?) else {
        return Ok(false);
    };
    let cost = 2 * (old_text.len() + new_text.len());
    if cost > proof.budget {
        // The first move that does not fit ends the proofs, so files read for moves that are
        // never proven cannot pile up in the cache.
        proof.budget = 0;
        proof.texts.clear();
        return Ok(false);
    }
    proof.budget -= cost;
    let source_lines = source_chunk.old.start + found.source.offset;
    let target_lines = target_chunk.new.start + found.target.offset;
    let (Some(source), Some(target)) = (
        line_bytes(&old_text, source_lines..source_lines + found.source.len),
        line_bytes(&new_text, target_lines..target_lines + found.target.len),
    ) else {
        return Ok(false);
    };
    let (Some(source_text), Some(target_text)) =
        (old_text.get(source.clone()), new_text.get(target.clone()))
    else {
        return Ok(false);
    };
    let splice = |text: &str, range: &Range<usize>, with: &str| {
        Some([text.get(..range.start)?, with, text.get(range.end..)?].concat())
    };
    let (Some(forward), Some(backward)) = (
        splice(&new_text, &target, source_text),
        splice(&old_text, &source, target_text),
    ) else {
        return Ok(false);
    };
    let Some(new_canonical) = fetch_blob(proof.parses, &new.oid, language, &new_text)
        .and_then(OriginalCanonical::from_parse)
    else {
        return Ok(false);
    };
    let Some(old_canonical) = fetch_blob(proof.parses, &old.oid, language, &old_text)
        .and_then(OriginalCanonical::from_parse)
    else {
        return Ok(false);
    };
    let canonical = |text: &str| syntax::canonical(language, text);
    Ok(
        canonical(&forward).as_deref() == Some(new_canonical.as_slice())
            && canonical(&backward).as_deref() == Some(old_canonical.as_slice()),
    )
}

/// What the proofs of a revision's moves share: the blob reader, the shared parse cache, the
/// texts already read, each read once however many moves it takes part in, and what is left of
/// the parse budget, which bounds the texts kept too: a move past it ends the proofs and drops
/// them.
struct MoveProof<'a> {
    blobs: &'a mut LazyBlobs,
    parses: Option<&'a SharedParseCache>,
    cancelled: &'a dyn Fn() -> bool,
    texts: HashMap<ObjectId, Option<Rc<str>>>,
    budget: usize,
}

impl MoveProof<'_> {
    /// The UTF-8 text of blob `oid` when it can be used in a proof, read once.
    fn text(&mut self, oid: &ObjectId) -> Result<Option<Rc<str>>, Error> {
        if let Some(text) = self.texts.get(oid) {
            return Ok(text.clone());
        }
        super::check_cancelled(self.cancelled)?;
        let text = match self.blobs.read(oid)? {
            Blob::Content(bytes) => String::from_utf8(bytes).ok().map(Rc::from),
            Blob::Oversized { .. } => None,
        };
        self.texts.insert(oid.clone(), text.clone());
        Ok(text)
    }
}

/// How many bytes of files the edit scripts of a revision's moves may parse.
/// The first file that does not fit what is left ends the parsing, and no file is read after
/// it: a later move whose two files were both parsed before still has its gaps proven, and any
/// other takes its tokens from its lines alone, where no whitespace change is layout.
const MOVE_SCRIPT_BUDGET: usize = 64 << 20;

/// What the edit scripts of a revision's moves share: the blob reader, the texts the proofs
/// read, each file parsed once in a language while the parse budget lasts, and where the lines
/// of each chunk side a move's end reads start.
struct MoveSources<'a> {
    blobs: &'a mut LazyBlobs,
    parses: Option<&'a SharedParseCache>,
    cancelled: &'a dyn Fn() -> bool,
    texts: HashMap<ObjectId, Option<Rc<str>>>,
    parsed: HashMap<ParsedKey, Option<Rc<ParsedText>>>,
    /// By the chunk's unit, and whether the side is its removed lines.
    chunk_lines: HashMap<(UnitIndex, bool), LineStarts>,
    budget: usize,
}

/// A file parsed in a language.
#[derive(Debug, PartialEq, Eq, Hash)]
struct ParsedKey {
    oid: ObjectId,
    language: Language,
}

/// A file's text, where its lines start, and its parse.
struct ParsedText {
    text: Rc<str>,
    lines: LineStarts,
    parsed: Arc<syntax::ParsedFile>,
}

impl MoveSources<'_> {
    /// Blob `oid` parsed as `language`, once, when its text parses within the remaining budget.
    fn parsed(
        &mut self,
        oid: &ObjectId,
        language: Language,
    ) -> Result<Option<Rc<ParsedText>>, Error> {
        let key = ParsedKey {
            oid: oid.clone(),
            language,
        };
        if let Some(parsed) = self.parsed.get(&key) {
            return Ok(parsed.clone());
        }
        if self.budget == 0 {
            return Ok(None);
        }
        let text = if let Some(text) = self.texts.get(oid) {
            text.clone()
        } else {
            super::check_cancelled(self.cancelled)?;
            match self.blobs.read(oid)? {
                Blob::Content(bytes) if bytes.len() <= self.budget => {
                    String::from_utf8(bytes).ok().map(Rc::from)
                }
                // A blob that does not fit spends the budget.
                Blob::Content(_) => {
                    self.budget = 0;
                    None
                }
                Blob::Oversized { .. } => None,
            }
        };
        let parsed = text.and_then(|text| {
            let Some(left) = self.budget.checked_sub(text.len()) else {
                self.budget = 0;
                return None;
            };
            self.budget = left;
            let parsed = fetch_blob(self.parses, oid, language, &text)?;
            Some(Rc::new(ParsedText {
                lines: LineStarts::of(&text),
                text,
                parsed,
            }))
        });
        self.parsed.insert(key, parsed.clone());
        Ok(parsed)
    }
}

/// Where each line of a text starts, and where the text ends.
struct LineStarts {
    starts: Vec<usize>,
    end: usize,
}

impl LineStarts {
    fn of(text: &str) -> Self {
        let starts = std::iter::once(0)
            .chain(
                text.match_indices('\n')
                    .map(|(at, _)| at + 1)
                    .filter(|&at| at < text.len()),
            )
            .collect();
        Self {
            starts,
            end: text.len(),
        }
    }

    /// The bytes that the zero-based `lines` span, each with its line ending.
    fn bytes(&self, lines: Range<usize>) -> Option<Range<usize>> {
        let start = *self.starts.get(lines.start)?;
        let end = if lines.is_empty() {
            start
        } else {
            self.starts.get(lines.end).copied().unwrap_or(self.end)
        };
        Some(start..end)
    }
}

impl ParsedText {
    /// The tokens of `end`'s lines, relative to them, as [`clip_tokens`] gives them; `None` when
    /// the lines are not this file's.
    fn clip(&self, end: &ScriptEnd<'_>, proven: bool) -> Option<Vec<Token<'_>>> {
        let bytes = self.lines.bytes(end.lines.clone())?;
        (self.text.get(bytes.clone())? == end.text)
            .then(|| clip_tokens(&self.parsed, &self.text, &bytes, proven))
    }
}

/// One end of a move, as its edit script reads it: its lines, each with its line ending, where
/// they are in their file, and that file's entry.
struct ScriptEnd<'a> {
    text: &'a str,
    lines: Range<usize>,
    entry: &'a EntrySide,
}

impl<'a> ScriptEnd<'a> {
    /// The lines `side` names: of its chunk's removed lines, in the base file, at the `source`
    /// end, and of its added lines, in the head file, at the target; `chunk_lines` keeps where
    /// the chunk's lines start for the next move that reads them.
    fn of(
        side: MoveSide,
        source: bool,
        units: &'a [Unit],
        files: &'a [FileChange],
        chunk_lines: &mut HashMap<(UnitIndex, bool), LineStarts>,
    ) -> Option<Self> {
        let unit = units.get(side.unit.get())?;
        let chunk = unit.chunk()?;
        let file = files.get(unit.file)?;
        let (text, first, entry) = if source {
            (&chunk.removed, chunk.old.start, file.old.as_ref()?)
        } else {
            (&chunk.added, chunk.new.start, file.new.as_ref()?)
        };
        let lines = side.offset..side.offset + side.len;
        let bytes = chunk_lines
            .entry((side.unit, source))
            .or_insert_with(|| LineStarts::of(text))
            .bytes(lines.clone())?;
        Some(Self {
            text: text.get(bytes)?,
            lines: first + lines.start..first + lines.end,
            entry,
        })
    }
}

/// The edit script from the source lines of `found` to its target lines, as a chunk's is built:
/// tokens and gap keys from the base file the lines leave and the head file they enter, each
/// parsed in the language its own path names, so a file renamed from `.txt` to `.json` is not
/// read as JSON before the rename.
///
/// Gaps are judged one by one, so a move that renames something can still have its other gaps
/// proven layout; the gaps before the two first tokens follow [`first_gaps_equivalent`].
/// Where either file has a parse error, the tokens are still the parser's, clipped to the
/// lines, but neither side's gaps have keys and every token compares by its text, so every
/// whitespace change stays one, and so does a change of quotes or of a semicolon.
/// Where the two ends are not in one language the proof supports, or the parse budget has run
/// out, the tokens are the lines' plain words and punctuation, and no gap is layout either.
fn move_edits(
    found: &Move,
    units: &[Unit],
    files: &[FileChange],
    sources: &mut MoveSources<'_>,
) -> Result<Vec<Edit>, Error> {
    let (Some(source), Some(target)) = (
        ScriptEnd::of(found.source, true, units, files, &mut sources.chunk_lines),
        ScriptEnd::of(found.target, false, units, files, &mut sources.chunk_lines),
    ) else {
        return Ok(Vec::new());
    };
    let language = match (
        Language::from_path(&source.entry.path),
        Language::from_path(&target.entry.path),
    ) {
        (Some(language), Some(other)) if language == other => Some(language),
        _ => None,
    };
    let parsed = if let Some(language) = language
        && let Some(old) = sources.parsed(&source.entry.oid, language)?
    {
        sources
            .parsed(&target.entry.oid, language)?
            .map(|new| (old, new))
    } else {
        None
    };
    // The tokens of each end within its file; `None` where the lines are not the file's.
    let clipped = parsed.as_ref().and_then(|(old, new)| {
        let proven = old.parsed.canonical.is_some() && new.parsed.canonical.is_some();
        Some((old.clip(&source, proven)?, new.clip(&target, proven)?))
    });
    let (old, new) =
        clipped.unwrap_or_else(|| (plain_tokens(source.text), plain_tokens(target.text)));
    let first = first_gaps_equivalent((source.text, &old), (target.text, &new));
    Ok(edits::edit_script(
        &ScriptSide {
            text: source.text,
            tokens: &old,
        },
        &ScriptSide {
            text: target.text,
            tokens: &new,
        },
        FirstGap::Equivalent(first),
    ))
}

/// Whether the gaps before the first tokens of a move's two ends, each its lines and their
/// tokens, are equivalent, so a change between them that only moves whitespace is layout.
///
/// Each gap starts at the token before it in its own file, outside the move's lines, and the
/// two files put different code there, so the two keys are not compared whole.
/// Within the lines, each gap is the blank lines the move starts with and its first line's
/// indentation.
/// The two are equivalent when the lines start with as many line breaks on both sides and both
/// keys say the same of the indentation after their last line break: that it means nothing, as
/// in Rust or inside Python's brackets, or that it is the same bytes, as at the start of a
/// Python statement.
/// Indentation that means nothing on one side and starts a statement on the other, even at
/// column zero, is not equivalent; neither is the gap before a file's first token, which the
/// proof keeps byte for byte, so a move that starts there shows its first line's indentation
/// changed.
fn first_gaps_equivalent(
    (source, old): (&str, &[Token<'_>]),
    (target, new): (&str, &[Token<'_>]),
) -> bool {
    let leading = |text: &str, tokens: &[Token<'_>]| {
        let first = tokens.first().map_or(text.len(), |token| token.bytes.start);
        text.get(..first).unwrap_or_default().matches('\n').count()
    };
    let (Some(Key::Proof(old_key)), Some(Key::Proof(new_key))) = (
        old.first().and_then(|token| token.key),
        new.first().and_then(|token| token.key),
    ) else {
        return false;
    };
    let indentation = syntax::gap_indentation(old_key);
    indentation.is_some()
        && indentation == syntax::gap_indentation(new_key)
        && leading(source, old) == leading(target, new)
}

/// The bytes of `text` that its zero-based `lines` span, each with its line ending.
pub(crate) fn line_bytes(text: &str, lines: Range<usize>) -> Option<Range<usize>> {
    LineStarts::of(text).bytes(lines)
}

/// How many bytes the per-chunk proofs of one file may parse, beyond the two whole files.
/// Each candidate chunk parses two hybrids about the file's size; candidates past the budget
/// stay unproven.
pub(crate) const CHUNK_PROOF_BUDGET: usize = 64 << 20;

/// One side of a file prepared for chunking: its lines, their byte offsets and its tokens.
struct Side<'a> {
    text: &'a str,
    lines: Vec<&'a str>,
    /// Byte offset of each line start, plus the text length at the end.
    offsets: Vec<usize>,
}

impl<'a> Side<'a> {
    fn new(text: &'a str) -> Self {
        let lines = split_lines(text);
        let mut offsets = Vec::with_capacity(lines.len() + 1);
        let mut offset = 0;
        for line in &lines {
            offsets.push(offset);
            offset += line.len();
        }
        offsets.push(offset);
        Self {
            text,
            lines,
            offsets,
        }
    }

    fn byte_range(&self, lines: &Range<usize>) -> Range<usize> {
        let start = self
            .offsets
            .get(lines.start)
            .copied()
            .unwrap_or(self.text.len());
        let end = self
            .offsets
            .get(lines.end)
            .copied()
            .unwrap_or(self.text.len());
        start..end
    }

    fn join(&self, lines: &Range<usize>) -> String {
        self.text
            .get(self.byte_range(lines))
            .unwrap_or("")
            .to_owned()
    }

    fn context(&self, lines: &Range<usize>) -> String {
        let before = lines.start.saturating_sub(CONTEXT_LINES)..lines.start;
        let after = lines.end..(lines.end + CONTEXT_LINES).min(self.lines.len());
        let mut context = self.join(&before);
        context.push('\0');
        context.push_str(&self.join(&after));
        context
    }
}

/// How large both files must be before parsing them on separate threads.
const PARALLEL_PARSE_MIN_BYTES: usize = 4 << 10;

/// Two workers suffice because a file comparison has two independent parses.
fn parse_workers_for(old: &str, new: &str) -> Option<&'static rayon::ThreadPool> {
    static WORKERS: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    if old.len().min(new.len()) < PARALLEL_PARSE_MIN_BYTES {
        return None;
    }
    WORKERS
        .get_or_init(|| {
            if std::thread::available_parallelism().ok()?.get() < 2 {
                return None;
            }
            rayon::ThreadPoolBuilder::new().num_threads(2).build().ok()
        })
        .as_ref()
}

/// One side of a text diff passed to [`chunks`], with its blob OID when the text came from Git.
#[derive(Clone, Copy)]
struct TextSide<'a> {
    text: &'a str,
    oid: Option<&'a ObjectId>,
}

#[cfg(test)]
impl<'a> TextSide<'a> {
    fn unkeyed(text: &'a str) -> Self {
        Self { text, oid: None }
    }
}

/// Parses both sides of a modified file, reusing cached parses by `(oid, language)` and running
/// `rayon::join` only when both sides miss and are large enough to benefit.
///
/// Parallel misses are admitted to `cache` after the join in old-then-new order so LRU eviction
/// does not depend on worker completion order.
fn parse_pair(
    cache: Option<&SharedParseCache>,
    language: Language,
    old: TextSide<'_>,
    new: TextSide<'_>,
    parallel_pair: bool,
) -> Option<(Arc<syntax::ParsedFile>, Arc<syntax::ParsedFile>)> {
    let lookup = |side: TextSide<'_>| cache?.get(side.oid?, language);
    let (old_hit, new_hit) = (lookup(old), lookup(new));
    if parallel_pair
        && old_hit.is_none()
        && new_hit.is_none()
        && let Some(workers) = parse_workers_for(old.text, new.text)
    {
        let (old_parsed, new_parsed) = workers.install(|| {
            rayon::join(
                || syntax::parse(language, old.text),
                || syntax::parse(language, new.text),
            )
        });
        let old_parsed = old_parsed.map(|parsed| store_side(cache, language, old, parsed));
        let new_parsed = new_parsed.map(|parsed| store_side(cache, language, new, parsed));
        return old_parsed.zip(new_parsed);
    }
    let resolve = |hit: Option<Arc<syntax::ParsedFile>>, side: TextSide<'_>| {
        hit.or_else(|| parse_and_store(cache, language, side))
    };
    Some((resolve(old_hit, old)?, resolve(new_hit, new)?))
}

#[cfg(test)]
fn chunks(
    language: Option<Language>,
    alignment: Alignment,
    old_side: Option<TextSide<'_>>,
    new_side: Option<TextSide<'_>>,
    cache: Option<&SharedParseCache>,
) -> FileChunks {
    chunks_with_pair(language, alignment, old_side, new_side, cache, true)
}

fn chunks_with_pair(
    language: Option<Language>,
    alignment: Alignment,
    old_side: Option<TextSide<'_>>,
    new_side: Option<TextSide<'_>>,
    cache: Option<&SharedParseCache>,
    parallel_pair: bool,
) -> FileChunks {
    let old = Side::new(old_side.map_or("", |side| side.text));
    let new = Side::new(new_side.map_or("", |side| side.text));
    let hunks = alignment.hunks(&old.lines, &new.lines);

    // The formatting proof needs both whole files; additions and deletions have nothing to prove.
    let parsed = match (language, old_side, new_side) {
        (Some(language), Some(old_side), Some(new_side)) if !hunks.is_empty() => {
            parse_pair(cache, language, old_side, new_side, parallel_pair)
        }
        _ => None,
    };
    let formatting_only = parsed.as_ref().is_some_and(|(old_parsed, new_parsed)| {
        old_parsed.canonical.is_some() && old_parsed.canonical == new_parsed.canonical
    });

    let context = FileParse {
        language,
        formatting_only,
        old: &old,
        new: &new,
        parsed: parsed
            .as_ref()
            .map(|(old_parsed, new_parsed)| (old_parsed.as_ref(), new_parsed.as_ref())),
        prose: OnceCell::new(),
    };
    // Rewraps pay from a budget of their own, so they never starve the strict proofs.
    let mut budgets = Budgets {
        formatting: CHUNK_PROOF_BUDGET,
        rewrap: CHUNK_PROOF_BUDGET,
    };
    let chunks = hunks
        .iter()
        .zip(regions(&old, &new, &hunks))
        .map(|(hunk, region)| {
            let removed = old.join(&hunk.before);
            let added = new.join(&hunk.after);
            let ChunkProof {
                whitespace_only,
                proof,
                edits,
            } = prove_chunk(&context, hunk, &removed, &added, &mut budgets);
            let mut context = old.context(&hunk.before);
            context.push('\0');
            context.push_str(&new.context(&hunk.after));
            let chunk = Chunk {
                old: LineRange {
                    start: hunk.before.start,
                    len: hunk.before.len(),
                },
                new: LineRange {
                    start: hunk.after.start,
                    len: hunk.after.len(),
                },
                edits,
                removed,
                added,
                whitespace_only,
                context: hex_digest(context.as_bytes()),
            };
            FileChunk {
                chunk,
                proof,
                region,
            }
        })
        .collect();
    FileChunks {
        chunks,
        formatting_only,
    }
}

/// File-level context shared across each chunk's formatting proof and edit script.
struct FileParse<'a> {
    language: Option<Language>,
    formatting_only: bool,
    old: &'a Side<'a>,
    new: &'a Side<'a>,
    parsed: Option<(&'a syntax::ParsedFile, &'a syntax::ParsedFile)>,
    /// The canonical forms of the two whole files that take a rewrap of comments for
    /// formatting, computed for the first chunk that could be one.
    prose: OnceCell<Option<(Vec<u8>, Vec<u8>)>>,
}

impl FileParse<'_> {
    /// Puts the words of the paragraph of prose each side of `hunk` holds in place of the tokens
    /// of `old` and `new` they lie in, where the two pair ([`prose::pair_words`]).
    fn pair_words(&self, hunk: &text::Hunk, old: &mut Vec<Token<'_>>, new: &mut Vec<Token<'_>>) {
        let (Some(language), Some((old_parsed, new_parsed))) = (self.language, self.parsed) else {
            return;
        };
        prose::pair_words(
            prose::Side {
                lines: self.old.byte_range(&hunk.before),
                paragraphs: &old_parsed.paragraphs,
                tokens: old,
            },
            prose::Side {
                lines: self.new.byte_range(&hunk.after),
                paragraphs: &new_parsed.paragraphs,
                tokens: new,
            },
            language != Language::Markdown,
        );
    }
}

/// What the per-chunk proofs of one file may still parse, in bytes.
struct Budgets {
    formatting: usize,
    rewrap: usize,
}

/// The formatting proof and edit script of one chunk.
struct ChunkProof {
    whitespace_only: bool,
    proof: Proof,
    edits: Vec<Edit>,
}

/// Computes `whitespace_only`, the per-chunk formatting proof and the token edit script for one
/// hunk, skipping tokenization on pure additions and deletions.
fn prove_chunk(
    context: &FileParse<'_>,
    hunk: &text::Hunk,
    removed: &str,
    added: &str,
    budgets: &mut Budgets,
) -> ChunkProof {
    if removed.is_empty() || added.is_empty() {
        return ChunkProof {
            whitespace_only: false,
            proof: if context.formatting_only {
                Proof::Formatting
            } else {
                Proof::Unproven
            },
            edits: vec![Edit {
                kind: EditKind::Changed,
                removed: 0..removed.len(),
                added: 0..added.len(),
            }],
        };
    }
    let (mut removed_tokens, mut added_tokens) =
        if let Some((old_parsed, new_parsed)) = context.parsed {
            let proven = old_parsed.canonical.is_some() && new_parsed.canonical.is_some();
            (
                clip_tokens(
                    old_parsed,
                    context.old.text,
                    &context.old.byte_range(&hunk.before),
                    proven,
                ),
                clip_tokens(
                    new_parsed,
                    context.new.text,
                    &context.new.byte_range(&hunk.after),
                    proven,
                ),
            )
        } else {
            (plain_tokens(removed), plain_tokens(added))
        };
    let whitespace_only = removed_tokens
        .iter()
        .map(|token| removed.get(token.bytes.clone()))
        .eq(added_tokens
            .iter()
            .map(|token| added.get(token.bytes.clone())));
    // Tokens that differ only by what the canonical form leaves out or records by meaning, such
    // as trailing commas, quotes and statements' semicolons, may still be formatting, which only
    // the proof can tell.
    let same_kept_tokens = whitespace_only
        || context.parsed.is_some_and(|(old_parsed, new_parsed)| {
            let (old, new) = (context.old, context.new);
            old_parsed
                .kept_items(old.text, &old.byte_range(&hunk.before))
                .eq(new_parsed.kept_items(new.text, &new.byte_range(&hunk.after)))
        });
    let proof = if context.formatting_only
        || (same_kept_tokens
            && chunk_is_formatting_only(
                context.language,
                context.old,
                context.new,
                context.parsed,
                hunk,
                &mut budgets.formatting,
            )) {
        Proof::Formatting
    } else if !whitespace_only
        && same_words(removed, added)
        && chunk_is_rewrap(context, hunk, &mut budgets.rewrap)
    {
        Proof::Rewrap
    } else {
        Proof::Unproven
    };
    context.pair_words(hunk, &mut removed_tokens, &mut added_tokens);
    let edits = edits::edit_script(
        &ScriptSide {
            text: removed,
            tokens: &removed_tokens,
        },
        &ScriptSide {
            text: added,
            tokens: &added_tokens,
        },
        FirstGap::Keys,
    );
    ChunkProof {
        whitespace_only,
        proof,
        edits,
    }
}

/// The region of each of a file's `hunks`: how many boundaries come before it, a boundary being an
/// unchanged line of code whose trimmed text occurs once in each version of the file, so it marks
/// one place. Repeated lines such as Ruby's `end` mark none, nor do blank lines and brackets.
fn regions(old: &Side<'_>, new: &Side<'_>, hunks: &[text::Hunk]) -> Vec<usize> {
    if hunks.len() < 2 {
        return vec![0; hunks.len()];
    }
    let mut occurrences: HashMap<&str, (usize, usize)> = HashMap::new();
    for line in &old.lines {
        occurrences.entry(line.trim()).or_default().0 += 1;
    }
    for line in &new.lines {
        occurrences.entry(line.trim()).or_default().1 += 1;
    }
    let boundary = |line: &str| {
        let text = line.trim();
        text::anchorable(text) && occurrences.get(text) == Some(&(1, 1))
    };
    let mut region = 0;
    let mut unchanged_from = 0;
    hunks
        .iter()
        .map(|hunk| {
            region += new
                .lines
                .get(unchanged_from..hunk.after.start)
                .unwrap_or_default()
                .iter()
                .filter(|line| boundary(line))
                .count();
            unchanged_from = hunk.after.end;
            region
        })
        .collect()
}

/// Proves one chunk formatting-only on its own, for a file whose other changes are real.
///
/// Two hybrids are parsed: the old file with only this chunk applied, and the new file with
/// only this chunk reverted. The chunk is a pure reformat only when the first has the old
/// file's canonical tree and the second the new file's, so it is proven both on its own and
/// beside every other change of the file; another chunk that, say, opens a string around it
/// breaks the second comparison. A parse error in any of the four trees, or an unsupported
/// language, leaves it unproven. The grammar decides what is significant, such as Python's
/// indentation or JavaScript's automatic semicolons.
fn chunk_is_formatting_only(
    language: Option<Language>,
    old: &Side<'_>,
    new: &Side<'_>,
    parsed: Option<(&syntax::ParsedFile, &syntax::ParsedFile)>,
    hunk: &text::Hunk,
    budget: &mut usize,
) -> bool {
    let (Some(language), Some((old_parsed, new_parsed))) = (language, parsed) else {
        return false;
    };
    let (Some(old_canonical), Some(new_canonical)) = (&old_parsed.canonical, &new_parsed.canonical)
    else {
        return false;
    };
    splice_proof(
        |text| syntax::canonical(language, text),
        (old, old_canonical),
        (new, new_canonical),
        hunk,
        budget,
    )
}

/// Proves one chunk a rewrap of comments on its own, as [`chunk_is_formatting_only`] proves one
/// formatting-only, by the canonical form that takes a rewrap for formatting. That form of the
/// two whole files pays from `budget` too, once per file.
fn chunk_is_rewrap(context: &FileParse<'_>, hunk: &text::Hunk, budget: &mut usize) -> bool {
    let (Some(language), Some(_)) = (context.language, context.parsed) else {
        return false;
    };
    let canonical = |text: &str| syntax::prose_canonical(language, text);
    let prose = context.prose.get_or_init(|| {
        *budget = budget.checked_sub(context.old.text.len() + context.new.text.len())?;
        Some((canonical(context.old.text)?, canonical(context.new.text)?))
    });
    let Some((old_canonical, new_canonical)) = prose else {
        return false;
    };
    splice_proof(
        canonical,
        (context.old, old_canonical),
        (context.new, new_canonical),
        hunk,
        budget,
    )
}

/// Whether `hunk` changes nothing `canonical` keeps, by the two-way splice of
/// [`syntax::splice_is_formatting_only`] between the old and new file with their canonical
/// forms, when `budget` can pay for parsing both hybrids.
fn splice_proof(
    canonical: impl Fn(&str) -> Option<Vec<u8>>,
    (old, old_canonical): (&Side<'_>, &[u8]),
    (new, new_canonical): (&Side<'_>, &[u8]),
    hunk: &text::Hunk,
    budget: &mut usize,
) -> bool {
    let cost = old.text.len() + new.text.len();
    if cost > *budget {
        return false;
    }
    *budget -= cost;
    syntax::splice_is_formatting_only(
        canonical,
        &syntax::Spliced {
            text: old.text,
            canonical: old_canonical,
            range: old.byte_range(&hunk.before),
        },
        &syntax::Spliced {
            text: new.text,
            canonical: new_canonical,
            range: new.byte_range(&hunk.after),
        },
    )
}

/// Whether `removed` and `added` read the same once whitespace and the characters of comment
/// markers are left out, as a rewrap of comments must: a cheap test before its proof.
pub(crate) fn same_words(removed: &str, added: &str) -> bool {
    let kept = |character: &char| !character.is_whitespace() && !"/#*!".contains(*character);
    removed.chars().filter(kept).eq(added.chars().filter(kept))
}

/// Returns the tokens of `parsed`, the parse of `text`, overlapping `range`, clipped to it and
/// made relative to its start.
/// Where `proven`, as when both files the tokens are compared between parse, each has what the
/// proof compares of it, and the proof's key of the gap before it when it lies wholly inside
/// `range`; elsewhere each compares by its text.
fn clip_tokens<'a>(
    parsed: &'a syntax::ParsedFile,
    text: &'a str,
    range: &Range<usize>,
    proven: bool,
) -> Vec<Token<'a>> {
    parsed
        .clip(text, range)
        .map(|token| Token {
            bytes: token.bytes.start - range.start..token.bytes.end - range.start,
            key: (proven && token.whole)
                .then(|| parsed.gap_key(token.index))
                .flatten()
                .map(Key::Proof),
            item: proven.then_some(token.item),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::cell::OnceCell;
    use std::collections::HashMap;
    use std::ops::Range;

    use color_eyre::eyre;
    use indoc::{formatdoc, indoc};

    use super::{
        Budgets, FileChunk, FileParse, LazyBlobs, MOVE_PROOF_BUDGET, MOVE_SCRIPT_BUDGET, MoveProof,
        MoveSources, OriginalCanonical, SharedBaseIndex, SharedEvidenceCache, SharedParseCache,
        Side, TextSide, analyze_diff, analyze_with_cache, chunk_is_formatting_only, chunks,
        escape_bytes, fetch_blob, move_is_formatting_only, prove_chunk,
    };
    use crate::analysis::{
        Alignment, Analysis, EditKind, FileUnit, MoveKind, NoiseCategory, Proof,
    };
    use crate::error::Error;
    use crate::git::Repo;
    use crate::ids::{ObjectId, UnitIndex};
    use crate::syntax::{self, Language};
    use crate::{testing, text};

    /// Compares a cached analysis against a cold recomputation: the full sealed analysis and
    /// every unit's evidence digest must match.
    fn assert_equivalent(warm: &Analysis, cold: &Analysis) {
        assert_eq!(warm, cold);
        for index in 0..warm.units.len() {
            let unit = UnitIndex::new(index);
            assert_eq!(
                warm.evidence_digest(unit),
                cold.evidence_digest(unit),
                "unit {index} evidence digest"
            );
        }
    }

    /// Commits all files in `dir` and returns the new commit ID.
    fn commit_all(dir: &std::path::Path, message: &str) -> eyre::Result<ObjectId> {
        testing::git(dir, &["add", "-A"])?;
        commit_staged(dir, message)
    }

    fn commit_staged(dir: &std::path::Path, message: &str) -> eyre::Result<ObjectId> {
        testing::git(dir, &["commit", "--quiet", "--no-verify", "-m", message])?;
        Ok(ObjectId::parse(&testing::git(
            dir,
            &["rev-parse", "HEAD"],
        )?)?)
    }

    /// Analyzes `(base, head)` both through `cache` and cold, asserting full equivalence, and
    /// returns the cached result.
    fn check_cached(
        repo: &Repo,
        base: &ObjectId,
        head: &ObjectId,
        cache: &SharedEvidenceCache,
    ) -> eyre::Result<Analysis> {
        let warm = analyze_with_cache(repo, base, head, Alignment::Code, Some(cache))?;
        let cold = analyze_with_cache(repo, base, head, Alignment::Code, None)?;
        assert_equivalent(&warm, &cold);
        Ok(warm)
    }

    const MOVED_CODE: &str = indoc! {"
        let key = record(0);
        let value = lookup(key);
        store(key, value);
    "};
    const SOURCE_HEADER: &str = "source_context();\n";
    const TARGET_HEADER: &str = "target_context();\n";
    const COPIED_CODE: &str = indoc! {"
        let name = normalize(item.name);
        let title = make_title(name, item.kind);
        register(title, item.metadata);
    "};

    fn move_fixture() -> eyre::Result<tempfile::TempDir> {
        let fixture = testing::committed(&[("origin.txt", COPIED_CODE)])?;
        std::fs::write(
            fixture.path().join("source.txt"),
            [SOURCE_HEADER, MOVED_CODE].concat(),
        )?;
        std::fs::write(fixture.path().join("target.txt"), TARGET_HEADER)?;
        Ok(fixture)
    }

    struct SnapshotPair {
        base: ObjectId,
        head: ObjectId,
    }

    /// Commits the base as it stands, captures the move and copy, then puts back the base files
    /// so the next capture can change its base independently of the move and copy.
    fn capture_pair(repo: &Repo) -> eyre::Result<SnapshotPair> {
        let root = repo
            .work_tree()
            .ok_or_else(|| eyre::eyre!("fixture is bare"))?;
        let source = root.join("source.txt");
        let target = root.join("target.txt");
        let copy = root.join("copy.txt");
        let base = commit_all(root, "base")?;
        std::fs::write(&source, SOURCE_HEADER)?;
        std::fs::write(&target, [TARGET_HEADER, MOVED_CODE].concat())?;
        std::fs::write(&copy, COPIED_CODE)?;
        let head = commit_all(root, "head")?;
        std::fs::write(&source, [SOURCE_HEADER, MOVED_CODE].concat())?;
        std::fs::write(&target, TARGET_HEADER)?;
        std::fs::remove_file(copy)?;
        Ok(SnapshotPair { base, head })
    }

    fn check_base_index(repo: &Repo, cache: &SharedEvidenceCache) -> eyre::Result<Analysis> {
        check_indexed_pair(repo, &capture_pair(repo)?, cache)
    }

    fn check_indexed_pair(
        repo: &Repo,
        pair: &SnapshotPair,
        cache: &SharedEvidenceCache,
    ) -> eyre::Result<Analysis> {
        let SnapshotPair { base, head } = pair;
        let indexed = analyze_with_cache(repo, base, head, Alignment::Code, Some(cache))?;
        let scanned = analyze_with_cache(repo, base, head, Alignment::Code, None)?;
        assert_eq!(serde_json::to_vec(&indexed)?, serde_json::to_vec(&scanned)?);
        assert!(cache.base.is_indexed());
        Ok(indexed)
    }

    #[test]
    fn base_index_recounts_paths_on_base_changes() -> eyre::Result<()> {
        let fixture = move_fixture()?;
        let dir = fixture.path();
        let repo = Repo::discover(dir)?;
        let duplicate = dir.join("duplicate.txt");
        let cache = SharedEvidenceCache::default();
        std::fs::copy(dir.join("source.txt"), &duplicate)?;
        let ambiguous = check_base_index(&repo, &cache)?;
        assert_eq!(ambiguous.moves, []);
        assert_eq!(ambiguous.copies.len(), 1);
        assert_eq!(ambiguous.copies[0].origin.path, "origin.txt");

        std::fs::remove_file(&duplicate)?;
        let unique = check_base_index(&repo, &cache)?;
        assert_eq!(unique.moves.len(), 1);
        assert_eq!(unique.copies.len(), 1);

        std::fs::rename(dir.join("origin.txt"), dir.join("renamed.txt"))?;
        let renamed = check_base_index(&repo, &cache)?;
        assert_eq!(renamed.moves.len(), 1);
        assert_eq!(renamed.copies.len(), 1);
        assert_eq!(renamed.copies[0].origin.path, "renamed.txt");

        std::fs::copy(dir.join("source.txt"), &duplicate)?;
        assert_eq!(check_base_index(&repo, &cache)?.moves, []);

        let repeated = dir.join("repeated");
        std::fs::create_dir(&repeated)?;
        // The source and its first duplicate already contribute two occurrences.
        for index in 0..255 {
            std::fs::copy(dir.join("source.txt"), repeated.join(index.to_string()))?;
            std::fs::copy(
                dir.join("renamed.txt"),
                repeated.join(format!("copy-{index}")),
            )?;
        }
        let saturated = check_base_index(&repo, &cache)?;
        assert_eq!(saturated.moves, []);
        assert_eq!(saturated.copies, []);

        std::fs::remove_dir_all(repeated)?;
        std::fs::remove_file(duplicate)?;
        let unique_again = check_base_index(&repo, &cache)?;
        assert_eq!(unique_again.moves.len(), 1);
        assert_eq!(unique_again.copies.len(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn base_index_counts_unnamed_paths_and_decodes_lines_individually() -> eyre::Result<()> {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;
        use std::path::Path;

        let fixture = tempfile::tempdir()?;
        let dir = fixture.path();
        testing::git(dir, &["init", "--quiet", "--initial-branch=main"])?;
        let repo = Repo::discover(dir)?;
        let cache = SharedEvidenceCache::default();
        let origin = [b"\xff\n", COPIED_CODE.as_bytes()].concat();
        let source = [SOURCE_HEADER, MOVED_CODE].concat();
        let target = [TARGET_HEADER, MOVED_CODE].concat();
        let base_files: &[(&Path, &[u8])] = &[
            (Path::new("origin.txt"), &origin),
            (Path::new("source.txt"), source.as_bytes()),
            (Path::new("target.txt"), TARGET_HEADER.as_bytes()),
        ];
        let head_files: &[(&Path, &[u8])] = &[
            (Path::new("source.txt"), SOURCE_HEADER.as_bytes()),
            (Path::new("target.txt"), target.as_bytes()),
            (Path::new("copy.txt"), COPIED_CODE.as_bytes()),
        ];
        testing::stage_bytes(dir, base_files)?;
        let base = commit_staged(dir, "unique base")?;
        testing::stage_bytes(dir, head_files)?;
        let head = commit_staged(dir, "move and copy")?;
        let unique = check_indexed_pair(&repo, &SnapshotPair { base, head }, &cache)?;
        assert_eq!(unique.moves.len(), 1);
        assert_eq!(unique.copies.len(), 1);
        assert_eq!(unique.copies[0].origin.lines.start, 1);

        testing::stage_bytes(dir, base_files)?;
        testing::remove_from_index(dir, Path::new("copy.txt"))?;
        testing::stage_bytes(
            dir,
            &[
                (Path::new(OsStr::from_bytes(b"copy-\xff")), &origin),
                (
                    Path::new(OsStr::from_bytes(b"move-\xff")),
                    source.as_bytes(),
                ),
            ],
        )?;
        let base = commit_staged(dir, "duplicate base")?;
        testing::stage_bytes(dir, head_files)?;
        let head = commit_staged(dir, "move and copy with duplicates")?;
        let unnamed = check_indexed_pair(&repo, &SnapshotPair { base, head }, &cache)?;
        assert_eq!(unnamed.moves, []);
        assert_eq!(unnamed.copies, []);
        Ok(())
    }

    #[test]
    fn base_index_budget_falls_back_to_the_complete_scan() -> eyre::Result<()> {
        let fixture = move_fixture()?;
        let repo = Repo::discover(fixture.path())?;
        let SnapshotPair { base, head } = capture_pair(&repo)?;
        let cache = SharedEvidenceCache {
            base: SharedBaseIndex::with_limit(1_024),
            ..SharedEvidenceCache::default()
        };
        let fallback = check_cached(&repo, &base, &head, &cache)?;
        assert!(!cache.base.is_indexed());
        assert_eq!(fallback.moves.len(), 1);
        assert_eq!(fallback.copies.len(), 1);
        Ok(())
    }

    #[test]
    fn base_index_compacts_dead_ids_without_rereading_surviving_blobs() -> eyre::Result<()> {
        use std::fmt::Write as _;

        let fixture = move_fixture()?;
        let repo = Repo::discover(fixture.path())?;
        let catalog = fixture.path().join("catalog.txt");
        let text = |prefix, lines| {
            let mut text = String::new();
            for line in 0..lines {
                writeln!(text, "{prefix} distinct base line {line:03}")?;
            }
            Ok::<_, std::fmt::Error>(text)
        };
        std::fs::write(&catalog, text("old", 256)?)?;
        let SnapshotPair {
            base: old_base,
            head: old_head,
        } = capture_pair(&repo)?;
        std::fs::write(&catalog, text("new", 128)?)?;
        let SnapshotPair { base, head } = capture_pair(&repo)?;

        let fresh_old = SharedEvidenceCache::default();
        check_cached(&repo, &old_base, &old_head, &fresh_old)?;
        let old_bytes = fresh_old
            .base_index_bytes()
            .ok_or_else(|| eyre::eyre!("missing old index"))?;
        let fresh = SharedEvidenceCache::default();
        check_cached(&repo, &base, &head, &fresh)?;
        let bytes = fresh
            .base_index_bytes()
            .ok_or_else(|| eyre::eyre!("missing index"))?;
        for limit in [old_bytes.max(bytes), usize::MAX] {
            let cache = SharedEvidenceCache {
                base: SharedBaseIndex::with_limit(limit),
                ..SharedEvidenceCache::default()
            };
            check_cached(&repo, &old_base, &old_head, &cache)?;
            assert_eq!(cache.base_index_bytes(), Some(old_bytes));
            check_cached(&repo, &base, &head, &cache)?;
            assert_eq!(cache.base.summary_reads(), Some(1));
            let compacted = cache
                .base_index_bytes()
                .ok_or_else(|| eyre::eyre!("missing compacted index"))?;
            assert!(compacted <= bytes);
        }
        Ok(())
    }

    #[test]
    fn warm_base_tree_reuses_the_aggregate_and_summaries() -> eyre::Result<()> {
        let fixture = move_fixture()?;
        let repo = Repo::discover(fixture.path())?;
        let cache = SharedEvidenceCache::default();
        let SnapshotPair { base, head } = capture_pair(&repo)?;
        check_cached(&repo, &base, &head, &cache)?;
        let reads = cache
            .base
            .summary_reads()
            .ok_or_else(|| eyre::eyre!("missing index"))?;
        assert!(reads > 0);

        let next = capture_pair(&repo)?;
        assert_ne!(base, next.base);
        assert_eq!(repo.tree_of(&base)?, repo.tree_of(&next.base)?);
        check_cached(&repo, &next.base, &next.head, &cache)?;
        assert_eq!(cache.base.builds(), 1);
        assert_eq!(cache.base.summary_reads(), Some(reads));
        Ok(())
    }

    #[test]
    fn a_contended_base_index_uses_the_exact_scan() -> eyre::Result<()> {
        let fixture = move_fixture()?;
        let repo = Repo::discover(fixture.path())?;
        let cache = SharedEvidenceCache::default();
        let SnapshotPair { base, head } = capture_pair(&repo)?;
        let result = cache
            .base
            .while_locked(|| check_cached(&repo, &base, &head, &cache))?;
        assert_eq!(result.moves.len(), 1);
        assert_eq!(result.copies.len(), 1);
        assert_eq!(cache.base.builds(), 0);
        Ok(())
    }

    #[test]
    fn build_and_origin_callbacks_run_outside_the_index_lock() -> eyre::Result<()> {
        let fixture = move_fixture()?;
        let repo = Repo::discover(fixture.path())?;
        let cache = SharedEvidenceCache::default();
        let SnapshotPair { base, head } = capture_pair(&repo)?;
        let draft = analyze_diff(&repo, &base, &head, Alignment::Code, Some(&cache))?;
        let during_build = std::cell::Cell::new(false);
        let completed = draft.complete(
            &|| {
                assert!(cache.base.lock_is_free());
                false
            },
            &|_| {
                assert!(cache.base.lock_is_free());
                if !during_build.replace(true) {
                    let independent = check_cached(&repo, &base, &head, &cache);
                    assert!(independent.is_ok());
                    assert_eq!(cache.base.builds(), 1);
                }
                false
            },
        )?;
        assert!(during_build.get());
        assert_eq!(completed.analysis.copies.len(), 1);
        Ok(())
    }

    #[test]
    fn a_base_read_failure_returns_no_completed_diff() -> eyre::Result<()> {
        let fixture = move_fixture()?;
        let repo = Repo::discover(fixture.path())?;
        let SnapshotPair { base, head } = capture_pair(&repo)?;
        let cache = SharedEvidenceCache::default();
        let draft = analyze_diff(&repo, &base, &head, Alignment::Code, Some(&cache))?;
        let blob = testing::git(
            fixture.path(),
            &["rev-parse", &format!("{base}:origin.txt")],
        )?;
        let (prefix, rest) = blob.split_at(2);
        let object = repo.git_dir().join("objects").join(prefix).join(rest);
        let hidden = fixture.path().join("hidden-object");
        std::fs::rename(&object, &hidden)?;
        let failed = draft.complete(&|| false, &|_| false);
        let synchronous = analyze_with_cache(&repo, &base, &head, Alignment::Code, Some(&cache));
        let absent = ObjectId::parse(&blob)?;
        let mut blobs = LazyBlobs::new(&repo);
        let mut proof = MoveProof {
            blobs: &mut blobs,
            parses: None,
            cancelled: &|| false,
            texts: HashMap::new(),
            budget: MOVE_PROOF_BUDGET,
        };
        assert!(matches!(proof.text(&absent), Err(Error::MissingObject(_))));
        let mut scripts = MoveSources {
            blobs: &mut blobs,
            parses: None,
            cancelled: &|| false,
            texts: HashMap::new(),
            parsed: HashMap::new(),
            chunk_lines: HashMap::new(),
            budget: MOVE_SCRIPT_BUDGET,
        };
        assert!(matches!(
            scripts.parsed(&absent, Language::Rust),
            Err(Error::MissingObject(_))
        ));
        std::fs::rename(hidden, object)?;
        assert!(failed.is_err());
        assert!(synchronous.is_err());
        assert!(!cache.base.is_indexed());
        let complete = check_cached(&repo, &base, &head, &cache)?;
        assert_eq!(complete.moves.len(), 1);
        assert_eq!(complete.copies.len(), 1);
        Ok(())
    }

    #[test]
    fn completing_a_draft_only_annotates_its_units() -> eyre::Result<()> {
        let fixture = move_fixture()?;
        let repo = Repo::discover(fixture.path())?;
        let SnapshotPair { base, head } = capture_pair(&repo)?;
        let cache = SharedEvidenceCache::default();
        let draft = analyze_diff(&repo, &base, &head, Alignment::Code, Some(&cache))?;
        let files = draft.files().to_vec();
        let units = draft.units().to_vec();
        let mut complete = draft.complete(&|| false, &|_| false)?.into_analysis();
        assert_eq!(complete.moves.len(), 1);
        assert_eq!(complete.copies.len(), 1);
        assert!(complete.units.iter().any(|unit| unit.moved));
        assert_eq!(complete.files, files);
        for unit in &mut complete.units {
            unit.moved = false;
        }
        assert_eq!(complete.units, units);
        Ok(())
    }

    #[test]
    fn completing_an_owned_draft_reuses_its_files_and_units() -> eyre::Result<()> {
        let fixture = move_fixture()?;
        let repo = Repo::discover(fixture.path())?;
        let SnapshotPair { base, head } = capture_pair(&repo)?;
        let draft = analyze_diff(&repo, &base, &head, Alignment::Code, None)?;
        let files = draft.files().as_ptr();
        let units = draft.units().as_ptr();
        let complete = draft
            .into_completed(&|| false, &|_| false, &mut LazyBlobs::new(&repo))?
            .into_analysis();
        assert_eq!(complete.files.as_ptr(), files);
        assert_eq!(complete.units.as_ptr(), units);
        assert_eq!(complete.moves.len(), 1);
        assert_eq!(complete.copies.len(), 1);
        Ok(())
    }

    #[test]
    fn cancelling_during_the_base_pass_discards_the_incomplete_index() -> eyre::Result<()> {
        let fixture = move_fixture()?;
        let repo = Repo::discover(fixture.path())?;
        let SnapshotPair { base, head } = capture_pair(&repo)?;
        let cache = SharedEvidenceCache::default();
        let draft = analyze_diff(&repo, &base, &head, Alignment::Code, Some(&cache))?;
        let checks = std::cell::Cell::new(0);
        let cancelled = draft.complete(&|| false, &|_| {
            checks.set(checks.get() + 1);
            checks.get() == 4
        });
        assert!(matches!(cancelled, Err(Error::AnalysisCancelled)));
        assert!(!cache.base.is_indexed());
        let retried = check_cached(&repo, &base, &head, &cache)?;
        assert!(cache.base.is_indexed());
        assert_eq!(retried.moves.len(), 1);
        assert_eq!(retried.copies.len(), 1);
        Ok(())
    }

    #[test]
    fn a_superseded_head_can_finish_the_base_index() -> eyre::Result<()> {
        let fixture = move_fixture()?;
        let repo = Repo::discover(fixture.path())?;
        let SnapshotPair { base, head } = capture_pair(&repo)?;
        let cache = SharedEvidenceCache::default();
        let draft = analyze_diff(&repo, &base, &head, Alignment::Code, Some(&cache))?;
        let superseded = std::cell::Cell::new(false);
        let result = draft.complete(&|| superseded.get(), &|_| {
            superseded.set(true);
            false
        });
        assert!(matches!(result, Err(Error::AnalysisCancelled)));
        assert!(cache.base.is_indexed());
        Ok(())
    }

    /// Formatter pass: reformatted files (whole-file and mixed) and untouched cached files match
    /// a cold analysis.
    #[test]
    fn evidence_cache_matches_cold_on_formatter_pass() -> eyre::Result<()> {
        let dir = testing::committed(&[
            (
                "keep.rs",
                indoc! {"
                    fn keep() -> u32 {
                        1
                    }
                "},
            ),
            ("format_all.rs", "fn all(a: u32, b: u32) -> u32 { a + b }\n"),
            (
                "mixed.rs",
                indoc! {"
                    fn mixed(xs: &[u32]) -> u32 {
                        for x in xs { work(*x); }
                        let value = 1;
                        value
                    }
                "},
            ),
        ])?;
        let base = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        std::fs::write(
            dir.path().join("keep.rs"),
            indoc! {"
                fn keep() -> u32 {
                    2
                }
            "},
        )?;
        std::fs::write(
            dir.path().join("format_all.rs"),
            "fn all(a: u32, b: u32) -> u32 { a + b + 0 }\n",
        )?;
        let first = commit_all(dir.path(), "edit")?;

        let repo = Repo::discover(dir.path())?;
        let cache = SharedEvidenceCache::default();
        check_cached(&repo, &base, &first, &cache)?;

        // Formatter pass reformats `format_all.rs` and `mixed.rs` while `keep.rs` stays untouched.
        std::fs::write(
            dir.path().join("format_all.rs"),
            indoc! {"
                fn all(a: u32, b: u32) -> u32 {
                    a + b
                }
            "},
        )?;
        std::fs::write(
            dir.path().join("mixed.rs"),
            indoc! {"
                fn mixed(xs: &[u32]) -> u32 {
                    for x in xs {
                        work(*x);
                    }
                    let value = 2;
                    value
                }
            "},
        )?;
        let second = commit_all(dir.path(), "format")?;
        let hits_before = cache.hits();
        let analysis = check_cached(&repo, &base, &second, &cache)?;
        assert_eq!(cache.hits(), hits_before + 1, "keep.rs must hit the cache");
        let format_file = analysis
            .files
            .iter()
            .find(|file| file.display_path() == "format_all.rs")
            .ok_or_else(|| eyre::eyre!("missing format_all.rs"))?;
        assert!(format_file.formatting_only);
        Ok(())
    }

    /// One file edited, plus file added and file removed, reindex cached neighbors cleanly.
    #[test]
    fn evidence_cache_matches_cold_on_edit_add_and_remove() -> eyre::Result<()> {
        let dir = testing::committed(&[
            ("a.rs", "fn a() -> u32 { 1 }\n"),
            ("b.rs", "fn b() -> u32 { 1 }\n"),
            ("c.rs", "fn c() -> u32 { 1 }\n"),
        ])?;
        let base = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        std::fs::write(dir.path().join("a.rs"), "fn a() -> u32 { 2 }\n")?;
        std::fs::write(dir.path().join("b.rs"), "fn b() -> u32 { 2 }\n")?;
        std::fs::write(dir.path().join("c.rs"), "fn c() -> u32 { 2 }\n")?;
        let first = commit_all(dir.path(), "all changed")?;

        let repo = Repo::discover(dir.path())?;
        let cache = SharedEvidenceCache::default();
        check_cached(&repo, &base, &first, &cache)?;

        // Edit one file.
        std::fs::write(dir.path().join("b.rs"), "fn b() -> u32 { 3 }\n")?;
        let edited = commit_all(dir.path(), "edit one")?;
        check_cached(&repo, &base, &edited, &cache)?;

        // Add a file before `a.rs` in sort order, shifting every cached file's index.
        std::fs::write(dir.path().join("0_added.rs"), "fn added() -> u32 { 9 }\n")?;
        let added = commit_all(dir.path(), "add")?;
        check_cached(&repo, &base, &added, &cache)?;

        // Remove `a.rs`, shifting cached indices back down.
        std::fs::remove_file(dir.path().join("a.rs"))?;
        let removed = commit_all(dir.path(), "remove")?;
        check_cached(&repo, &base, &removed, &cache)?;
        Ok(())
    }

    /// Cross-file moves (plain and with edits) stay identical to a cold run when one side of the
    /// move is untouched and served from the cache.
    #[test]
    fn evidence_cache_matches_cold_on_cross_file_move() -> eyre::Result<()> {
        let moved_block = indoc! {"
            fn relocated_helper(first: u32, second: u32, third: u32) -> u32 {
                let alpha = first.wrapping_add(second);
                let beta = second.wrapping_add(third);
                let gamma = alpha.wrapping_mul(beta);
                let delta = gamma.wrapping_sub(first);
                let epsilon = delta.wrapping_add(second);
                let zeta = epsilon.wrapping_mul(third);
                let eta = zeta.wrapping_add(alpha);
                eta.wrapping_add(beta)
            }
        "};
        let dir = testing::committed(&[
            (
                "source.rs",
                &formatdoc! {"
                    fn keep_source() {{}}

                    {moved_block}"},
            ),
            ("dest.rs", "fn keep_dest() {}\n"),
            ("other.rs", "fn other() -> u32 { 1 }\n"),
        ])?;
        let base = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        // First capture deletes the block from `source.rs`, leaving `dest.rs` unchanged.
        std::fs::write(dir.path().join("source.rs"), "fn keep_source() {}\n")?;
        std::fs::write(dir.path().join("other.rs"), "fn other() -> u32 { 2 }\n")?;
        let first = commit_all(dir.path(), "remove from source")?;

        let repo = Repo::discover(dir.path())?;
        let cache = SharedEvidenceCache::default();
        let before_move = check_cached(&repo, &base, &first, &cache)?;
        assert_eq!(before_move.moves, []);

        // Second capture adds the block into `dest.rs` with an edit in the middle; `source.rs`
        // hits cache while move detection merges both halves into a move with edits.
        let edited_block = moved_block.replace("wrapping_sub", "saturating_sub");
        std::fs::write(
            dir.path().join("dest.rs"),
            formatdoc! {"
                fn keep_dest() {{}}

                {edited_block}"},
        )?;
        let second = commit_all(dir.path(), "move with edit")?;
        let hits_before_second = cache.parses.lock().hits;
        let with_edit = check_cached(&repo, &base, &second, &cache)?;
        assert_eq!(with_edit.moves.len(), 1);
        assert_eq!(
            with_edit.moves[0].kind,
            crate::analysis::MoveKind::MovedWithEdits
        );
        assert_ne!(with_edit.moves[0].edits, []);
        assert!(
            cache.parses.lock().hits > hits_before_second,
            "move edit script must reuse parses cached from file comparisons"
        );

        // Third capture makes the move exact; `source.rs` still hits file evidence while `dest.rs`
        // misses it, so building the draft alone must hit `dest.rs`'s cached base parse before
        // move detection runs.
        std::fs::write(
            dir.path().join("dest.rs"),
            formatdoc! {"
                fn keep_dest() {{}}

                {moved_block}"},
        )?;
        let third = commit_all(dir.path(), "exact move")?;
        let hits_before_draft = cache.parses.lock().hits;
        let draft = analyze_diff(&repo, &base, &third, Alignment::Code, Some(&cache))?;
        assert_eq!(
            cache.parses.lock().hits,
            hits_before_draft + 1,
            "chunks must reuse dest.rs's base parse before move detection runs"
        );
        let exact = draft
            .into_completed(&|| false, &|_| false, &mut LazyBlobs::new(&repo))?
            .into_analysis();
        let cold = analyze_with_cache(&repo, &base, &third, Alignment::Code, None)?;
        assert_equivalent(&exact, &cold);
        assert_eq!(exact.moves.len(), 1);
        assert_eq!(exact.moves[0].kind, crate::analysis::MoveKind::Moved);
        assert!(exact.units.iter().any(|unit| unit.moved));
        Ok(())
    }

    /// Renaming to another language or changing mode with identical blobs invalidates the key.
    #[test]
    fn evidence_cache_keys_language_and_mode_not_just_blobs() -> eyre::Result<()> {
        let base_json = indoc! {r#"
            {
              "alpha": 1,
              "beta": 2,
              "gamma": 3,
              "delta": 4,
              "value":1
            }
        "#};
        let formatted_json = indoc! {r#"
            {
              "alpha": 1,
              "beta": 2,
              "gamma": 3,
              "delta": 4,
              "value": 1
            }
        "#};
        let dir = testing::committed(&[("config.txt", base_json)])?;
        let base = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        std::fs::write(dir.path().join("config.txt"), formatted_json)?;
        let first = commit_all(dir.path(), "reformat as txt")?;

        let repo = Repo::discover(dir.path())?;
        let cache = SharedEvidenceCache::default();
        let as_txt = check_cached(&repo, &base, &first, &cache)?;
        assert!(!as_txt.files[0].formatting_only);
        assert_eq!(as_txt.files[0].language, None);

        // Same blobs, renamed to `.json`: language becomes JSON and formatting proof turns true.
        std::fs::rename(
            dir.path().join("config.txt"),
            dir.path().join("config.json"),
        )?;
        let renamed = commit_all(dir.path(), "rename to json")?;
        let as_json = check_cached(&repo, &base, &renamed, &cache)?;
        assert_eq!(as_json.files.len(), 1);
        assert_eq!(as_json.files[0].language, Some(Language::Json));
        assert!(as_json.files[0].formatting_only);

        // Same blobs and path, mode flipped to executable: a Mode unit must appear.
        testing::git(dir.path(), &["update-index", "--chmod=+x", "config.json"])?;
        testing::git(
            dir.path(),
            &["commit", "--quiet", "--no-verify", "-m", "chmod"],
        )?;
        let chmod = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        let executable = check_cached(&repo, &base, &chmod, &cache)?;
        assert!(
            executable
                .units
                .iter()
                .any(|unit| matches!(unit.kind, crate::analysis::UnitKind::File(FileUnit::Mode)))
        );
        Ok(())
    }

    /// An attributes-only change updates a file's generated-file classification even though its
    /// own path, mode and blobs did not change.
    #[test]
    fn evidence_cache_reflects_attributes_only_change() -> eyre::Result<()> {
        let dir = testing::committed(&[("output.rs", "fn old() -> u32 { 1 }\n")])?;
        let base = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        std::fs::write(dir.path().join("output.rs"), "fn new() -> u32 { 2 }\n")?;
        let first = commit_all(dir.path(), "edit output")?;

        let repo = Repo::discover(dir.path())?;
        let cache = SharedEvidenceCache::default();
        let plain = check_cached(&repo, &base, &first, &cache)?;
        assert_eq!(plain.files[0].noise, None);

        // Mark `output.rs` generated via `.gitattributes` without touching `output.rs`.
        std::fs::write(
            dir.path().join(".gitattributes"),
            "output.rs linguist-generated=true\n",
        )?;
        let marked = commit_all(dir.path(), "mark generated")?;
        let generated = check_cached(&repo, &base, &marked, &cache)?;
        let output = generated
            .files
            .iter()
            .find(|file| file.display_path() == "output.rs")
            .ok_or_else(|| eyre::eyre!("missing output.rs"))?;
        assert_eq!(output.noise, Some(NoiseCategory::Generated));

        // Removing the attribute flips it back to normal.
        std::fs::remove_file(dir.path().join(".gitattributes"))?;
        let unmarked = commit_all(dir.path(), "unmark generated")?;
        let restored = check_cached(&repo, &base, &unmarked, &cache)?;
        assert_eq!(restored.files[0].noise, None);
        Ok(())
    }

    /// Witness counts are global: a copy of the block in a third file keeps it from moving
    /// between two others, and removing that copy makes the move show even when both ends hit
    /// the file-evidence cache.
    #[test]
    fn evidence_cache_preserves_global_witness_counts() -> eyre::Result<()> {
        let block = indoc! {"
            let anchor_line_one = compute_alpha(input_a, input_b, input_c);
            let anchor_line_two = compute_beta(anchor_line_one, input_d, input_e);
            let anchor_line_three = compute_gamma(anchor_line_two, input_f, input_g);
        "};
        let dir = testing::committed(&[
            (
                "a_source.rs",
                &formatdoc! {"
                    fn keep_a() {{}}
                    {block}"},
            ),
            ("b_target.rs", "fn keep_b() {}\n"),
            ("c_crowd.rs", "fn keep_c() {}\n"),
        ])?;
        let base = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        std::fs::write(dir.path().join("a_source.rs"), "fn keep_a() {}\n")?;
        std::fs::write(
            dir.path().join("b_target.rs"),
            formatdoc! {"
                fn keep_b() {{}}
                {block}"},
        )?;
        // One more copy in `c_crowd.rs`: every line of the block occurs twice in the head.
        std::fs::write(
            dir.path().join("c_crowd.rs"),
            formatdoc! {"
                fn keep_c() {{}}
                {block}"},
        )?;
        let crowded = commit_all(dir.path(), "a second copy")?;

        let repo = Repo::discover(dir.path())?;
        let cache = SharedEvidenceCache::default();
        let suppressed = check_cached(&repo, &base, &crowded, &cache)?;
        assert_eq!(suppressed.moves, [], "no line of the block is a witness");

        // Drop the copy from `c_crowd.rs`; `a_source.rs` and `b_target.rs` are untouched
        // (cached), yet every line now occurs once in the head and the move shows.
        std::fs::write(dir.path().join("c_crowd.rs"), "fn keep_c() {}\n")?;
        let alone = commit_all(dir.path(), "one copy")?;
        let hits_before = cache.hits();
        let detected = check_cached(&repo, &base, &alone, &cache)?;
        assert_eq!(
            cache.hits(),
            hits_before + 2,
            "a_source.rs and b_target.rs must both hit the cache"
        );
        assert_ne!(
            detected.moves,
            [],
            "a witness restores the move between untouched cached files"
        );
        Ok(())
    }

    /// The file evidence cache stays within its byte limit and evicts least-recently-used
    /// entries first.
    #[test]
    fn evidence_cache_is_bounded_by_lru() -> eyre::Result<()> {
        let dir = testing::committed(&[
            ("a.rs", "fn a() -> u32 { 1 }\n"),
            ("b.rs", "fn b() -> u32 { 1 }\n"),
            ("c.rs", "fn c() -> u32 { 1 }\n"),
        ])?;
        let base = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        let padding = "let line_padding = 1234567890;\n".repeat(40);
        std::fs::write(
            dir.path().join("a.rs"),
            formatdoc! {"
                fn a() {{}}
                {padding}"},
        )?;
        std::fs::write(
            dir.path().join("b.rs"),
            formatdoc! {"
                fn b() {{}}
                {padding}"},
        )?;
        let first = commit_all(dir.path(), "two files")?;
        let repo = Repo::discover(dir.path())?;

        // Measure two entries, then cap the cache so only two fit.
        let probe = SharedEvidenceCache::default();
        analyze_with_cache(&repo, &base, &first, Alignment::Code, Some(&probe))?;
        let two_bytes = probe.lock().retained_bytes;
        assert_eq!(probe.lock().entries.len(), 2);

        let bounded = SharedEvidenceCache::with_limit(two_bytes);
        analyze_with_cache(&repo, &base, &first, Alignment::Code, Some(&bounded))?;
        assert_eq!(bounded.lock().entries.len(), 2);
        assert!(bounded.lock().retained_bytes <= two_bytes);

        // Adding a third large file forces eviction while staying within the byte bound.
        std::fs::write(
            dir.path().join("c.rs"),
            formatdoc! {"
                fn c() {{}}
                {padding}"},
        )?;
        let second = commit_all(dir.path(), "three files")?;
        check_cached(&repo, &base, &second, &bounded)?;
        assert!(bounded.lock().retained_bytes <= two_bytes);
        assert!(bounded.lock().entries.len() <= 2);
        Ok(())
    }

    /// Evidence misses are admitted to the bounded cache as each file is computed rather than
    /// buffered in memory until the whole file pass ends.
    #[test]
    fn evidence_cache_admits_each_file_as_it_is_computed() -> eyre::Result<()> {
        let dir = testing::committed(&[
            ("a.rs", "fn a() -> u32 { 1 }\n"),
            ("b.rs", "fn b() -> u32 { 1 }\n"),
        ])?;
        let base = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        std::fs::write(dir.path().join("a.rs"), "fn a() -> u32 { 2 }\n")?;
        std::fs::write(dir.path().join("b.rs"), "fn b() -> u32 { 2 }\n")?;
        let head = commit_all(dir.path(), "edit both")?;
        let missing_blob = testing::git(dir.path(), &["rev-parse", "HEAD:b.rs"])?;
        let loose = dir
            .path()
            .join(".git/objects")
            .join(&missing_blob[..2])
            .join(&missing_blob[2..]);
        std::fs::remove_file(&loose)?;

        let repo = Repo::discover(dir.path())?;
        let cache = SharedEvidenceCache::default();
        assert!(analyze_with_cache(&repo, &base, &head, Alignment::Code, Some(&cache)).is_err());
        assert_eq!(
            cache.lock().entries.len(),
            1,
            "a.rs must be admitted before b.rs fails"
        );
        Ok(())
    }
    /// Only an unchanged line of code that occurs once in each version separates regions: a
    /// repeated one, such as Ruby's `end`, marks no place.
    #[test]
    fn a_unique_line_of_code_separates_regions() {
        let regions = |separator: &str| {
            let old = formatdoc! {"
                first
                {separator}
                second
                end
            "};
            let new = formatdoc! {"
                first changed
                {separator}
                second changed
                end
            "};
            let file = chunks(
                None,
                Alignment::Code,
                Some(TextSide::unkeyed(&old)),
                Some(TextSide::unkeyed(&new)),
                None,
            );
            file.chunks
                .iter()
                .map(|chunk| chunk.region)
                .collect::<Vec<_>>()
        };
        assert_eq!(regions("middle"), [0, 1]);
        assert_eq!(regions("end"), [0, 0]);
        assert_eq!(regions("});"), [0, 0]);
    }

    /// The one chunk a byte-exact alignment cuts between `old` and `new`, with its proof, and
    /// its edit script, checked to cover both texts in order, byte for byte, with layout and
    /// whitespace changes only between whitespace.
    fn script(
        language: Option<Language>,
        old: &str,
        new: &str,
    ) -> (FileChunk, Vec<(EditKind, String, String)>) {
        let (file_chunk, steps) = steps(language, old, new);
        for (kind, removed, added) in &steps {
            match kind {
                EditKind::Same => assert_eq!(removed, added),
                EditKind::Layout | EditKind::Whitespace => {
                    assert!(removed.trim().is_empty() && added.trim().is_empty());
                }
                // A rewrap holds a comment's margin; the tests state its steps exactly.
                EditKind::Changed | EditKind::Rewrap => {}
            }
        }
        (file_chunk, steps)
    }

    /// The one chunk a byte-exact alignment cuts between `old` and `new`, with its proof, and
    /// its edit script, checked to cover both texts in order, byte for byte; tokens compared
    /// alike are layout, which the tests state exactly.
    fn steps(
        language: Option<Language>,
        old: &str,
        new: &str,
    ) -> (FileChunk, Vec<(EditKind, String, String)>) {
        let file = chunks(
            language,
            Alignment::Bytes,
            Some(TextSide::unkeyed(old)),
            Some(TextSide::unkeyed(new)),
            None,
        );
        assert_eq!(file.chunks.len(), 1, "one chunk");
        let file_chunk = file.chunks.into_iter().next().unwrap();
        let chunk = &file_chunk.chunk;
        let (mut removed_at, mut added_at) = (0, 0);
        let mut steps = Vec::new();
        for edit in &chunk.edits {
            assert_eq!(
                (edit.removed.start, edit.added.start),
                (removed_at, added_at)
            );
            let removed = &chunk.removed[edit.removed.clone()];
            let added = &chunk.added[edit.added.clone()];
            steps.push((edit.kind, removed.to_owned(), added.to_owned()));
            (removed_at, added_at) = (edit.removed.end, edit.added.end);
        }
        assert_eq!(
            (removed_at, added_at),
            (chunk.removed.len(), chunk.added.len())
        );
        (file_chunk, steps)
    }

    /// The changes of an edit script, as removed and added text.
    fn changes(steps: &[(EditKind, String, String)]) -> Vec<(&str, &str)> {
        steps
            .iter()
            .filter(|(kind, _, _)| *kind == EditKind::Changed)
            .map(|(_, removed, added)| (removed.as_str(), added.as_str()))
            .collect()
    }

    /// Code wrapped in a call and rewrapped by rustfmt changes only its tokens: the line broken
    /// anew and the fields re-indented are layout.
    #[test]
    fn a_rewrapped_call_changes_only_its_tokens() {
        let old = indoc! {"
            fn reasoning(id: &str) -> ThreadItem {
                ThreadItem::Reasoning(Box::new(ReasoningThreadItem {
                    content: Some(Vec::new()),
                    id: id.to_owned(),
                }))
            }
        "};
        let new = indoc! {"
            fn reasoning(id: &str) -> ThreadItem {
                item(ThreadItemVariant::Reasoning(Box::new(
                    ReasoningThreadItem {
                        content: Some(Vec::new()),
                        id: id.to_owned(),
                    },
                )))
            }
        "};
        let (FileChunk { chunk, .. }, steps) = script(Some(Language::Rust), old, new);
        // The comma and one of the three closing parentheses are inserted as one run, broken
        // inside the brackets, where a line break means nothing.
        assert_eq!(
            changes(&steps),
            [
                ("ThreadItem", "item(ThreadItemVariant"),
                ("", ","),
                ("", ")")
            ]
        );
        assert!(
            steps
                .iter()
                .all(|(kind, _, _)| *kind != EditKind::Whitespace),
            "{steps:?}"
        );
        let words: Vec<&str> = chunk
            .added_highlights()
            .into_iter()
            .map(|range| &chunk.added[range])
            .collect();
        assert_eq!(words, ["item(ThreadItemVariant", ",", ")"]);
        assert!(steps.iter().any(|(kind, _, _)| *kind == EditKind::Layout));
    }

    /// Aligned by code, the same wrap is three chunks: the call opened, the fields re-indented,
    /// which the proof shows are only reformatted, and the call closed.
    #[test]
    fn a_wrap_cuts_its_reindented_lines_apart() {
        let old = indoc! {"
            fn reasoning(id: &str) -> ThreadItem {
                ThreadItem::Reasoning(Box::new(ReasoningThreadItem {
                    content: Some(Vec::new()),
                    id: id.to_owned(),
                }))
            }
        "};
        let new = indoc! {"
            fn reasoning(id: &str) -> ThreadItem {
                item(ThreadItemVariant::Reasoning(Box::new(
                    ReasoningThreadItem {
                        content: Some(Vec::new()),
                        id: id.to_owned(),
                    },
                )))
            }
        "};
        let file = chunks(
            Some(Language::Rust),
            Alignment::Code,
            Some(TextSide::unkeyed(old)),
            Some(TextSide::unkeyed(new)),
            None,
        );
        let cut: Vec<(&str, &str, bool)> = file
            .chunks
            .iter()
            .map(|chunk| {
                (
                    chunk.chunk.removed.as_str(),
                    chunk.chunk.added.as_str(),
                    chunk.proof == Proof::Formatting,
                )
            })
            .collect();
        let (old_lines, new_lines): (Vec<&str>, Vec<&str>) = (
            old.split_inclusive('\n').collect(),
            new.split_inclusive('\n').collect(),
        );
        let (old_at, new_at) = (
            |lines: Range<usize>| old_lines[lines].concat(),
            |lines: Range<usize>| new_lines[lines].concat(),
        );
        let expected = [
            (old_at(1..2), new_at(1..3), false),
            (old_at(2..4), new_at(3..5), true),
            (old_at(4..5), new_at(5..7), false),
        ];
        assert_eq!(
            cut,
            expected
                .iter()
                .map(|(old, new, proven)| (old.as_str(), new.as_str(), *proven))
                .collect::<Vec<_>>()
        );
    }

    /// Where whitespace carries meaning, or the proof cannot tell, a whitespace change is a change:
    /// Python's indentation, touching tokens a Rust macro sees, also beside a deleted token, a
    /// line ending, and any change in a language the proof does not support.
    #[test]
    fn significant_whitespace_is_a_change() {
        let whitespace_changed = |language: Option<Language>, old: &str, new: &str| {
            let (_, steps) = script(language, old, new);
            assert!(
                steps
                    .iter()
                    .any(|(kind, _, _)| *kind == EditKind::Whitespace),
                "{steps:?}"
            );
            assert!(
                steps.iter().all(|(kind, _, _)| *kind != EditKind::Layout),
                "{steps:?}"
            );
        };
        whitespace_changed(
            Some(Language::Python),
            indoc! {"
                def f():
                    return 1
            "},
            indoc! {"
                def f():
                        return 1
            "},
        );
        whitespace_changed(
            Some(Language::Rust),
            indoc! {"
                tokens!(+
                -);
            "},
            "tokens!(+-);\n",
        );
        // A deleted `*` would show touching the `-`, which it did not.
        whitespace_changed(
            Some(Language::Rust),
            indoc! {"
                tokens!(+*
                -);
            "},
            "tokens!(+-);\n",
        );
        whitespace_changed(Some(Language::Rust), "fn f() {}\n", "fn f() {}\r\n");
        whitespace_changed(
            None,
            indoc! {"
                call(a,
                  b)
            "},
            "call(a, b)\n",
        );
    }

    /// A line inserted or deleted whole is one change, from its indentation through its line
    /// break, and changes no whitespace of the code around it: a comment above an edited line, a
    /// statement deleted above an edited one, a Python statement beside its neighbors. A
    /// Python statement that indents the next one changes its whitespace.
    #[test]
    fn a_line_inserted_or_deleted_whole_is_one_change() {
        let changes = |language: Language, old: &str, new: &str| -> Vec<(String, String)> {
            let (_, steps) = script(Some(language), old, new);
            assert!(
                steps
                    .iter()
                    .all(|(kind, _, _)| *kind != EditKind::Whitespace),
                "{steps:?}"
            );
            steps
                .into_iter()
                .filter(|(kind, _, _)| *kind == EditKind::Changed)
                .map(|(_, old, new)| (old, new))
                .collect()
        };
        let pair = |old: &str, new: &str| (old.to_owned(), new.to_owned());
        assert_eq!(
            changes(
                Language::Rust,
                indoc! {"
                    fn f(ceiling: u64) {
                        if ceiling == 0 {
                            return;
                        }
                    }
                "},
                indoc! {"
                    fn f(ceiling: u64) {
                        // Nothing to spread.
                        if ceiling <= 1 {
                            return;
                        }
                    }
                "},
            ),
            [
                pair("", "    // Nothing to spread.\n"),
                pair("== 0", "<= 1")
            ]
        );
        assert_eq!(
            changes(
                Language::Rust,
                indoc! {"
                    fn f() {
                        a(1);
                        obsolete();
                        b(2);
                    }
                "},
                indoc! {"
                    fn f() {
                        a(1);
                        b(20);
                    }
                "},
            ),
            [pair("    obsolete();\n", ""), pair("2", "20")]
        );
        let before = indoc! {"
            def f():
                prepare()
                send()
        "};
        assert_eq!(
            changes(
                Language::Python,
                before,
                indoc! {"
                    def f():
                        prepare()
                        check()
                        send()
                "},
            ),
            [pair("", "    check()\n")]
        );
        let (_, steps) = script(
            Some(Language::Python),
            before,
            indoc! {"
                def f():
                    prepare()
                    if ready:
                        send()
            "},
        );
        assert!(
            steps
                .iter()
                .any(|(kind, _, _)| *kind == EditKind::Whitespace)
        );
    }

    /// A Python call renamed and dedented out of its block shows both: its indentation is a
    /// whitespace change of its own, never folded into the rename.
    #[test]
    fn a_dedent_beside_a_rename_stays_a_whitespace_change() {
        let (_, steps) = script(
            Some(Language::Python),
            indoc! {"
                if ready:
                    prepare()
                    send(payload)
            "},
            indoc! {"
                if ready:
                    prepare()
                deliver(payload)
            "},
        );
        assert_eq!(changes(&steps), [("send", "deliver")]);
        assert!(
            steps
                .iter()
                .any(|(kind, removed, added)| *kind == EditKind::Whitespace
                    && removed.ends_with("    ")
                    && !added.ends_with(' ')),
            "{steps:?}"
        );
    }

    /// A line ending that changes inside a chunk is never layout, even where the proof counts
    /// line breaks alike.
    #[test]
    fn a_changed_line_ending_inside_a_chunk_shows() {
        let crlf = |text: &str| text.replace('\n', "\r\n");
        let old = crlf(indoc! {"
            fn f() {
                let a = 1;
            }
        "});
        // The first line's ending turns LF, and the next line's number changes.
        let rest = crlf(indoc! {"
                let a = 2;
            }
        "});
        let new = ["fn f() {\n", &rest].concat();
        let (_, steps) = script(Some(Language::Rust), &old, &new);
        assert!(
            steps
                .iter()
                .any(|(kind, removed, _)| *kind == EditKind::Whitespace && removed.contains('\r')),
            "{steps:?}"
        );
        assert!(
            steps.iter().all(|(kind, _, _)| *kind != EditKind::Layout),
            "{steps:?}"
        );
    }

    /// A byte no token holds is changed text, never whitespace, even in a gap that breaks a
    /// line: a byte order mark the parser skips, removed beside a rename.
    #[test]
    fn a_byte_no_token_holds_is_a_change() {
        let old = formatdoc! {"
            {bom}
            fn foo() {{}}
        ", bom = '\u{feff}'};
        let (_, steps) = script(Some(Language::Rust), &old, "\nfn bar() {}\n");
        assert_eq!(
            changes(&steps),
            [
                (old.trim_end_matches("fn foo() {}\n"), "\n"),
                ("foo", "bar")
            ]
        );
    }

    /// The steps of an edit script that put one gap for another without a change: layout and
    /// rewraps.
    fn exempt(steps: &[(EditKind, String, String)]) -> Vec<(EditKind, &str, &str)> {
        steps
            .iter()
            .filter(|(kind, _, _)| matches!(kind, EditKind::Layout | EditKind::Rewrap))
            .map(|(kind, removed, added)| (*kind, removed.as_str(), added.as_str()))
            .collect()
    }

    /// A doc comment rewrapped with one word changed compares word by word: the words that only
    /// moved across a line break are kept, each line break put for a space and each space put
    /// for one is a rewrap, and the changed words alone are a change.
    /// Its proof stays unproven, and a rewrap alone stays one.
    #[test]
    fn a_rewrapped_comment_changes_only_its_words() {
        let old = indoc! {"
            /// A token bucket that allows bursts of up to `capacity` requests and refills at `rate`
            /// tokens per second, so a client that stays under its rate is never throttled, while
            /// one that sends a burst after a quiet period gets as many requests through as it had.
            pub struct Limiter;
        "};
        let new = indoc! {"
            /// A token bucket that allows bursts of up to `capacity`
            /// requests and refills at `rate` tokens per second, so a
            /// client that stays under its rate is never throttled,
            /// while one that sends a burst after an idle period gets
            /// as many requests through as it had.
            pub struct Limiter;
        "};
        let rewraps = [
            (EditKind::Rewrap, " ", "\n/// "),
            (EditKind::Rewrap, "\n/// ", " "),
            (EditKind::Rewrap, " ", "\n/// "),
            (EditKind::Rewrap, " ", "\n/// "),
            (EditKind::Rewrap, "\n/// ", " "),
            (EditKind::Rewrap, " ", "\n/// "),
        ];
        let (chunk, steps) = script(Some(Language::Rust), old, new);
        assert_eq!(changes(&steps), [("a quiet", "an idle")]);
        assert_eq!(exempt(&steps), rewraps);
        assert!(
            steps
                .iter()
                .all(|(kind, _, _)| *kind != EditKind::Whitespace),
            "{steps:?}"
        );
        assert_eq!(chunk.proof, Proof::Unproven);

        let new = new.replace("an idle", "a quiet");
        let (chunk, steps) = script(Some(Language::Rust), old, &new);
        assert_eq!(changes(&steps), []);
        assert_eq!(exempt(&steps), rewraps);
        assert_eq!(chunk.proof, Proof::Rewrap);
    }

    /// A Markdown paragraph rewrapped with words changed where a line broke compares word by
    /// word: a soft break put for a space, or a space for one, is layout, even right before the
    /// changed words, and an inline construct is one word, so a line break moved inside a code
    /// span changes it.
    #[test]
    fn a_rewrapped_paragraph_changes_only_its_words() {
        let (_, steps) = script(
            Some(Language::Markdown),
            indoc! {"
                It stores the log in a single SQLite file, so a
                harbor office can back it up by copying one file.
            "},
            indoc! {"
                It stores the log in a single
                SQLite file, so a harbormaster can back it up by copying
                one file.
            "},
        );
        assert_eq!(changes(&steps), [("harbor office", "harbormaster")]);
        assert_eq!(
            exempt(&steps),
            [
                (EditKind::Layout, " ", "\n"),
                (EditKind::Layout, "\n", " "),
                (EditKind::Layout, " ", "\n"),
            ]
        );
        assert!(
            steps
                .iter()
                .all(|(kind, _, _)| *kind != EditKind::Whitespace),
            "{steps:?}"
        );

        let (_, steps) = script(
            Some(Language::Markdown),
            indoc! {"
                The bucket holds `max requests` at most, and refills
                every second.
            "},
            indoc! {"
                The bucket holds `max
                requests` at most, and refills every second.
            "},
        );
        assert_eq!(
            changes(&steps),
            [(
                "`max requests`",
                indoc! {"
                    `max
                    requests`"}
            )]
        );
        assert_eq!(exempt(&steps), [(EditKind::Layout, "\n", " ")]);
    }

    /// Each chunk's proof, and the whole file's.
    fn proofs(language: Language, old: &str, new: &str) -> (Vec<bool>, bool) {
        let file = chunks(
            Some(language),
            Alignment::Code,
            Some(TextSide::unkeyed(old)),
            Some(TextSide::unkeyed(new)),
            None,
        );
        let proven = file
            .chunks
            .iter()
            .map(|chunk| chunk.proof == Proof::Formatting)
            .collect();
        (proven, file.formatting_only)
    }

    /// Each chunk's token hint: whether only whitespace differs, which makes it a candidate.
    fn hints(language: Language, old: &str, new: &str) -> Vec<bool> {
        chunks(
            Some(language),
            Alignment::Code,
            Some(TextSide::unkeyed(old)),
            Some(TextSide::unkeyed(new)),
            None,
        )
        .chunks
        .iter()
        .map(|file_chunk| file_chunk.chunk.whitespace_only)
        .collect()
    }

    /// A brace reflow is proven on its own, beside a real change elsewhere in the file.
    #[test]
    fn a_rust_brace_reflow_is_proven_beside_a_real_change() {
        let old = indoc! {"
            fn f(xs: &[u32]) -> u32 {
                for x in xs { g(*x); }
                let a = 1;
                let b = 2;
                a + b
            }
        "};
        let new = indoc! {"
            fn f(xs: &[u32]) -> u32 {
                for x in xs {
                    g(*x);
                }
                let a = 1;
                let b = 3;
                a + b
            }
        "};
        assert_eq!(proofs(Language::Rust, old, new), (vec![true, false], false));
    }

    /// A list broken with an added trailing comma is proven on its own, beside a real change
    /// elsewhere in the file, although its tokens differ by the comma.
    #[test]
    fn a_trailing_comma_reflow_is_proven_beside_a_real_change() {
        let old = indoc! {"
            fn f() -> u32 {
                let total = combine(first_value, second_value, third_value);
                let a = 1;
                let b = 2;
                total + a + b
            }
        "};
        let new = indoc! {"
            fn f() -> u32 {
                let total = combine(
                    first_value,
                    second_value,
                    third_value,
                );
                let a = 1;
                let b = 3;
                total + a + b
            }
        "};
        assert_eq!(hints(Language::Rust, old, new), [false, false]);
        assert_eq!(proofs(Language::Rust, old, new), (vec![true, false], false));
    }

    /// Prettier's and black's quotes and semicolons are proven on their own, beside a real change
    /// elsewhere in the file: the chunk's tokens compare as the proof compares them.
    #[test]
    fn formatter_quotes_and_semicolons_are_proven_beside_a_real_change() {
        let old = indoc! {"
            import { total } from './cart'
            const label = 'Total'

            export const limit = 5000
        "};
        let new = indoc! {r#"
            import { total } from "./cart";
            const label = "Total";

            export const limit = 6000;
        "#};
        assert_eq!(hints(Language::TypeScript, old, new), [false, false]);
        assert_eq!(
            proofs(Language::TypeScript, old, new),
            (vec![true, false], false)
        );
        let old = indoc! {"
            headers = {'Accept': 'text/html'}

            limit = 30
        "};
        let new = indoc! {r#"
            headers = {"Accept": "text/html"}

            limit = 15
        "#};
        assert_eq!(
            proofs(Language::Python, old, new),
            (vec![true, false], false)
        );
    }

    /// In a hunk with a real edit, a string whose quotes changed and a semicolon automatic
    /// semicolon insertion supplies on the other side are layout, and the edit alone a change.
    #[test]
    fn quotes_and_semicolons_beside_an_edit_are_layout() {
        let (chunk, steps) = steps(
            Some(Language::TypeScript),
            "export const kind = f('percent', 5000)\n",
            indoc! {r#"
                export const kind = f("percent", 6000);
            "#},
        );
        assert_eq!(chunk.proof, Proof::Unproven);
        assert_eq!(
            steps
                .iter()
                .map(|(kind, removed, added)| (*kind, removed.as_str(), added.as_str()))
                .collect::<Vec<_>>(),
            [
                (
                    EditKind::Same,
                    "export const kind = f(",
                    "export const kind = f("
                ),
                (EditKind::Layout, "'percent'", r#""percent""#),
                (EditKind::Same, ", ", ", "),
                (EditKind::Changed, "5000", "6000"),
                (EditKind::Same, ")", ")"),
                (EditKind::Layout, "", ";"),
                (EditKind::Same, "\n", "\n"),
            ]
        );
    }

    /// A semicolon stays a change where automatic semicolon insertion is not proven to supply it
    /// on the other side: where the next line goes on with the statement, and after a single
    /// word, which may start a declaration.
    #[test]
    fn unproven_semicolons_beside_an_edit_are_changes() {
        let (_, steps) = script(
            Some(Language::JavaScript),
            indoc! {"
                let n = 12
                /2/g
            "},
            indoc! {"
                let n = 13;
                /2/g
            "},
        );
        assert_eq!(changes(&steps), [("12", "13;")]);

        let (_, steps) = script(
            Some(Language::JavaScript),
            indoc! {"
                var let = 0, x = 0; { let
                 x = 1; } console.log(x)
            "},
            indoc! {"
                var let = 0, x = 0; { let;
                 x = 2; } console.log(x)
            "},
        );
        assert_eq!(changes(&steps), [("", ";"), ("1", "2")]);
    }

    /// Where one side's parse fails, both sides compare by text: a string whose text is the same
    /// on both is unchanged, though the side that parses records it by its value.
    #[test]
    fn a_side_that_fails_to_parse_compares_both_by_text() {
        let (_, steps) = script(
            Some(Language::TypeScript),
            "x = ['a', 1]\n",
            "x = ['a', 1\n",
        );
        assert_eq!(changes(&steps), [("]", "")]);
    }

    /// Lines inserted after a blank line the other side lacks are one change, the blank line
    /// included, so the line before them keeps its own line break.
    #[test]
    fn lines_inserted_after_a_new_blank_line_are_one_change() {
        let (_, steps) = script(
            Some(Language::Rust),
            "use a::b;\n",
            indoc! {"
                use a::{b, c};

                fn f() {}
            "},
        );
        assert_eq!(
            changes(&steps),
            [("", "{"), ("", ", c}"), ("", "\nfn f() {}\n")]
        );
    }

    /// A trailing comma removed beside an attribute added in another hunk, which sees the comma,
    /// is no reformat. The kept tokens of the comma's hunk are equal on both sides, since the old
    /// file's comma is unobserved and left out, so the splice proof decides: the new file with
    /// the comma put back keeps it under the attribute, which the new file's canonical form does
    /// not have. With a comment added instead of the attribute, the same hunk is proven.
    #[test]
    fn a_trailing_comma_under_an_added_attribute_is_not_proven() {
        let old = indoc! {"
            fn f() {
                let a = 1;
                g(
                    first_value,
                    second_value,
                );
                let b = 2;
            }
        "};
        let new = |added: &str| {
            formatdoc! {"
                {added}
                fn f() {{
                    let a = 1;
                    g(first_value, second_value);
                    let b = 2;
                }}
            "}
        };
        assert_eq!(
            proofs(Language::Rust, old, &new("#[observe]")),
            (vec![false, false], false)
        );
        assert_eq!(
            proofs(Language::Rust, old, &new("// Note.")),
            (vec![false, true], false)
        );
    }

    /// The comma hunk of a list whose last element is a raw string spanning lines compares only
    /// the string's line inside the hunk, so an edit to the string's first line, in a hunk of its
    /// own, leaves the comma hunk to the splice proof, which proves it.
    #[test]
    fn a_trailing_comma_after_an_edited_string_is_proven() {
        let old = indoc! {r#"
            fn f() {
                g(
                    first_value,
                    r"alpha
                    middle
                    omega"
                );
            }
        "#};
        let new = indoc! {r#"
            fn f() {
                g(
                    first_value,
                    r"beta
                    middle
                    omega",
                );
            }
        "#};
        assert_eq!(hints(Language::Rust, old, new), [false, false]);
        assert_eq!(proofs(Language::Rust, old, new), (vec![false, true], false));
    }

    /// A file with one reformatted chunk and one real one proves only the first.
    #[test]
    fn only_the_reformatted_chunk_of_a_mixed_file_is_proven() {
        let old = indoc! {"
            export function f(a: number, b: number) { return g(a, b); }

            export const limit = 100;
        "};
        let new = indoc! {"
            export function f(a: number, b: number) {
              return g(a, b);
            }

            export const limit = 300;
        "};
        assert_eq!(
            proofs(Language::TypeScript, old, new),
            (vec![true, false], false)
        );
    }

    /// Re-indenting a Python statement out of its block keeps its tokens but changes the
    /// program, so it is never proven.
    #[test]
    fn a_python_statement_moved_out_of_a_block_is_not_proven() {
        let old = indoc! {"
            def f(x):
                if x:
                    a()
                    b()
                c = 0
                return 1
        "};
        let new = indoc! {"
            def f(x):
                if x:
                    a()
                b()
                c = 0
                return 2
        "};
        assert_eq!(
            hints(Language::Python, old, new),
            [true, false],
            "a candidate"
        );
        assert_eq!(
            proofs(Language::Python, old, new),
            (vec![false, false], false)
        );
    }

    /// Any parse error among the four trees leaves a chunk unproven: here a hybrid that does
    /// not parse, though both files do.
    #[test]
    fn a_hybrid_that_does_not_parse_is_not_proven() {
        let old = indoc! {"
            fn f() {
                a();
                b();
            }
        "};
        let new = indoc! {"
            fn f() {
                a(
                b());
            }
        "};
        let parsed = syntax::parse(Language::Rust, old).zip(syntax::parse(Language::Rust, new));
        let (old_side, new_side) = (Side::new(old), Side::new(new));
        // Only the first line taken as the chunk: applied alone, its open call never closes.
        let hunk = text::Hunk {
            before: 1..2,
            after: 1..2,
        };
        let forward = indoc! {"
            fn f() {
                a(
                b();
            }
        "};
        assert!(
            syntax::parse(Language::Rust, forward)
                .and_then(|parsed| parsed.canonical)
                .is_none()
        );
        let mut budget = usize::MAX;
        assert!(!chunk_is_formatting_only(
            Some(Language::Rust),
            &old_side,
            &new_side,
            parsed.as_ref().map(|(old, new)| (old, new)),
            &hunk,
            &mut budget,
        ));
    }

    /// The three canonical-form gaps a mixed file exposed: each chunk keeps its tokens beside
    /// a real change elsewhere, and none is a reformat.
    #[test]
    fn significant_whitespace_chunks_are_not_proven_beside_real_changes() {
        let cases = [
            (
                Language::Python,
                indoc! {r"
                    if ready:
                        a()
                        # \
                        b()

                    limit = 1
                "},
                indoc! {r"
                    if ready:
                        a()
                        # \
                          b()

                    limit = 2
                "},
            ),
            (
                Language::JavaScript,
                indoc! {r#"
                    function f() {
                      throw new Error("denied");
                    }
                    const a = 1;
                    const b = 2;
                "#},
                indoc! {r#"
                    function f() {
                      throw
                      new Error("denied");
                    }
                    const a = 1;
                    const b = 3;
                "#},
            ),
            (
                Language::Rust,
                indoc! {"
                    const FLAG: bool = first_spacing!(++);

                    const LIMIT: u32 = 1;
                "},
                indoc! {"
                    const FLAG: bool = first_spacing!(+ +);

                    const LIMIT: u32 = 2;
                "},
            ),
        ];
        for (language, old, new) in cases {
            assert_eq!(
                hints(language, old, new),
                [true, false],
                "{language:?} candidate"
            );
            assert_eq!(
                proofs(language, old, new),
                (vec![false, false], false),
                "{language:?}"
            );
        }
    }

    /// A candidate past the budget stays unproven and spends nothing.
    #[test]
    fn candidates_past_the_budget_stay_unproven() {
        let old = indoc! {"
            fn f() {
                for x in xs { g(x); }
                let z = 0;
                let a = 1;
            }
        "};
        let new = indoc! {"
            fn f() {
                for x in xs {
                    g(x);
                }
                let z = 0;
                let a = 2;
            }
        "};
        let parsed = syntax::parse(Language::Rust, old).zip(syntax::parse(Language::Rust, new));
        let (old_side, new_side) = (Side::new(old), Side::new(new));
        let hunk = text::diff_lines(&old_side.lines, &new_side.lines)
            .into_iter()
            .next()
            .unwrap();
        let prove = |budget: &mut usize| {
            chunk_is_formatting_only(
                Some(Language::Rust),
                &old_side,
                &new_side,
                parsed.as_ref().map(|(old, new)| (old, new)),
                &hunk,
                budget,
            )
        };
        let cost = old.len() + new.len();
        let mut short = cost - 1;
        assert!(!prove(&mut short));
        assert_eq!(short, cost - 1, "an unproven candidate spends nothing");
        let mut enough = cost;
        assert!(prove(&mut enough));
        assert_eq!(enough, 0);
    }

    /// A chunk whose tokens are all the same changes no comment, so once the strict proof's
    /// budget runs out it stays unproven rather than proven a rewrap; a rewrapped comment beside
    /// it still is one.
    #[test]
    fn only_a_changed_comment_is_a_rewrap() {
        let old = indoc! {"
            fn f() {
                for x in xs { g(x); }
                let z = 0;
                // Waits twice as long as the
                // last one.
                let a = 1;
            }
        "};
        let new = indoc! {"
            fn f() {
                for x in xs {
                    g(x);
                }
                let z = 0;
                // Waits twice as long as the last one.
                let a = 1;
            }
        "};
        let parsed = syntax::parse(Language::Rust, old).zip(syntax::parse(Language::Rust, new));
        let (old_side, new_side) = (Side::new(old), Side::new(new));
        let context = FileParse {
            language: Some(Language::Rust),
            formatting_only: false,
            old: &old_side,
            new: &new_side,
            parsed: parsed.as_ref().map(|(old, new)| (old, new)),
            prose: OnceCell::new(),
        };
        let proofs: Vec<Proof> = text::diff_lines(&old_side.lines, &new_side.lines)
            .iter()
            .map(|hunk| {
                let mut budgets = Budgets {
                    formatting: 0,
                    rewrap: usize::MAX,
                };
                let (removed, added) = (old_side.join(&hunk.before), new_side.join(&hunk.after));
                prove_chunk(&context, hunk, &removed, &added, &mut budgets).proof
            })
            .collect();
        assert_eq!(proofs, [Proof::Unproven, Proof::Rewrap]);
    }

    /// CRLF line endings and a last line without a terminator: the reflow at the end of the
    /// file is proven, the real change is not, and the splices keep every byte.
    #[test]
    fn a_reflow_at_a_crlf_end_of_file_is_proven() {
        let old = indoc! {"
            fn a() -> u32 {\r
                1\r
            }\r
            \r
            fn b() { c(1, 2) }"};
        let new = indoc! {"
            fn a() -> u32 {\r
                2\r
            }\r
            \r
            fn b() {\r
                c(1, 2)\r
            }"};
        assert_eq!(proofs(Language::Rust, old, new), (vec![false, true], false));
    }

    /// A parse error in the new file leaves even a pure reflow elsewhere unproven.
    #[test]
    fn a_file_with_a_parse_error_proves_nothing() {
        let old = indoc! {"
            fn f() {
                for x in xs { g(x); }
                let a = 1;
                let b = 2;
            }
        "};
        let new = indoc! {"
            fn f() {
                for x in xs {
                    g(x);
                }
                let a = 1;
                let b = ;
            }
        "};
        assert_eq!(
            proofs(Language::Rust, old, new),
            (vec![false, false], false)
        );
    }

    /// Splitting `return x` over two lines lets automatic semicolon insertion end the return,
    /// so the grammar sees a different program.
    #[test]
    fn a_javascript_return_split_from_its_value_is_not_proven() {
        let old = indoc! {"
            function f(x) {
              return x;
            }
            const a = 1;
            const b = 2;
        "};
        let new = indoc! {"
            function f(x) {
              return
              x;
            }
            const a = 1;
            const b = 3;
        "};
        assert_eq!(
            hints(Language::JavaScript, old, new),
            [true, false],
            "a candidate"
        );
        assert_eq!(
            proofs(Language::JavaScript, old, new),
            (vec![false, false], false)
        );
    }

    /// A chunk inside a string that another chunk opens is a reformat in the old file but not
    /// in the new one, so the backward hybrid rejects it.
    #[test]
    fn a_chunk_inside_a_string_another_chunk_opens_is_not_proven() {
        let old = indoc! {"
            fn f() {
                let a = 1;
                let x = 0;
                let b = foo(2);
                let y = 0;
                let c = 3;
            }
        "};
        let new = indoc! {r#"
            fn f() {
                let a = "
                let x = 0;
                let b = foo( 2 );
                let y = 0;
                ";
            }
        "#};
        let (proven, formatting_only) = proofs(Language::Rust, old, new);
        assert!(!formatting_only);
        assert!(proven.iter().all(|&proven| !proven), "{proven:?}");
        // Even taken as a whitespace-only candidate, the proof refuses it.
        let (old_side, new_side) = (Side::new(old), Side::new(new));
        let hunk = text::diff_lines(&old_side.lines, &new_side.lines)
            .into_iter()
            .find(|hunk| hunk.before == (3..4))
            .unwrap();
        let parsed = syntax::parse(Language::Rust, old).zip(syntax::parse(Language::Rust, new));
        let mut budget = usize::MAX;
        assert!(!chunk_is_formatting_only(
            Some(Language::Rust),
            &old_side,
            &new_side,
            parsed.as_ref().map(|(old, new)| (old, new)),
            &hunk,
            &mut budget,
        ));
    }

    /// Once a file does not fit what is left of the move scripts' parse budget, no other file
    /// is read or parsed, though it would fit.
    #[test]
    fn a_file_past_the_move_script_budget_ends_the_parsing() -> eyre::Result<()> {
        let large = "fn large() {}\n".repeat(8);
        let dir = testing::committed(&[("large.rs", &large), ("small.rs", "fn small() {}\n")])?;
        let oid = |path: &str| {
            let oid = testing::git(dir.path(), &["rev-parse", &format!("HEAD:{path}")])?;
            Ok::<_, eyre::Report>(ObjectId::parse(&oid)?)
        };
        let repo = Repo::discover(dir.path())?;
        let mut blobs = LazyBlobs::new(&repo);
        let mut sources = MoveSources {
            blobs: &mut blobs,
            parses: None,
            cancelled: &|| false,
            texts: std::collections::HashMap::new(),
            parsed: std::collections::HashMap::new(),
            chunk_lines: std::collections::HashMap::new(),
            budget: large.len() - 1,
        };
        assert!(sources.parsed(&oid("large.rs")?, Language::Rust)?.is_none());
        assert_eq!(sources.budget, 0);
        assert!(sources.parsed(&oid("small.rs")?, Language::Rust)?.is_none());
        Ok(())
    }

    /// The same blob OID parsed under two different languages never collides in the parse cache.
    #[test]
    fn parse_cache_keys_language_not_just_blob_oid() -> eyre::Result<()> {
        let source = indoc! {"
            // comment forbidden in JSON, valid in JS
            const x = 1;
        "};
        let dir = testing::committed(&[("sample.json", source)])?;
        let oid = ObjectId::parse(&testing::git(
            dir.path(),
            &["rev-parse", "HEAD:sample.json"],
        )?)?;
        let cache = SharedParseCache::default();

        let as_json = fetch_blob(Some(&cache), &oid, Language::Json, source).unwrap();
        let as_js = fetch_blob(Some(&cache), &oid, Language::JavaScript, source).unwrap();
        assert!(as_json.canonical.is_none());
        assert!(as_js.canonical.is_some());
        assert_eq!(cache.lock().entries.len(), 2);
        assert_eq!(cache.lock().hits, 0);

        assert!(
            fetch_blob(Some(&cache), &oid, Language::Json, source)
                .unwrap()
                .canonical
                .is_none()
        );
        assert!(
            fetch_blob(Some(&cache), &oid, Language::JavaScript, source)
                .unwrap()
                .canonical
                .is_some()
        );
        assert_eq!(cache.lock().hits, 2);
        Ok(())
    }

    /// The parse cache charges canonical, token, and gap storage (not just source length), evicts
    /// the least recently used entry, and skips parses that exceed the budget without evicting.
    #[test]
    fn parse_cache_accounts_actual_bytes_evicts_lru_and_skips_oversized() -> eyre::Result<()> {
        let body = |name: &str| {
            formatdoc! {"
                fn {name}(a: u32, b: u32) -> u32 {{
                    let x = a.wrapping_add(b);
                    let y = x.wrapping_mul(3);
                    y ^ 1
                }}
            "}
        };
        let (src_a, src_b, src_c) = (body("alpha_fn"), body("bravo_fn"), body("charl_fn"));
        let dir = testing::committed(&[("a.rs", &src_a), ("b.rs", &src_b), ("c.rs", &src_c)])?;
        let oid = |path: &str| -> eyre::Result<ObjectId> {
            Ok(ObjectId::parse(&testing::git(
                dir.path(),
                &["rev-parse", &format!("HEAD:{path}")],
            )?)?)
        };
        let (oid_a, oid_b, oid_c) = (oid("a.rs")?, oid("b.rs")?, oid("c.rs")?);

        // Verify charged bytes independently of production sizing helpers: canonical + tokens +
        // one gap range per token must all be included (dropping gaps fails this lower bound).
        let probe = SharedParseCache::default();
        let parsed_a = fetch_blob(Some(&probe), &oid_a, Language::Rust, &src_a).unwrap();
        let one_bytes = probe.lock().retained_bytes;
        let canonical_bytes = parsed_a.canonical.as_ref().unwrap().len();
        let token_bytes = parsed_a.tokens.len() * size_of::<Range<usize>>();
        let gap_bytes = parsed_a.tokens.len() * size_of::<Range<usize>>();
        let independent_min =
            size_of::<syntax::ParsedFile>() + canonical_bytes + token_bytes + gap_bytes;
        assert!(
            one_bytes >= independent_min,
            "charged {one_bytes} B must cover canonical ({canonical_bytes}), tokens ({token_bytes}), and gaps ({gap_bytes})"
        );
        assert!(one_bytes > src_a.len());

        // Fit two entries, touch A so B is least recently used, then insert C: B is evicted.
        let two_limit = one_bytes * 2 + 64;
        let cache = SharedParseCache::with_limit(two_limit);
        fetch_blob(Some(&cache), &oid_a, Language::Rust, &src_a);
        fetch_blob(Some(&cache), &oid_b, Language::Rust, &src_b);
        assert_eq!(cache.lock().entries.len(), 2);
        assert!(cache.get(&oid_a, Language::Rust).is_some());
        fetch_blob(Some(&cache), &oid_c, Language::Rust, &src_c);
        assert!(cache.lock().retained_bytes <= two_limit);
        assert!(cache.get(&oid_a, Language::Rust).is_some());
        assert!(cache.get(&oid_c, Language::Rust).is_some());
        assert!(cache.get(&oid_b, Language::Rust).is_none());

        // An oversized entry is not cached and does not evict existing entries.
        let huge_src = "fn pad(x: u32) -> u32 { x + 1 }\n".repeat(40);
        let huge_oid = ObjectId::parse(&"1".repeat(40))?;
        let retained_before = cache.lock().retained_bytes;
        assert!(fetch_blob(Some(&cache), &huge_oid, Language::Rust, &huge_src).is_some());
        assert!(cache.get(&huge_oid, Language::Rust).is_none());
        assert_eq!(cache.lock().retained_bytes, retained_before);
        assert!(cache.get(&oid_a, Language::Rust).is_some());
        assert!(cache.get(&oid_c, Language::Rust).is_some());
        Ok(())
    }

    /// Move proofs keep only the `canonical` buffer (dropping `tokens` and `gaps`) when an
    /// original parse is not admitted to the LRU or no cache is attached, and borrow from the
    /// cached parse when admitted.
    #[test]
    fn unadmitted_move_proof_original_keeps_only_canonical_bytes() -> eyre::Result<()> {
        let src = "fn sample(a: u32, b: u32) -> u32 { a.wrapping_add(b) }\n";
        let oid = ObjectId::parse(&"2".repeat(40))?;

        let uncached =
            fetch_blob(None, &oid, Language::Rust, src).and_then(OriginalCanonical::from_parse);
        let Some(OriginalCanonical::Owned(expected)) = uncached else {
            panic!("uncached move proof original must drop tokens and gaps and own only canonical");
        };

        // A budget smaller than the parse rejects admission and drops tokens and gaps immediately.
        let tight = SharedParseCache::with_limit(src.len());
        let rejected = fetch_blob(Some(&tight), &oid, Language::Rust, src)
            .and_then(OriginalCanonical::from_parse);
        assert!(
            matches!(rejected, Some(OriginalCanonical::Owned(ref bytes)) if bytes == &expected)
        );
        assert!(tight.lock().entries.is_empty());

        // An admitted parse is borrowed zero-copy from the cache.
        let roomy = SharedParseCache::default();
        let admitted = fetch_blob(Some(&roomy), &oid, Language::Rust, src)
            .and_then(OriginalCanonical::from_parse);
        assert!(
            matches!(admitted, Some(OriginalCanonical::Cached(ref parsed)) if parsed.canonical.as_ref() == Some(&expected))
        );
        Ok(())
    }

    /// Warm parse cache hits never bypass per-revision `MOVE_PROOF_BUDGET` or `MOVE_SCRIPT_BUDGET`.
    #[test]
    fn parse_cache_preserves_move_proof_and_script_budgets() -> eyre::Result<()> {
        let source_base = indoc! {"
            fn keep_source() {}

            fn moved_block(alpha: u32, beta: u32) -> u32 {
                let sum = alpha.wrapping_add(beta);
                let prod = sum.wrapping_mul(5);
                let mixed = prod.wrapping_add(alpha);
                mixed ^ 7
            }
        "};
        let target_head = indoc! {"
            fn keep_target() {}

            fn moved_block(alpha: u32, beta: u32) -> u32 {
                let sum = alpha.wrapping_add(beta);
                let prod = sum
                    .wrapping_mul(5);
                let mixed = prod.wrapping_add(alpha);
                mixed ^ 7
            }
        "};
        let dir = testing::committed(&[
            ("source.rs", source_base),
            ("target.rs", "fn keep_target() {}\n"),
        ])?;
        let base = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        std::fs::write(dir.path().join("source.rs"), "fn keep_source() {}\n")?;
        std::fs::write(dir.path().join("target.rs"), target_head)?;
        let head = commit_all(dir.path(), "move with reformat")?;
        let repo = Repo::discover(dir.path())?;

        // Warm the parse cache with both blobs before testing tight per-revision budgets.
        let warm = SharedEvidenceCache::default();
        let analysis = analyze_with_cache(&repo, &base, &head, Alignment::Code, Some(&warm))?;
        let found = analysis
            .moves
            .first()
            .expect("fixture should detect one move");
        assert_eq!(found.kind, MoveKind::Moved);
        let old_oid = &analysis.files[0].old.as_ref().unwrap().oid;
        let new_oid = &analysis.files[1].new.as_ref().unwrap().oid;
        assert!(warm.parses.get(old_oid, Language::Rust).is_some());
        assert!(warm.parses.get(new_oid, Language::Rust).is_some());

        // MoveProof: one byte below exact cost fails and zeroes the budget even on a cache hit;
        // exact cost succeeds and reuses the cached parses.
        let exact_proof_cost = 2 * (source_base.len() + target_head.len());
        let mut blobs = LazyBlobs::new(&repo);
        let mut tight_proof = MoveProof {
            blobs: &mut blobs,
            parses: Some(&warm.parses),
            cancelled: &|| false,
            texts: HashMap::new(),
            budget: exact_proof_cost - 1,
        };
        assert!(!move_is_formatting_only(
            found,
            &analysis.units,
            &analysis.files,
            &mut tight_proof,
        )?);
        assert_eq!(tight_proof.budget, 0);

        let hits_before_exact = warm.parses.lock().hits;
        let mut exact_proof = MoveProof {
            blobs: &mut blobs,
            parses: Some(&warm.parses),
            cancelled: &|| false,
            texts: HashMap::new(),
            budget: exact_proof_cost,
        };
        assert!(move_is_formatting_only(
            found,
            &analysis.units,
            &analysis.files,
            &mut exact_proof,
        )?);
        assert_eq!(exact_proof.budget, 0);
        assert_eq!(warm.parses.lock().hits, hits_before_exact + 2);

        // MoveSources: one byte below blob size must fail and zero budget even on cache hit.
        let mut tight_scripts = MoveSources {
            blobs: &mut blobs,
            parses: Some(&warm.parses),
            cancelled: &|| false,
            texts: HashMap::new(),
            parsed: HashMap::new(),
            chunk_lines: HashMap::new(),
            budget: source_base.len() - 1,
        };
        assert!(tight_scripts.parsed(old_oid, Language::Rust)?.is_none());
        assert_eq!(tight_scripts.budget, 0);
        assert!(tight_scripts.parsed(new_oid, Language::Rust)?.is_none());
        Ok(())
    }

    #[test]
    fn escaping_is_lossless_and_printable() {
        assert_eq!(escape_bytes(b"dir/\x80"), r"dir/\x80");
        assert_eq!(escape_bytes(b"dir/\x81"), r"dir/\x81");
        // A literal backslash cannot be confused with an escaped byte.
        assert_eq!(escape_bytes(b"dir/\\x80"), r"dir/\\x80");
        assert_eq!(escape_bytes("q\"\t\u{e9}".as_bytes()), "q\\\"\\x09\u{e9}");
    }
}
