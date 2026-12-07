//! Computing an [`Analysis`] from a snapshot pair.

use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::OnceLock;

use super::edits::{self, FirstGap, ScriptSide};
use super::{
    ANALYSIS_FORMAT, Alignment, Analysis, Chunk, Copied, Edit, EntrySide, FileChange, FileUnit,
    LineRange, Move, MoveKind, MoveSide, Unit, UnitKind, copies, hex_digest, moves, noise,
};
use crate::error::Error;
use crate::git::{Blob, BlobReader, ChangeStatus, EntryType, RawChange, RawSide, Repo};
use crate::ids::{ObjectId, UnitIndex};
use crate::syntax::{self, Language};
use crate::text::{self, generic_tokens, split_lines};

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

/// Computes an analysis whose chunks `alignment` cuts, reusing file chunks from this history
/// replay when a cache is available.
///
/// # Errors
///
/// Returns the errors of [`analyze`].
pub(crate) fn analyze_with_cache(
    repo: &Repo,
    base: &ObjectId,
    head: &ObjectId,
    alignment: Alignment,
    chunk_cache: Option<&mut FileChunkCache>,
) -> Result<Analysis, Error> {
    let mut changes = repo.diff_tree(base, head)?;
    changes.sort_by(|left, right| display_path(left).cmp(display_path(right)));

    let head_paths: Vec<&str> = changes
        .iter()
        .filter_map(|change| change.new.as_ref().map(|side| side.path.as_str()))
        .collect();
    let base_paths: Vec<&str> = changes
        .iter()
        .filter(|change| change.new.is_none())
        .filter_map(|change| change.old.as_ref().map(|side| side.path.as_str()))
        .collect();
    let mut generated = repo.generated_attributes(head, &head_paths)?;
    generated.extend(repo.generated_attributes(base, &base_paths)?);

    let mut builder = Builder {
        blobs: repo.blob_reader()?,
        files: Vec::with_capacity(changes.len()),
        units: Vec::new(),
        regions: HashMap::new(),
        alignment,
        chunk_cache,
    };
    for change in changes {
        let is_generated = generated
            .get(display_path(&change))
            .copied()
            .unwrap_or(false);
        builder.add_file(change, is_generated)?;
    }
    let Builder {
        files,
        mut units,
        mut blobs,
        regions,
        ..
    } = builder;
    let (mut moves, copies) = moves_and_copies(repo, base, &mut blobs, &files, &units, &regions);
    let mut proof = MoveProof {
        blobs: &mut blobs,
        texts: HashMap::new(),
        budget: MOVE_PROOF_BUDGET,
    };
    for found in &mut moves {
        if found.kind == MoveKind::MovedWithEdits
            && move_is_formatting_only(found, &units, &files, &mut proof)
        {
            found.kind = MoveKind::Moved;
        }
    }
    moves::cover(&mut units, &moves);
    let MoveProof { blobs, texts, .. } = proof;
    let mut sources = MoveSources {
        blobs,
        texts,
        parsed: HashMap::new(),
        chunk_lines: HashMap::new(),
        budget: MOVE_SCRIPT_BUDGET,
    };
    for found in &mut moves {
        if found.kind == MoveKind::MovedWithEdits {
            found.edits = move_edits(found, &units, &files, &mut sources);
        }
    }
    let mut analysis = Analysis {
        format: ANALYSIS_FORMAT,
        base: base.clone(),
        head: head.clone(),
        alignment,
        files,
        units,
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
}

/// Detects the moves among `units` and the copies into them, with the base tree's lines as the
/// evidence against moves and for copies; without them, as when git fails to read the tree,
/// neither shows and the code stays removed and added.
fn moves_and_copies(
    repo: &Repo,
    base: &ObjectId,
    blobs: &mut BlobReader,
    files: &[FileChange],
    units: &[Unit],
    regions: &HashMap<UnitIndex, usize>,
) -> (Vec<Move>, Vec<Copied>) {
    let revision = moves::Revision::of(units, regions);
    match copies::BaseLines::scan(repo, base, blobs, files, units) {
        Ok(base_lines) => {
            let moves = revision.detect(|source, target| {
                !base_lines.survive(source) && !base_lines.survive(target)
            });
            let copies = base_lines.copies(units, &moves, |unit| revision.added_stays(unit));
            (moves, copies)
        }
        Err(err) => {
            tracing::warn!("no moves or copies, as the base tree could not be read: {err}");
            (Vec::new(), Vec::new())
        }
    }
}

fn display_path(change: &RawChange) -> &str {
    change
        .new
        .as_ref()
        .or(change.old.as_ref())
        .map_or("", |side| side.path.as_str())
}

/// The content of one side of an entry, as far as analysis can use it.
enum SideContent<'a> {
    Text(FileText<'a>),
    Opaque(FileUnit),
    Submodule,
    /// A symlink and its target.
    Symlink(String),
}

struct Builder<'a> {
    blobs: BlobReader,
    files: Vec<FileChange>,
    units: Vec<Unit>,
    /// Each chunk unit's region in its file, see [`regions`].
    regions: HashMap<UnitIndex, usize>,
    alignment: Alignment,
    chunk_cache: Option<&'a mut FileChunkCache>,
}

impl Builder<'_> {
    fn read_side<'a>(&mut self, side: &'a RawSide) -> Result<SideContent<'a>, Error> {
        match side.mode.entry_type() {
            EntryType::Submodule => return Ok(SideContent::Submodule),
            EntryType::Symlink => {
                let target = match self.blobs.read(&side.oid)? {
                    Blob::Content(bytes) => escape_bytes(&bytes),
                    Blob::Oversized { size } => format!("({size} bytes)"),
                };
                return Ok(SideContent::Symlink(target));
            }
            EntryType::File | EntryType::Other => {}
        }
        Ok(match self.blobs.read(&side.oid)? {
            Blob::Oversized { .. } => SideContent::Opaque(FileUnit::Oversized),
            Blob::Content(bytes) => {
                let probe = bytes.get(..BINARY_PROBE_BYTES).unwrap_or(&bytes);
                if probe.contains(&0) {
                    SideContent::Opaque(FileUnit::Binary)
                } else {
                    match String::from_utf8(bytes) {
                        Ok(text) => SideContent::Text(FileText {
                            oid: &side.oid,
                            text,
                        }),
                        Err(_) => SideContent::Opaque(FileUnit::NotUtf8),
                    }
                }
            }
        })
    }

    fn add_file(&mut self, change: RawChange, is_generated: bool) -> Result<(), Error> {
        let RawChange { old, new, status } = change;
        let file_index = self.files.len();
        let path = new
            .as_ref()
            .or(old.as_ref())
            .map_or("", |side| side.path.as_str());
        let language = Language::from_path(path);
        let mut file_units: Vec<FileUnit> = Vec::new();
        if matches!(status, ChangeStatus::Renamed { .. }) {
            file_units.push(FileUnit::Rename);
        }

        let old_type = old.as_ref().map(|side| side.mode.entry_type());
        let new_type = new.as_ref().map(|side| side.mode.entry_type());
        let oids_differ = old.as_ref().map(|side| &side.oid) != new.as_ref().map(|side| &side.oid);
        let mut texts = None;
        let type_changed =
            matches!((old_type, new_type), (Some(before), Some(after)) if before != after);
        if type_changed {
            file_units.push(FileUnit::Type);
        } else if let (Some(old), Some(new)) = (&old, &new)
            && old.mode != new.mode
        {
            file_units.push(FileUnit::Mode);
        }
        let mut old_content = old.as_ref().map(|side| self.read_side(side)).transpose()?;
        let mut new_content = new.as_ref().map(|side| self.read_side(side)).transpose()?;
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
        match content_change(old_content, new_content, oids_differ || type_changed) {
            ContentChange::None => {}
            ContentChange::Unit(unit) => file_units.push(unit),
            ContentChange::Text(file_texts) => texts = Some(file_texts),
        }

        let head_text = texts
            .as_ref()
            .and_then(|file_texts| file_texts.new.as_ref().map(|side| side.text.as_str()));
        let noise = noise::classify(path, is_generated, head_text);
        let mut indices = Vec::new();
        for kind in &file_units {
            indices.push(self.push_unit(file_index, UnitKind::File(*kind), false));
        }
        let mut formatting_only = false;
        if let Some(file_texts) = &texts {
            let file_chunks =
                file_texts.chunks(language, self.alignment, self.chunk_cache.as_deref_mut());
            formatting_only = file_chunks.formatting_only;
            for FileChunk {
                chunk,
                proven,
                region,
            } in file_chunks.chunks
            {
                let index = self.push_unit(file_index, UnitKind::Chunk(chunk), proven);
                self.regions.insert(index, region);
                indices.push(index);
            }
        }
        if indices.is_empty() {
            // Every changed entry yields at least one unit, so nothing can escape review.
            indices.push(self.push_unit(file_index, UnitKind::File(FileUnit::Other), false));
        }
        self.files.push(FileChange {
            old: old.map(|side| entry_side(side, old_target)),
            new: new.map(|side| entry_side(side, new_target)),
            status,
            language,
            noise,
            formatting_only,
            units: indices,
        });
        Ok(())
    }

    fn push_unit(&mut self, file: usize, kind: UnitKind, formatting_only: bool) -> UnitIndex {
        let index = UnitIndex::new(self.units.len());
        self.units.push(Unit {
            file,
            kind,
            formatting_only,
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
                '\\' => escaped.push_str("\\\\"),
                '"' => escaped.push_str("\\\""),
                // Writing to a `String` cannot fail.
                control if control.is_ascii_control() => {
                    write!(escaped, "\\x{:02x}", u32::from(control)).ok();
                }
                other => escaped.push(other),
            }
        }
        for byte in chunk.invalid() {
            write!(escaped, "\\x{byte:02x}").ok();
        }
    }
    escaped
}

fn link_target(content: Option<&SideContent<'_>>) -> Option<String> {
    match content {
        Some(SideContent::Symlink(target)) => Some(target.clone()),
        _ => None,
    }
}

struct FileText<'a> {
    oid: &'a ObjectId,
    text: String,
}

/// The text of both sides of an entry.
struct FileTexts<'a> {
    old: Option<FileText<'a>>,
    new: Option<FileText<'a>>,
}

impl FileTexts<'_> {
    fn chunks(
        &self,
        language: Option<Language>,
        alignment: Alignment,
        cache: Option<&mut FileChunkCache>,
    ) -> FileChunks {
        let analyze = || {
            chunks(
                language,
                alignment,
                self.old.as_ref().map(|side| side.text.as_str()),
                self.new.as_ref().map(|side| side.text.as_str()),
            )
        };
        let Some(cache) = cache else {
            return analyze();
        };
        let key = FileChunkKey {
            language,
            alignment,
            old: self.old.as_ref().map(|side| side.oid.clone()),
            new: self.new.as_ref().map(|side| side.oid.clone()),
        };
        if let Some(chunks) = cache.files.get(&key) {
            return chunks.clone();
        }
        let chunks = analyze();
        cache.keep(key, &chunks);
        chunks
    }
}

enum ContentChange<'a> {
    None,
    Unit(FileUnit),
    Text(FileTexts<'a>),
}

/// Decides how the content of an entry changed, given both sides (absent for an addition or
/// deletion).
fn content_change<'a>(
    old: Option<SideContent<'a>>,
    new: Option<SideContent<'a>>,
    oids_differ: bool,
) -> ContentChange<'a> {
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
        (None, Some(Text(new))) if new.text.is_empty() => ContentChange::Unit(FileUnit::EmptyAdded),
        (Some(Text(old)), None) if old.text.is_empty() => {
            ContentChange::Unit(FileUnit::EmptyDeleted)
        }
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

/// Whether `content` is the text of a PDF.
fn is_pdf_text(content: Option<&SideContent<'_>>) -> bool {
    matches!(content, Some(SideContent::Text(side)) if side.text.as_bytes().starts_with(PDF_HEADER))
}

/// Cached file chunks by the language and the exact blobs supplying their text.
#[derive(Default)]
pub(crate) struct FileChunkCache {
    files: HashMap<FileChunkKey, FileChunks>,
    retained_bytes: usize,
}

#[derive(PartialEq, Eq, Hash)]
struct FileChunkKey {
    language: Option<Language>,
    alignment: Alignment,
    old: Option<ObjectId>,
    new: Option<ObjectId>,
}

/// How much file chunk data one history replay may retain.
const FILE_CHUNK_CACHE_LIMIT: usize = 16 << 20;

impl FileChunkCache {
    fn keep(&mut self, key: FileChunkKey, chunks: &FileChunks) {
        let key_bytes = key
            .old
            .iter()
            .chain(&key.new)
            .map(|oid| oid.as_str().len())
            .sum::<usize>();
        let chunk_bytes = chunks
            .chunks
            .iter()
            .map(|file_chunk| {
                let chunk = &file_chunk.chunk;
                size_of::<FileChunk>()
                    + chunk.added.len()
                    + chunk.removed.len()
                    + chunk.context.len()
                    + size_of_val(chunk.edits.as_slice())
            })
            .sum::<usize>();
        let bytes = size_of::<FileChunkKey>() + size_of::<FileChunks>() + key_bytes + chunk_bytes;
        if bytes <= FILE_CHUNK_CACHE_LIMIT - self.retained_bytes {
            self.retained_bytes += bytes;
            self.files.insert(key, chunks.clone());
        }
    }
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
    /// Whether it is proven formatting-only, by the whole-file proof or its own.
    proven: bool,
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
) -> bool {
    let side = |unit: UnitIndex| {
        let unit = units.get(unit.get())?;
        Some((unit.chunk()?, files.get(unit.file)?))
    };
    let (Some((source_chunk, source_file)), Some((target_chunk, target_file))) =
        (side(found.source.unit), side(found.target.unit))
    else {
        return false;
    };
    let (Some(language), Some(target_language)) = (source_file.language, target_file.language)
    else {
        return false;
    };
    let (Some(old), Some(new)) = (source_file.old.as_ref(), target_file.new.as_ref()) else {
        return false;
    };
    if language != target_language {
        return false;
    }
    // The canonical form keeps every byte but whitespace, so two spans whose other bytes differ
    // never prove equivalent, which saves parsing both files for every real edit.
    let lines = |text: &str, side: MoveSide| {
        split_lines(text)
            .get(side.offset..side.offset + side.len)
            .map(<[&str]>::concat)
    };
    let (Some(source), Some(target)) = (
        lines(&source_chunk.removed, found.source),
        lines(&target_chunk.added, found.target),
    ) else {
        return false;
    };
    let code = |text: &str| -> String {
        text.chars()
            .filter(|letter| !letter.is_whitespace())
            .collect()
    };
    if code(&source) != code(&target) {
        return false;
    }
    if proof.budget == 0 {
        return false;
    }
    let (Some(old_text), Some(new_text)) = (proof.text(&old.oid), proof.text(&new.oid)) else {
        return false;
    };
    let cost = 2 * (old_text.len() + new_text.len());
    if cost > proof.budget {
        // The first move that does not fit ends the proofs, so files read for moves that are
        // never proven cannot pile up in the cache.
        proof.budget = 0;
        proof.texts.clear();
        return false;
    }
    proof.budget -= cost;
    let source_lines = source_chunk.old.start + found.source.offset;
    let target_lines = target_chunk.new.start + found.target.offset;
    let (Some(source), Some(target)) = (
        line_bytes(&old_text, source_lines..source_lines + found.source.len),
        line_bytes(&new_text, target_lines..target_lines + found.target.len),
    ) else {
        return false;
    };
    let (Some(source_text), Some(target_text)) =
        (old_text.get(source.clone()), new_text.get(target.clone()))
    else {
        return false;
    };
    let splice = |text: &str, range: &Range<usize>, with: &str| {
        Some([text.get(..range.start)?, with, text.get(range.end..)?].concat())
    };
    let canonical = |text: &str| syntax::parse(language, text).and_then(|parsed| parsed.canonical);
    let (Some(forward), Some(backward)) = (
        splice(&new_text, &target, source_text),
        splice(&old_text, &source, target_text),
    ) else {
        return false;
    };
    let new_canonical = canonical(&new_text);
    let old_canonical = canonical(&old_text);
    new_canonical.is_some()
        && old_canonical.is_some()
        && canonical(&forward) == new_canonical
        && canonical(&backward) == old_canonical
}

/// What the proofs of a revision's moves share: the blob reader, the texts already read, each
/// read once however many moves it takes part in, and what is left of the parse budget, which
/// bounds the texts kept too: a move past it ends the proofs and drops them.
struct MoveProof<'a> {
    blobs: &'a mut BlobReader,
    texts: HashMap<ObjectId, Option<Rc<str>>>,
    budget: usize,
}

impl MoveProof<'_> {
    /// The text of blob `oid`, read once; `None` for one that is not UTF-8 text or cannot be
    /// read.
    fn text(&mut self, oid: &ObjectId) -> Option<Rc<str>> {
        if let Some(text) = self.texts.get(oid) {
            return text.clone();
        }
        let text = match self.blobs.read(oid) {
            Ok(Blob::Content(bytes)) => String::from_utf8(bytes).ok().map(Rc::from),
            _ => None,
        };
        self.texts.insert(oid.clone(), text.clone());
        text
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
    blobs: &'a mut BlobReader,
    texts: HashMap<ObjectId, Option<Rc<str>>>,
    parsed: HashMap<ParsedKey, Option<Rc<ParsedText>>>,
    /// By the chunk's unit, and whether the side is its removed lines.
    chunk_lines: HashMap<(UnitIndex, bool), LineStarts>,
    budget: usize,
}

/// A file parsed in a language.
#[derive(PartialEq, Eq, Hash)]
struct ParsedKey {
    oid: ObjectId,
    language: Language,
}

/// A file's text, where its lines start, and its parse.
struct ParsedText {
    text: Rc<str>,
    lines: LineStarts,
    parsed: syntax::ParsedFile,
}

impl MoveSources<'_> {
    /// Blob `oid` parsed as `language`, once; `None` for one that is not UTF-8 text, cannot be
    /// read or parsed, or does not fit what is left of the budget.
    fn parsed(&mut self, oid: &ObjectId, language: Language) -> Option<Rc<ParsedText>> {
        let key = ParsedKey {
            oid: oid.clone(),
            language,
        };
        if let Some(parsed) = self.parsed.get(&key) {
            return parsed.clone();
        }
        if self.budget == 0 {
            return None;
        }
        let text = match self.texts.get(oid) {
            Some(text) => text.clone(),
            None => match self.blobs.read(oid) {
                Ok(Blob::Content(bytes)) if bytes.len() <= self.budget => {
                    String::from_utf8(bytes).ok().map(Rc::from)
                }
                // A blob that does not fit is not converted, and spends the budget.
                Ok(Blob::Content(_)) => {
                    self.budget = 0;
                    None
                }
                Ok(Blob::Oversized { .. }) | Err(_) => None,
            },
        };
        let parsed = text.and_then(|text| {
            let Some(left) = self.budget.checked_sub(text.len()) else {
                self.budget = 0;
                return None;
            };
            self.budget = left;
            let parsed = syntax::parse(language, &text)?;
            Some(Rc::new(ParsedText {
                lines: LineStarts::of(&text),
                text,
                parsed,
            }))
        });
        self.parsed.insert(key, parsed.clone());
        parsed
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

/// The tokens of one end of a move, relative to its lines, and the gap key of each.
struct EndTokens<'a> {
    tokens: Vec<Range<usize>>,
    keys: Vec<Option<&'a [u8]>>,
}

impl EndTokens<'_> {
    /// The tokens of `text` as plain words and punctuation, whose gaps have no keys.
    fn generic(text: &str) -> Self {
        let tokens = generic_tokens(text);
        let keys = vec![None; tokens.len()];
        Self { tokens, keys }
    }
}

impl ParsedText {
    /// The tokens of `end`'s lines and the keys of their gaps, as [`clip_tokens`] gives them;
    /// `None` when the lines are not this file's.
    fn clip(&self, end: &ScriptEnd<'_>) -> Option<EndTokens<'_>> {
        let bytes = self.lines.bytes(end.lines.clone())?;
        (self.text.get(bytes.clone())? == end.text).then(|| {
            let (tokens, keys) = clip_tokens(&self.parsed, &bytes);
            EndTokens { tokens, keys }
        })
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
/// lines, but neither side's gaps have keys, so every whitespace change stays one.
/// Where the two ends are not in one language the proof supports, or the parse budget has run
/// out, the tokens are the lines' plain words and punctuation, and no gap is layout either.
fn move_edits(
    found: &Move,
    units: &[Unit],
    files: &[FileChange],
    sources: &mut MoveSources<'_>,
) -> Vec<Edit> {
    let (Some(source), Some(target)) = (
        ScriptEnd::of(found.source, true, units, files, &mut sources.chunk_lines),
        ScriptEnd::of(found.target, false, units, files, &mut sources.chunk_lines),
    ) else {
        return Vec::new();
    };
    let language = match (
        Language::from_path(&source.entry.path),
        Language::from_path(&target.entry.path),
    ) {
        (Some(language), Some(other)) if language == other => Some(language),
        _ => None,
    };
    let parsed = language.and_then(|language| {
        let old = sources.parsed(&source.entry.oid, language)?;
        let new = sources.parsed(&target.entry.oid, language)?;
        Some((old, new))
    });
    // The tokens of each end within its file, and their keys; `None` where the lines are not
    // the file's.
    let clipped = parsed
        .as_ref()
        .and_then(|(old, new)| Some((old.clip(&source)?, new.clip(&target)?)));
    let proven = parsed
        .as_ref()
        .is_some_and(|(old, new)| old.parsed.canonical.is_some() && new.parsed.canonical.is_some());
    let (mut old, mut new) = clipped.unwrap_or_else(|| {
        (
            EndTokens::generic(source.text),
            EndTokens::generic(target.text),
        )
    });
    if !proven {
        old.keys.fill(None);
        new.keys.fill(None);
    }
    let first = first_gaps_equivalent((source.text, &old), (target.text, &new));
    edits::edit_script(
        &ScriptSide {
            text: source.text,
            tokens: &old.tokens,
            keys: &old.keys,
        },
        &ScriptSide {
            text: target.text,
            tokens: &new.tokens,
            keys: &new.keys,
        },
        FirstGap::Equivalent(first),
    )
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
    (source, old): (&str, &EndTokens<'_>),
    (target, new): (&str, &EndTokens<'_>),
) -> bool {
    let leading = |text: &str, tokens: &[Range<usize>]| {
        let first = tokens.first().map_or(text.len(), |token| token.start);
        text.get(..first).unwrap_or_default().matches('\n').count()
    };
    let (Some(Some(old_key)), Some(Some(new_key))) = (old.keys.first(), new.keys.first()) else {
        return false;
    };
    let indentation = syntax::gap_indentation(old_key);
    indentation.is_some()
        && indentation == syntax::gap_indentation(new_key)
        && leading(source, &old.tokens) == leading(target, &new.tokens)
}

/// The bytes of `text` that its zero-based `lines` span, each with its line ending.
fn line_bytes(text: &str, lines: Range<usize>) -> Option<Range<usize>> {
    LineStarts::of(text).bytes(lines)
}

/// How many bytes the per-chunk proofs of one file may parse, beyond the two whole files.
/// Each candidate chunk parses two hybrids about the file's size; candidates past the budget
/// stay unproven.
const CHUNK_PROOF_BUDGET: usize = 64 << 20;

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

fn chunks(
    language: Option<Language>,
    alignment: Alignment,
    old_text: Option<&str>,
    new_text: Option<&str>,
) -> FileChunks {
    let old = Side::new(old_text.unwrap_or(""));
    let new = Side::new(new_text.unwrap_or(""));
    let hunks = alignment.hunks(&old.lines, &new.lines);

    // The formatting proof needs both whole files; additions and deletions have nothing to prove.
    let parsed = match (language, old_text, new_text) {
        (Some(language), Some(old_text), Some(new_text)) if !hunks.is_empty() => {
            let parse = |text| syntax::parse(language, text);
            let (old, new) = parse_workers_for(old_text, new_text).map_or_else(
                || (parse(old_text), parse(new_text)),
                |workers| workers.install(|| rayon::join(|| parse(old_text), || parse(new_text))),
            );
            old.zip(new)
        }
        _ => None,
    };
    let formatting_only = parsed.as_ref().is_some_and(|(old_parsed, new_parsed)| {
        old_parsed.canonical.is_some() && old_parsed.canonical == new_parsed.canonical
    });

    let mut budget = CHUNK_PROOF_BUDGET;
    let chunks = hunks
        .iter()
        .zip(regions(&old, &new, &hunks))
        .map(|(hunk, region)| {
            let removed = old.join(&hunk.before);
            let added = new.join(&hunk.after);
            let ((removed_tokens, removed_keys), (added_tokens, added_keys)) =
                if let Some((old_parsed, new_parsed)) = &parsed {
                    (
                        clip_tokens(old_parsed, &old.byte_range(&hunk.before)),
                        clip_tokens(new_parsed, &new.byte_range(&hunk.after)),
                    )
                } else {
                    let (removed_tokens, added_tokens) =
                        (generic_tokens(&removed), generic_tokens(&added));
                    let (removed_keys, added_keys) = (
                        vec![None; removed_tokens.len()],
                        vec![None; added_tokens.len()],
                    );
                    ((removed_tokens, removed_keys), (added_tokens, added_keys))
                };
            let token_text = |text: &str, tokens: &[Range<usize>]| -> Vec<String> {
                tokens
                    .iter()
                    .map(|range| text.get(range.clone()).unwrap_or("").to_owned())
                    .collect()
            };
            let whitespace_only = !removed.is_empty()
                && !added.is_empty()
                && token_text(&removed, &removed_tokens) == token_text(&added, &added_tokens);
            let proven = formatting_only
                || (whitespace_only
                    && chunk_is_formatting_only(
                        language,
                        &old,
                        &new,
                        parsed.as_ref(),
                        hunk,
                        &mut budget,
                    ));
            let edits = edits::edit_script(
                &ScriptSide {
                    text: &removed,
                    tokens: &removed_tokens,
                    keys: &removed_keys,
                },
                &ScriptSide {
                    text: &added,
                    tokens: &added_tokens,
                    keys: &added_keys,
                },
                FirstGap::Keys,
            );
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
                proven,
                region,
            }
        })
        .collect();
    FileChunks {
        chunks,
        formatting_only,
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
    parsed: Option<&(syntax::ParsedFile, syntax::ParsedFile)>,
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
    let cost = old.text.len() + new.text.len();
    if cost > *budget {
        return false;
    }
    *budget -= cost;
    let (removed, added) = (old.byte_range(&hunk.before), new.byte_range(&hunk.after));
    let splice = |text: &str, range: &Range<usize>, with: &str| {
        let (Some(before), Some(after)) = (text.get(..range.start), text.get(range.end..)) else {
            return None;
        };
        Some([before, with, after].concat())
    };
    let (Some(removed_text), Some(added_text)) =
        (old.text.get(removed.clone()), new.text.get(added.clone()))
    else {
        return false;
    };
    let (Some(forward), Some(backward)) = (
        splice(old.text, &removed, added_text),
        splice(new.text, &added, removed_text),
    ) else {
        return false;
    };
    let canonical = |text: &str| syntax::parse(language, text).and_then(|parsed| parsed.canonical);
    canonical(&forward).as_ref() == Some(old_canonical)
        && canonical(&backward).as_ref() == Some(new_canonical)
}

/// Returns the tokens of `parsed` overlapping `range`, clipped to it and made relative to its
/// start, each with the key of the gap before it when it lies wholly inside `range`.
fn clip_tokens<'a>(
    parsed: &'a syntax::ParsedFile,
    range: &Range<usize>,
) -> (Vec<Range<usize>>, Vec<Option<&'a [u8]>>) {
    let first = parsed
        .tokens
        .partition_point(|token| token.end <= range.start);
    parsed
        .tokens
        .get(first..)
        .unwrap_or_default()
        .iter()
        .enumerate()
        .take_while(|(_, token)| token.start < range.end)
        .filter_map(|(offset, token)| {
            let clipped =
                token.start.max(range.start) - range.start..token.end.min(range.end) - range.start;
            let whole = token.start >= range.start && token.end <= range.end;
            let key = whole.then(|| parsed.gap_key(first + offset)).flatten();
            (!clipped.is_empty()).then_some((clipped, key))
        })
        .unzip()
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use color_eyre::eyre;
    use indoc::{formatdoc, indoc};

    use super::{
        Chunk, FileChunkCache, FileText, FileTexts, MoveSources, Side, chunk_is_formatting_only,
        chunks, escape_bytes,
    };
    use crate::analysis::{Alignment, EditKind};
    use crate::git::Repo;
    use crate::ids::ObjectId;
    use crate::syntax::{self, Language};
    use crate::{testing, text};

    #[test]
    fn file_chunk_cache_keeps_language_in_the_evidence() -> eyre::Result<()> {
        let old_oid = ObjectId::parse(&"1".repeat(40))?;
        let new_oid = ObjectId::parse(&"2".repeat(40))?;
        let texts = FileTexts {
            old: Some(FileText {
                oid: &old_oid,
                text: "{\"value\":1}\n".to_owned(),
            }),
            new: Some(FileText {
                oid: &new_oid,
                text: "{ \"value\": 1 }\n".to_owned(),
            }),
        };
        let mut cache = FileChunkCache::default();
        assert!(
            texts
                .chunks(Some(Language::Json), Alignment::Code, Some(&mut cache))
                .formatting_only
        );
        assert!(
            !texts
                .chunks(None, Alignment::Code, Some(&mut cache))
                .formatting_only
        );
        assert!(
            texts
                .chunks(Some(Language::Json), Alignment::Code, Some(&mut cache))
                .formatting_only
        );
        assert_eq!(cache.files.len(), 2);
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
            let file = chunks(None, Alignment::Code, Some(&old), Some(&new));
            file.chunks
                .iter()
                .map(|chunk| chunk.region)
                .collect::<Vec<_>>()
        };
        assert_eq!(regions("middle"), [0, 1]);
        assert_eq!(regions("end"), [0, 0]);
        assert_eq!(regions("});"), [0, 0]);
    }

    /// The edit script of the one chunk a byte-exact alignment cuts between `old` and `new`,
    /// checked to cover both texts in order, byte for byte, with layout only between whitespace.
    fn script(
        language: Option<Language>,
        old: &str,
        new: &str,
    ) -> (Chunk, Vec<(EditKind, String, String)>) {
        let file = chunks(language, Alignment::Bytes, Some(old), Some(new));
        assert_eq!(file.chunks.len(), 1, "one chunk");
        let chunk = file
            .chunks
            .into_iter()
            .next()
            .map(|chunk| chunk.chunk)
            .unwrap();
        let (mut removed_at, mut added_at) = (0, 0);
        let mut steps = Vec::new();
        for edit in &chunk.edits {
            assert_eq!(
                (edit.removed.start, edit.added.start),
                (removed_at, added_at)
            );
            let removed = &chunk.removed[edit.removed.clone()];
            let added = &chunk.added[edit.added.clone()];
            match edit.kind {
                EditKind::Same => assert_eq!(removed, added),
                EditKind::Layout | EditKind::Whitespace => {
                    assert!(removed.trim().is_empty() && added.trim().is_empty());
                }
                EditKind::Changed => {}
            }
            steps.push((edit.kind, removed.to_owned(), added.to_owned()));
            (removed_at, added_at) = (edit.removed.end, edit.added.end);
        }
        assert_eq!(
            (removed_at, added_at),
            (chunk.removed.len(), chunk.added.len())
        );
        (chunk, steps)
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
        let (chunk, steps) = script(Some(Language::Rust), old, new);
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
        let file = chunks(Some(Language::Rust), Alignment::Code, Some(old), Some(new));
        let cut: Vec<(&str, &str, bool)> = file
            .chunks
            .iter()
            .map(|chunk| {
                (
                    chunk.chunk.removed.as_str(),
                    chunk.chunk.added.as_str(),
                    chunk.proven,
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

    /// Each chunk's proof, and the whole file's.
    fn proofs(language: Language, old: &str, new: &str) -> (Vec<bool>, bool) {
        let file = chunks(Some(language), Alignment::Code, Some(old), Some(new));
        let proven = file.chunks.iter().map(|chunk| chunk.proven).collect();
        (proven, file.formatting_only)
    }

    /// Each chunk's token hint: whether only whitespace differs, which makes it a candidate.
    fn hints(language: Language, old: &str, new: &str) -> Vec<bool> {
        chunks(Some(language), Alignment::Code, Some(old), Some(new))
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
            parsed.as_ref(),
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
                indoc! {"
                    if ready:
                        a()
                        # \\
                        b()

                    limit = 1
                "},
                indoc! {"
                    if ready:
                        a()
                        # \\
                          b()

                    limit = 2
                "},
            ),
            (
                Language::JavaScript,
                indoc! {"
                    function f() {
                      throw new Error(\"denied\");
                    }
                    const a = 1;
                    const b = 2;
                "},
                indoc! {"
                    function f() {
                      throw
                      new Error(\"denied\");
                    }
                    const a = 1;
                    const b = 3;
                "},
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
                parsed.as_ref(),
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
        let new = indoc! {"
            fn f() {
                let a = \"
                let x = 0;
                let b = foo( 2 );
                let y = 0;
                \";
            }
        "};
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
            parsed.as_ref(),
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
        let mut blobs = Repo::discover(dir.path())?.blob_reader()?;
        let mut sources = MoveSources {
            blobs: &mut blobs,
            texts: std::collections::HashMap::new(),
            parsed: std::collections::HashMap::new(),
            chunk_lines: std::collections::HashMap::new(),
            budget: large.len() - 1,
        };
        assert!(sources.parsed(&oid("large.rs")?, Language::Rust).is_none());
        assert_eq!(sources.budget, 0);
        assert!(sources.parsed(&oid("small.rs")?, Language::Rust).is_none());
        Ok(())
    }

    #[test]
    fn escaping_is_lossless_and_printable() {
        assert_eq!(escape_bytes(b"dir/\x80"), "dir/\\x80");
        assert_eq!(escape_bytes(b"dir/\x81"), "dir/\\x81");
        // A literal backslash cannot be confused with an escaped byte.
        assert_eq!(escape_bytes(b"dir/\\x80"), "dir/\\\\x80");
        assert_eq!(escape_bytes("q\"\t\u{e9}".as_bytes()), "q\\\"\\x09\u{e9}");
    }
}
