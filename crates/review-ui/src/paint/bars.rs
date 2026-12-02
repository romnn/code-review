//! The bottom bars, the `/` bar and the `?` cheat sheet.
//!
//! The lower bottom bar shows code-review's version, then which revision shows and how fresh
//! it is at the left and the current mode's keys at the right, in rank order with `? keys` last
//! at the edge; before the review shows, only the key that quits, unless an overlay that takes
//! the keys is open.
//! Keys that cannot act now are dimmed, not removed, and a narrow window drops the version
//! first, then whole hints from the highest rank down, so the bar never shifts as the selection
//! changes.

use std::time::{Duration, Instant, SystemTime};

use review_core::tree::NodeKind;
use review_core::{RefreshStep, Replay};

use super::{Palette, Piece, Weight};
use crate::color::Hsla;
use crate::keymap::{self, Area, Section};
use crate::model::loading::{Activity, Progress};
use crate::model::sync::ago;
use crate::model::{Field, Mode, Model, Phase, Replaced, Step, SyncStep, Trust, plural};
use crate::scroll::{self, ease_out};
use crate::state;

/// How long the status line's tint lasts after a failure.
pub const FLASH: Duration = Duration::from_millis(450);

/// The braille spinner's frames, a tenth of a second each.
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// A part of the bottom bar's left side: the version, or which revision shows and how fresh it
/// is.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SyncPart {
    /// What it says.
    piece: Piece,
    /// The first to make way when room runs out is the highest; 0 never does.
    rank: u8,
}

/// The bottom bar's left side at `now`, with the parts that fit `budget` when `width` measures
/// a text, and ` · ` between them: `version`, which [`bar_hints`] leaves room for only while
/// every hint fits, the revision on screen and its head commit, a newer revision waiting, and
/// when the review last synced, or `live` for a review that follows the working tree, or what
/// a running fetch is doing, or for a moment that it failed; while the review state is
/// checked, how far that got.
///
/// When room runs out, the version makes way first, then the commit, then the time since the
/// sync, then the newer revision; the revision and what a fetch is doing stay, and while the
/// review state is checked, the revision makes way for how far that got.
#[must_use]
pub fn sync_label(
    model: &Model,
    palette: &Palette,
    now: SystemTime,
    version: Option<Piece>,
    budget: f32,
    width: impl Fn(&str) -> f32,
) -> Vec<Piece> {
    let part = |piece: Piece, rank: u8| SyncPart { piece, rank };
    let mut parts: Vec<SyncPart> = version.into_iter().map(|piece| part(piece, 4)).collect();
    if let Some(record) = model.checking().and_then(|checking| checking.record) {
        parts.push(part(
            Piece::new(format!("rev {}", record.number), palette.text),
            1,
        ));
        let head = crate::model::abbreviated(&record.head);
        parts.push(part(Piece::new(head, palette.faint), 3));
    }
    if let Some(snapshot) = &model.snapshot {
        parts.push(part(
            Piece::new(format!("rev {}", snapshot.revision), palette.text),
            0,
        ));
        if let Some(record) = snapshot.view().and_then(|view| view.record()) {
            let head = crate::model::abbreviated(&record.head);
            parts.push(part(Piece::new(head, palette.faint), 3));
        }
        if let Some(newer) = snapshot.newer() {
            parts.push(part(
                Piece::new(format!("rev {newer} available"), palette.accent),
                1,
            ));
        }
    }
    // Until the review has been busy a moment, the bar says what it said before (see the
    // `loading` module).
    let spinner = SPINNER.get(spin_frame(now)).copied().unwrap_or_default();
    if let Some(activity) = model.shown_activity() {
        parts.push(part(activity_piece(model, activity, spinner, palette), 0));
    } else if let Some(replaced) = model.replaced() {
        let label = match replaced {
            Replaced::Clone => "checkout replaced",
            Replaced::Log => "log replaced",
        };
        parts.push(part(Piece::new(label, palette.error), 0));
    } else if model.sync.failing(now) {
        parts.push(part(Piece::new("sync failed", palette.error), 0));
    } else if let Some(live) = model.live_state() {
        // A review that follows the working tree is as fresh as the disk, unless something
        // keeps it from updating.
        parts.push(match live.busy {
            Some(busy) => part(Piece::new(busy_label(busy), palette.flagged), 0),
            None => part(Piece::new("live", palette.faint), 2),
        });
    } else if let Some(synced) = &model.sync.synced {
        parts.push(part(
            Piece::new(format!("synced {}", ago(synced, now)), palette.faint),
            2,
        ));
    }
    // Whether tools may run in the checkout, which is never trusted by default; a grant read
    // again shows dimmed, as the last one read, at the same width.
    if model.has_checkout() {
        let granted = if model.trust_rereading() {
            palette.faint
        } else {
            palette.flagged
        };
        // A decision says so once it lasts; until then the trust it changes still shows.
        let trust = match model.trust {
            _ if model.loading.trust.shows() => Piece::new("checking trust", palette.faint),
            Trust::Granted | Trust::Checking { granting: false } => Piece::new("trusted", granted),
            Trust::Denied | Trust::Checking { granting: true } => {
                Piece::new("untrusted", palette.faint)
            }
        };
        parts.push(part(trust, 2));
    }
    let separator = " · ";
    let total = |parts: &[SyncPart]| {
        parts
            .iter()
            .map(|part| width(&part.piece.text))
            .sum::<f32>()
            + width(separator) * scroll::float(parts.len().saturating_sub(1))
    };
    while total(&parts) > budget {
        let Some(position) = parts
            .iter()
            .enumerate()
            .filter(|(_, part)| part.rank > 0)
            .max_by_key(|(_, part)| part.rank)
            .map(|(position, _)| position)
        else {
            break;
        };
        parts.remove(position);
    }
    let mut pieces = Vec::new();
    for (index, SyncPart { piece, .. }) in parts.into_iter().enumerate() {
        if index > 0 {
            pieces.push(Piece::new(separator, palette.faint));
        }
        pieces.push(piece);
    }
    pieces
}

/// What the bar says while the review state is checked: how many revisions its verification
/// replayed out of all of them, such as `Checking review state  37/100`, the count padded to the
/// total's width so the text keeps its width while it counts.
#[must_use]
pub fn checking_label(replay: Replay) -> String {
    let Replay { replayed, total } = replay;
    let width = total.to_string().len();
    format!("Checking review state {replayed:>width$}/{total}")
}

/// What the bar says while the review state is checked: the count of revisions replayed, then
/// what the confirmed capture waits for, each at most as wide as the widest count.
fn step_text(step: Step) -> String {
    match step {
        Step::Replaying(replay) => checking_label(replay),
        Step::LookingUp => "Checking PR base…".to_owned(),
        Step::Comparing => "Comparing checkout…".to_owned(),
    }
}

/// What the bar says the review is doing, with the spinner's frame where it turns.
fn activity_piece(model: &Model, activity: Activity, spinner: &str, palette: &Palette) -> Piece {
    match activity {
        Activity::Opening => Piece::new(format!("{spinner} opening…"), palette.dim),
        Activity::Checking(step) => Piece::new(step_text(step), palette.dim),
        Activity::Syncing(step) => Piece::new(
            format!("{spinner} {}", step_label(model, step)),
            palette.dim,
        ),
        Activity::Updating => Piece::new("updating…", palette.accent),
        Activity::LookingUp => Piece::new(step_text(Step::LookingUp), palette.dim),
    }
}

/// What git is busy with, short enough for the bar: `git: rebasing`.
fn busy_label(busy: review_core::Busy) -> &'static str {
    match busy {
        review_core::Busy::IndexLocked => "git: index locked",
        review_core::Busy::Merge => "git: merging",
        review_core::Busy::CherryPick => "git: cherry-picking",
        review_core::Busy::Revert => "git: reverting",
        review_core::Busy::Rebase => "git: rebasing",
        review_core::Busy::Bisect => "git: bisecting",
        review_core::Busy::Unmerged => "git: unmerged paths",
    }
}

/// The spinner's frame at `now`, which turns every tenth of a second.
fn spin_frame(now: SystemTime) -> usize {
    let tenths = now
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() / 100);
    usize::try_from(tenths % 10).unwrap_or(0)
}

/// What a running fetch's `step` is doing, as the bar says it.
fn step_label(model: &Model, step: SyncStep) -> String {
    match step {
        SyncStep::Refresh(RefreshStep::Fetching) => "syncing…".to_owned(),
        SyncStep::Refresh(RefreshStep::Analyzing) => {
            // A new revision is the one after the newest recorded.
            let next = model
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.history.current())
                .and_then(review_core::RevisionNumber::next);
            match next {
                Some(next) => format!("analyzing rev {next}…"),
                None => "analyzing…".to_owned(),
            }
        }
        SyncStep::Refresh(RefreshStep::Describing) => "reading the pull request…".to_owned(),
        SyncStep::Carrying => "carrying marks…".to_owned(),
    }
}

/// Whether the bar should offer `action` now.
#[must_use]
pub fn hint_available(model: &Model, action: &str) -> bool {
    match action {
        "NextFile" => model.adjacent_file(true).is_some() || model.adjacent_file(false).is_some(),
        // It asks for trust when the key is pressed, but runs only on the code on disk.
        "GoToDefinition" => model.shows_checkout(),
        // Only a verified review has units to mark.
        "ToggleApprove" | "ToggleFlag" => {
            model.view().is_some()
                && match model.mode {
                    Mode::Buffer => model.buffer_hunk().is_some(),
                    Mode::Diff => !model.rows.hunks.is_empty(),
                    Mode::Tree => true,
                }
        }
        "Dismiss" => model.mode == Mode::Buffer,
        "Copy" => model.selected_text().is_some_and(|text| !text.is_empty()),
        "ToggleDiffStyle" => model.mode != Mode::Buffer,
        _ => true,
    }
}

/// The hint of the first key that quits in `area`, else in the whole window.
fn quit_hint(model: &Model, palette: &Palette, area: Area) -> Option<BarHint> {
    let key = [area, Area::Window].into_iter().find_map(|area| {
        model
            .settings
            .keymap
            .iter()
            .find(|binding| binding.action == "Quit" && binding.area == area)?
            .keys
            .first()
    })?;
    Some(BarHint {
        keys: Piece::new(keymap::display(key), palette.accent),
        label: Piece::new("quit", palette.dim),
    })
}

/// A hint of the bottom bar: its keys and what they do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BarHint {
    /// The keys, such as `j/k`, in the accent, or faint when they cannot act now.
    pub keys: Piece,
    /// What they do, such as `approve`.
    pub label: Piece,
}

/// How the bottom bar measures its hints, in the front end's unit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HintRoom {
    /// The width the hints may take.
    pub budget: f32,
    /// The space between a hint's keys and its label.
    pub inner_gap: f32,
    /// The space between two hints.
    pub gap: f32,
}

/// The hints of the bottom bar that fit, and the version while all of them do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BarHints {
    /// The hints that fit, in rank order.
    pub shown: Vec<BarHint>,
    /// code-review's version, such as `v0.0.5`, faint, for [`sync_label`] to show at the bar's
    /// left end; `None` once a hint makes way, since the version makes way before any hint.
    pub version: Option<Piece>,
}

/// The hints of the bottom bar that fit `room`, in rank order, where `width` measures a text,
/// with the version while every hint fits.
///
/// When room is short, the highest-ranked hints make way whole; which hints show depends only
/// on the mode, the diff style's name and the room, so nothing moves as the selection changes.
#[must_use]
pub fn bar_hints(
    model: &Model,
    palette: &Palette,
    room: HintRoom,
    width: impl Fn(&str) -> f32,
) -> BarHints {
    let with_version = |shown: Vec<BarHint>, whole: bool| BarHints {
        shown,
        version: whole.then(|| Piece::new(version(), palette.faint)),
    };
    let area = model.area();
    // Before the review shows, only quitting works, except in an overlay opened meanwhile, such
    // as the settings, which takes the keys.
    if !matches!(model.phase, Phase::Ready) && model.overlay.is_none() {
        let quit = quit_hint(model, palette, area);
        let fits = quit.as_ref().is_none_or(|hint| {
            width(&hint.keys.text) + room.inner_gap + width(&hint.label.text) <= room.budget
        });
        return with_version(quit.filter(|_| fits).into_iter().collect(), fits);
    }
    let mut hints = keymap::hints(&model.settings.keymap, area, |action| {
        hint_available(model, action)
    });
    // While a search is in the diff, `n` and `N` step through its matches.
    if area == Area::Diff && model.diff_search_active() {
        for hint in hints.iter_mut().filter(|hint| hint.action == "NextFile") {
            hint.label = "match";
            hint.available = true;
        }
    }
    // The trust question's answers belong to it alone, and it has nothing to scroll.
    let asking = model.overlay == Some(crate::model::Overlay::Trust);
    hints.retain(|hint| {
        let answer = hint.action == "TrustCheckout";
        answer == asking || hint.action == "CloseOverlay"
    });
    // In scroll mode, `j` and `k` scroll a line.
    if area == Area::Diff && model.scroll_mode {
        for hint in hints.iter_mut().filter(|hint| hint.action == "NextHunk") {
            hint.label = "scroll";
        }
    }
    // `S` says which diff style shows, the one it moves on from; `f` says which view it
    // switches to, since `=` already says `file`.
    let style = model.look().style.name.clone();
    let label = |hint: &keymap::Hint| match hint.action {
        "ToggleDiffStyle" => style.clone(),
        // A PDF is one unit, whatever page shows.
        "ToggleApprove" if model.approves_pdf() => "approve PDF".to_owned(),
        "ToggleView" => match model.look().view {
            crate::config::DiffView::File => "hunks".to_owned(),
            crate::config::DiffView::Hunks => "whole file".to_owned(),
        },
        _ => hint.label.to_owned(),
    };
    let kept = keymap::fit(
        &hints,
        room.budget,
        |hint| width(&hint.keys) + room.inner_gap + width(&label(hint)),
        room.gap,
    );
    let whole = kept.len() == hints.len();
    let shown = hints
        .into_iter()
        .enumerate()
        .filter(|(index, _)| kept.contains(index))
        .map(|(_, hint)| {
            let (key_color, label_color) = if hint.available {
                (palette.accent, palette.dim)
            } else {
                (palette.faint, palette.faint)
            };
            BarHint {
                label: Piece::new(label(&hint), label_color),
                keys: Piece::new(hint.keys, key_color),
            }
        })
        .collect();
    with_version(shown, whole)
}

/// code-review's version, such as `v0.0.5`.
///
/// Every crate of the workspace takes the workspace's version, so this is the version of the
/// `cr` binary that users install, which `cr --version` prints too.
fn version() -> String {
    format!("v{}", env!("CARGO_PKG_VERSION"))
}

/// The status line: the last thing that happened, tinted for a moment after a failure, and a
/// newer revision when there is one.
#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    /// The status, in the error color after a failure.
    pub text: Piece,
    /// The line's background: the surface, or the error color fading out after a failure.
    pub background: Hsla,
    /// A newer revision, such as `revision 3 available · R switches`, on the accent.
    pub newer: Option<Notice>,
}

/// A label on a solid background.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    /// The label.
    pub text: Piece,
    /// Its background.
    pub background: Hsla,
}

/// The status line at `now`: what the work the reviewer started does once it lasts (see the
/// `loading` module), unless the app waits to quit or a failure came since, else the status.
#[must_use]
pub fn status(model: &Model, palette: &Palette, now: Instant) -> Status {
    let progress = model.shown_progress();
    let failing = model
        .failed_at
        .filter(|_| progress.is_none())
        .map(|at| 1.0 - ease_out(now.duration_since(at).as_secs_f32() / FLASH.as_secs_f32()));
    let newer = model.snapshot.as_ref().and_then(state::Snapshot::newer);
    let text = match progress {
        Some(progress) => Piece::new(progress_label(model, progress), palette.dim),
        None if model.failed_at.is_some() => Piece::new(model.status.clone(), palette.error),
        None => Piece::new(model.status.clone(), palette.dim),
    };
    Status {
        text,
        background: match failing {
            Some(glow) => palette.error.alpha(0.25 * glow.max(0.0)),
            None => palette.surface,
        },
        newer: newer.map(|newer| Notice {
            text: Piece::new(
                format!("revision {newer} available · R switches"),
                palette.background,
            ),
            background: palette.accent,
        }),
    }
}

/// What the status line says the work the reviewer started does.
fn progress_label(model: &Model, progress: Progress) -> String {
    let label = match progress {
        Progress::Opening => "Opening the review…",
        Progress::Checking => "Checking the review state…",
        Progress::Fetching => "Fetching the latest changes…",
        Progress::ApprovingCommitted => "Approving what the commits hold…",
        Progress::Deciding { granting: true } => "Granting trust…",
        Progress::Deciding { granting: false } => "Revoking trust…",
        Progress::CheckingDisk => "Checking the code on disk…",
        Progress::LookingUpDefinition => {
            "Looking up the definition; the language server may need to index first…"
        }
        Progress::Capturing => "Capturing the working tree again…",
        Progress::OpeningFile(_) => {
            return format!("Opening {}…", model.opening_path().unwrap_or_default());
        }
    };
    label.to_owned()
}

/// Whether the status line's failure tint is still fading at `now`, so the front end keeps
/// drawing frames.
#[must_use]
pub fn flashing(model: &Model, now: Instant) -> bool {
    model
        .failed_at
        .is_some_and(|at| now.duration_since(at) < FLASH)
}

/// The `/` bar of the current mode while it takes typing: the tree's filter, or the diff's or
/// the buffer's find.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindBar {
    /// The field the bar edits.
    pub field: Field,
    /// The `/` before the field, in the accent.
    pub slash: Piece,
    /// How many files the filter leaves, or which match of how many the find is on.
    pub count: Piece,
}

/// The `/` bar, while the current mode's takes typing.
#[must_use]
pub fn find_bar(model: &Model, palette: &Palette) -> Option<FindBar> {
    if !model.typing() {
        return None;
    }
    let (field, count) = if model.mode == Mode::Tree {
        let files = model
            .visible_tree()
            .iter()
            .filter(|&&index| {
                model
                    .tree
                    .get(index)
                    .is_some_and(|node| node.kind == NodeKind::File)
            })
            .count();
        (Field::Filter, plural(files, "file"))
    } else {
        let find = model.search_of(model.mode)?;
        let count = match find.current {
            Some(current) => format!("{}/{}", current + 1, find.matches.len()),
            None if find.matches.len() == 1 => "1 match".to_owned(),
            None => format!("{} matches", find.matches.len()),
        };
        (Field::Find, count)
    };
    Some(FindBar {
        field,
        slash: Piece::new("/", palette.accent),
        count: Piece::new(count, palette.dim),
    })
}

/// The cells a column of the cheat sheet needs: its keys and room for their help.
pub const HELP_COLUMN_CELLS: f32 = 26.0;

/// The cells of the cheat sheet's keys column.
pub const HELP_KEYS_CELLS: f32 = 11.0;

/// The most columns the cheat sheet has.
const HELP_MAX_COLUMNS: usize = 4;

/// How many columns of `column` width the cheat sheet fits in `inner` with `gap` between
/// them, in the front end's unit: as many as fit, from one to four.
#[must_use]
pub fn help_column_count(inner: f32, column: f32, gap: f32) -> usize {
    let fit = ((inner + gap) / (column + gap)).floor();
    (1..=HELP_MAX_COLUMNS)
        .rev()
        .find(|&count| fit >= crate::scroll::float(count))
        .unwrap_or(1)
}

/// The `?` cheat sheet: every bound action by section, from the keymap in effect.
#[derive(Debug, Clone, PartialEq)]
pub struct Help {
    /// `Keyboard shortcuts`, semibold.
    pub title: Piece,
    /// code-review's version and how to rebind and close, beside the title or under it when
    /// narrow.
    pub note: Piece,
    /// The sections, in columns.
    pub columns: Vec<Vec<HelpSection>>,
    /// The sign at the sheet's foot while more of it follows below, such as
    /// `↓ more · j/k scroll`, with the keys that scroll it.
    pub more: Piece,
    /// The dimmed editor background over the window behind the sheet.
    pub backdrop: Hsla,
}

/// A section of the cheat sheet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpSection {
    /// Its title, in capitals, over a hairline.
    pub title: Piece,
    /// Its keys and what they do; help wraps rather than hiding its end.
    pub entries: Vec<HelpEntry>,
}

/// A line of the cheat sheet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpEntry {
    /// The keys, in the accent.
    pub keys: Piece,
    /// What they do.
    pub help: Piece,
}

/// The cheat sheet in `count` columns.
#[must_use]
pub fn help(model: &Model, palette: &Palette, count: usize) -> Help {
    let columns = keymap::columns(keymap::sheet(&model.settings.keymap), count)
        .into_iter()
        .map(|column| {
            column
                .into_iter()
                .map(|(group, entries): Section| HelpSection {
                    title: Piece::new(group.to_uppercase(), palette.dim),
                    entries: entries
                        .into_iter()
                        .map(|(keys, help)| HelpEntry {
                            keys: Piece::new(keys, palette.accent),
                            help: Piece::new(help, palette.text),
                        })
                        .collect(),
                })
                .collect()
        })
        .collect();
    let scroll = keymap::hints(&model.settings.keymap, Area::Overlay, |_| true)
        .into_iter()
        .find(|hint| hint.action == "SheetDown");
    let more = match scroll {
        Some(hint) => format!("↓ more · {} scroll", hint.keys),
        None => "↓ more".to_owned(),
    };
    Help {
        title: Piece::new("Keyboard shortcuts", palette.text).weighted(Weight::Semibold),
        // The version leads, so a sheet too narrow for the whole note still shows it.
        note: Piece::new(
            format!(
                "code-review {} · [keys] in config.toml rebinds · Esc closes",
                version()
            ),
            palette.faint,
        ),
        columns,
        more: Piece::new(more, palette.dim),
        backdrop: palette.background.alpha(0.6),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sheet takes as many columns as fit, never more than four or fewer than one.
    #[test]
    fn help_columns_fit_the_room() {
        // Columns of 26 with gaps of 2: four take 110.
        assert_eq!(help_column_count(110.0, 26.0, 2.0), 4);
        assert_eq!(help_column_count(109.0, 26.0, 2.0), 3);
        assert_eq!(help_column_count(26.0, 26.0, 2.0), 1);
        assert_eq!(help_column_count(10.0, 26.0, 2.0), 1);
        assert_eq!(help_column_count(10_000.0, 26.0, 2.0), 4);
    }
}
