//! Syntax highlighting of every file side, and the named scopes of each, computed once per blob
//! and syntax off the UI thread (ADR 3).
//!
//! illumine highlights: a curated set of languages with tree-house, their tree-sitter grammars
//! and Helix's queries, and every other file with bat's syntaxes.
//! A text first resolves to its syntax ([`resolve`]): by its path, and only then by its first
//! line.
//! The highlights of a blob are those of its object ID and resolved syntax: the same blob under
//! two names may highlight differently.
//!
//! What is cr's own is here: the [`BUDGET`] of CPU time one deadline shares between the
//! breadcrumbs' scopes and the highlighting, the size of the blobs the engine reads as text, and
//! the scopes themselves, from review-core's parse of the grammar the resolved language links.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use illumine::{Deadline, Highlighted};
use review_core::scope::ScopeMap;
use review_core::syntax::Language as Proof;

use crate::state::SideKey;

#[cfg(test)]
mod tests;

pub use illumine::{Span, Syntax, Tone};

/// The CPU time highlighting one blob may take, its scopes, parsing, injections, queries and
/// bat's syntaxes together, counted on the thread that highlights it.
///
/// Highlighting runs in the background one blob after another, so this bounds how long one
/// pathological file holds up the rest, while a release build still highlights a MiB or two of
/// ordinary code or generated JSON within it.
/// It counts CPU time, not wall time, so a machine busy with other work makes highlighting
/// later but never leaves a file plain.
/// Whatever is not highlighted when it runs out stays plain, and [`SideSyntax::out_of_time`]
/// says so.
pub const BUDGET: Duration = Duration::from_secs(2);

/// The highlights and scopes of one version of a file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SideSyntax {
    /// The named scopes, for breadcrumbs.
    pub scopes: ScopeMap,
    /// Each line's highlighted runs, without plain ones.
    pub lines: Vec<Vec<Span>>,
    /// Whether [`BUDGET`] ran out before the scopes or the highlighting finished, which left
    /// the breadcrumbs empty or the rest of the lines plain.
    pub out_of_time: bool,
}

impl SideSyntax {
    /// The highlighted runs of the zero-based `line`.
    #[must_use]
    pub fn line(&self, line: usize) -> &[Span] {
        self.lines.get(line).map_or(&[], Vec::as_slice)
    }
}

impl FileSyntax {
    /// Whether [`BUDGET`] ran out on any version the file's diff shows.
    #[must_use]
    pub fn out_of_time(&self) -> bool {
        self.head
            .iter()
            .chain(&self.base)
            .chain(self.reviewed.values())
            .chain(self.sources.values())
            .any(|side| side.out_of_time)
    }
}

/// The highlights and scopes of both versions of a changed file, of the heads its chunks that
/// changed since they were reviewed show their reviewed lines from, and of the base versions the
/// moves into it leave.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileSyntax {
    /// The head version.
    pub head: Option<Arc<SideSyntax>>,
    /// The base version.
    pub base: Option<Arc<SideSyntax>>,
    /// Reviewed heads of earlier revisions, by version.
    pub reviewed: HashMap<SideKey, Arc<SideSyntax>>,
    /// The base versions of the files moves into this one leave, this one's among them, by
    /// version.
    pub sources: HashMap<SideKey, Arc<SideSyntax>>,
}

/// The syntax a file's text resolves to, which with its blob identifies its highlights.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Resolved {
    /// What highlights it.
    pub syntax: Syntax,
    /// The language whose named scopes review-core finds in it, for breadcrumbs.
    pub scopes: Option<Proof>,
}

impl Resolved {
    /// A text without highlights or scopes.
    pub const PLAIN: Self = Self {
        syntax: Syntax::Plain,
        scopes: None,
    };
}

/// Resolves the syntax of the file at `path` holding `text`, as [`illumine::resolve`] does,
/// with the scopes of the formatting proof's language whose grammar the resolved language links:
/// `tsconfig.json` is JSON with comments, whose scopes are JSON's, and a template has none,
/// since template syntax breaks the produced language's parse.
#[must_use]
pub fn resolve(path: &str, text: &str) -> Resolved {
    let illumine::Resolved { syntax, scopes } = illumine::resolve(path, text);
    Resolved {
        syntax,
        scopes: scopes.and_then(proof),
    }
}

/// Highlights `text` as `resolved` within [`BUDGET`] of the calling thread's CPU time, and reads
/// its scopes.
///
/// A text larger than the blobs the engine reads as text stays plain.
#[must_use]
pub fn highlight(resolved: &Resolved, text: &str, cancel: Option<&AtomicBool>) -> SideSyntax {
    highlight_until(resolved, text, Deadline::after(BUDGET).cancelled_by(cancel))
}

/// Resolves and highlights `text` as the file at `path`, for a file shown on its own.
#[must_use]
pub fn analyze(path: &str, text: &str) -> SideSyntax {
    highlight(&resolve(path, text), text, None)
}

pub(crate) use illumine::is_template;

/// [`highlight`] until `deadline`, which counts the CPU time of the calling thread.
///
/// The scopes come first, from review-core's own parse, within at most half of [`BUDGET`]:
/// they are all or nothing and usually take a small part of the time, while the highlighting
/// keeps whatever it finishes, so it takes all the time left of the same deadline, at least the
/// other half.
/// Scopes that do not finish in time leave the breadcrumbs empty.
///
/// A cancelled job's result is discarded, so a scope parse its cancellation stops counts as out
/// of time too.
fn highlight_until(resolved: &Resolved, text: &str, deadline: Deadline<'_>) -> SideSyntax {
    let too_large =
        u64::try_from(text.len()).map_or(true, |len| len > review_core::git::MAX_TEXT_BLOB_BYTES);
    if too_large {
        return SideSyntax::default();
    }
    let scopes_deadline = deadline.capped(BUDGET / 2);
    let scopes = resolved
        .scopes
        .map(|language| ScopeMap::until(language, text, &|| scopes_deadline.expired()));
    let Highlighted { lines, out_of_time } = illumine::highlight(&resolved.syntax, text, deadline);
    SideSyntax {
        out_of_time: out_of_time || matches!(scopes, Some(None)),
        scopes: scopes.flatten().unwrap_or_default(),
        lines,
    }
}

/// The formatting proof's language that parses illumine's linked grammar `key`, from the same
/// grammar crate, so the binary links it once.
///
/// Markdown and its inline grammar have none, since review-core finds no named scopes in
/// Markdown.
fn proof(key: &str) -> Option<Proof> {
    Some(match key {
        "rust" => Proof::Rust,
        "python" => Proof::Python,
        "javascript" => Proof::JavaScript,
        "typescript" => Proof::TypeScript,
        "tsx" => Proof::Tsx,
        "go" => Proof::Go,
        "json" => Proof::Json,
        "toml" => Proof::Toml,
        _ => return None,
    })
}
