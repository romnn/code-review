//! The bottom bars, the `/` bar and the `?` cheat sheet.
//!
//! The status line, the second row from the bottom, shows the selected hunk's place at the
//! code view's bottom-left corner and the last thing that happened at its right end; see
//! [`Status`].
//! The lower bottom bar shows code-review's version, then which revision shows and how fresh
//! it is at the left and the current mode's keys at the right, in rank order with `? keys` last
//! at the edge; before the review shows, only the key that quits, unless an overlay that takes
//! the keys is open.
//! Keys that cannot act now are dimmed, not removed, and a narrow window drops the version
//! first, then whole hints from the highest rank down, so the bar never shifts as the selection
//! changes.
//! [`bottom_bar`] lays the whole row out.

use std::time::{Duration, Instant, SystemTime};

use review_core::tree::NodeKind;
use review_core::{RefreshStep, Replay};

use super::display::cells;
use super::fit::{Cut, fit};
use super::palette::HunkTone;
use super::{Palette, Piece, Weight};
use crate::color::Hsla;
use crate::keymap::{self, Area, Section};
use crate::model::loading::{Activity, Progress};
use crate::model::sync::ago;
use crate::model::{
    Field, Message, Mode, Model, Phase, Quitting, Replaced, Step, SyncStep, Trust, plural,
};
use crate::scroll::{self, ease_out};
use crate::state;

/// How long the status line's tint lasts after a failure.
pub const FLASH: Duration = Duration::from_millis(450);

/// The braille spinner's frames, a tenth of a second each.
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// What separates the parts of the bottom bar's left side.
const SEPARATOR: &str = " · ";

/// A part of the bottom bar's left side.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SyncPart {
    /// What it says.
    piece: Piece,
    /// The first to make way when room runs out is the highest; 0 never does.
    rank: u8,
    /// The widest it says as time passes, when that is wider than what it says now.
    widest: Option<&'static str>,
    /// A complete label for narrow status bars.
    compact: Option<&'static str>,
}

/// The width of `parts` with separators between them, where `width` measures a text; with
/// `widest`, each part as wide as it gets as time passes.
fn parts_width(parts: &[SyncPart], widest: bool, width: impl Fn(&str) -> f32) -> f32 {
    parts
        .iter()
        .map(|part| match part.widest {
            Some(text) if widest => width(&part.piece.text).max(width(text)),
            _ => width(&part.piece.text),
        })
        .sum::<f32>()
        + width(SEPARATOR) * scroll::float(parts.len().saturating_sub(1))
}

/// The pieces of `parts`, with separators between them.
fn joined(parts: Vec<SyncPart>, palette: &Palette) -> Vec<Piece> {
    let mut pieces = Vec::new();
    for (index, SyncPart { piece, .. }) in parts.into_iter().enumerate() {
        if index > 0 {
            pieces.push(Piece::new(SEPARATOR, palette.faint));
        }
        pieces.push(piece);
    }
    pieces
}

/// The room of the lower bottom bar's row, in the front end's unit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BarRoom {
    /// The row's width for its left side, the divider and the hints: inside its padding and
    /// apart from the slack the front end keeps.
    pub row: f32,
    /// What of `row` the hints may take, which leaves the left side the room the front end
    /// keeps for it.
    pub hints: f32,
    /// The divider between the left side and the hints, with the space on either side of it;
    /// it shows only beside hints.
    pub divider: f32,
    /// The space between a hint's keys and its label.
    pub inner_gap: f32,
    /// The space between two hints.
    pub gap: f32,
}

/// The lower bottom bar as it shows in its room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BottomBar {
    /// The left side, as [`sync_label`] makes it in the room the hints leave, after
    /// code-review's version, such as `v0.0.5`, while the version fits too.
    pub label: Vec<Piece>,
    /// The hints that fit, in rank order with `? keys` last at the right end.
    pub hints: Vec<BarHint>,
}

/// The selected hunk's place among the hunks `j` and `k` step through, and that hunk: `hunk 4/9`;
/// `hunk –/9` in the whole file on a line no hunk changed; `9 hunks` in the tree, whose keys step
/// through files.
///
/// It shows while a diff with hunks is ready and neither a buffer of another file nor the page
/// viewer shows over it, which step through something else.
#[must_use]
pub fn hunk_place(model: &Model) -> Option<(String, Option<usize>)> {
    let count = model.rows.hunks.len();
    if count == 0 || !matches!(model.phase, Phase::Ready) || model.viewing_pages() {
        return None;
    }
    Some(match model.mode {
        Mode::Tree => (plural(count, "hunk"), None),
        Mode::Diff => match model.hunk() {
            Some(hunk) => (format!("hunk {}/{count}", hunk + 1), Some(hunk)),
            None => (format!("hunk –/{count}"), None),
        },
        Mode::Buffer => {
            let reviewed = model
                .selected
                .clone()
                .map(crate::model::buffer::Origin::Review);
            let buffer = model.buffer.as_ref()?;
            if reviewed.as_ref() != Some(&buffer.origin) {
                return None;
            }
            match model.buffer_hunk() {
                Some(hunk) => (format!("hunk {}/{count}", hunk + 1), Some(hunk)),
                None => (format!("hunk –/{count}"), None),
            }
        }
    })
}

/// [`hunk_place`] in the color of the hunk's review state as its bar shows it, or the open color
/// without a selected hunk, so one glance says where the reviewer is and what that hunk needs.
fn place_piece(model: &Model, palette: &Palette) -> Option<Piece> {
    let (text, hunk) = hunk_place(model)?;
    let tone = hunk.map_or(HunkTone::Open, |hunk| super::code::hunk_tone(model, hunk));
    let ink = palette.tree_ink(palette.hunk_solid(tone), palette.surface);
    Some(Piece::new(text, ink))
}

/// The lower bottom bar at `now` in `room`, where `width` measures a text.
///
/// The hints take what they fit in of `room.hints`, the left side what they leave.
/// The version makes way before anything else: it shows only while every hint and the whole
/// left side fit beside it, the time since the sync as wide as it gets, so it does not come
/// and go at a fixed width as that time grows.
#[must_use]
pub fn bottom_bar(
    model: &Model,
    palette: &Palette,
    now: SystemTime,
    room: BarRoom,
    width: impl Fn(&str) -> f32,
) -> BottomBar {
    let (hints, whole) = bar_hints(model, palette, room, &width);
    let budget = if hints.is_empty() {
        room.row
    } else {
        let taken = hints
            .iter()
            .map(|hint| width(&hint.keys.text) + room.inner_gap + width(&hint.label.text))
            .sum::<f32>()
            + room.gap * scroll::float(hints.len() - 1);
        room.row - room.divider - taken
    };
    let mut parts = sync_parts(model, palette, now);
    let version = Piece::new(version(), palette.faint);
    let fits =
        width(&version.text) + width(SEPARATOR) + parts_width(&parts, true, &width) <= budget;
    if whole && fits {
        parts.insert(
            0,
            SyncPart {
                piece: version,
                rank: 0,
                widest: None,
                compact: None,
            },
        );
    }
    BottomBar {
        label: fitted(parts, palette, budget, width),
        hints,
    }
}

/// The bottom bar's left side at `now`, with the parts that fit `budget` when `width` measures
/// a text, and ` · ` between them: the revision on screen and its head commit, a newer
/// revision waiting, and when the review last synced, or `live` for a review that follows the
/// working tree, or what a running fetch is doing, or for a moment that it failed; while the
/// review state is checked, how far that got.
///
/// When room runs out, the commit makes way first, then the time since the sync, then the
/// newer revision; the revision and what a fetch is doing stay, and while the review state is
/// checked, the revision makes way for how far that got. While a move status is present,
/// activity labels can make way for it.
#[must_use]
pub fn sync_label(
    model: &Model,
    palette: &Palette,
    now: SystemTime,
    budget: f32,
    width: impl Fn(&str) -> f32,
) -> Vec<Piece> {
    fitted(sync_parts(model, palette, now), palette, budget, width)
}

/// The pieces that fit `budget`, shortening compact labels before they make way.
fn fitted(
    mut parts: Vec<SyncPart>,
    palette: &Palette,
    budget: f32,
    width: impl Fn(&str) -> f32,
) -> Vec<Piece> {
    while parts_width(&parts, false, &width) > budget {
        if let Some(position) = parts
            .iter()
            .enumerate()
            .filter(|(_, part)| part.rank > 0 && part.compact.is_none())
            .max_by_key(|(_, part)| part.rank)
            .map(|(position, _)| position)
        {
            parts.remove(position);
            continue;
        }
        let mut shortened = false;
        for part in &mut parts {
            if let Some(compact) = part.compact.take() {
                part.piece.text = compact.to_owned();
                shortened = true;
            }
        }
        if !shortened {
            break;
        }
    }
    joined(parts, palette)
}

/// The parts of the bottom bar's left side at `now`, as [`sync_label`] describes them.
fn sync_parts(model: &Model, palette: &Palette, now: SystemTime) -> Vec<SyncPart> {
    let part = |piece: Piece, rank: u8| SyncPart {
        piece,
        rank,
        widest: None,
        compact: None,
    };
    let moves = model.move_status();
    let mut parts = Vec::new();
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
        // Another branch may be checked out by now, and nothing else names this one; what git
        // is busy with matters more where there is no room for both.
        if let Some(branch) = model
            .last_recorded()
            .and_then(|record| record.branch.as_ref())
        {
            parts.push(part(Piece::new(branch.clone(), palette.text), 1));
        }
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
        let rank = u8::from(moves.is_some());
        parts.push(SyncPart {
            compact: (moves.is_some() && matches!(activity, Activity::Checking(_)))
                .then_some("checking…"),
            ..part(activity_piece(model, activity, spinner, palette), rank)
        });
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
        // `just now` is as wide as the time since the sync gets, up to 999 days.
        parts.push(SyncPart {
            widest: Some("synced just now"),
            ..part(
                Piece::new(format!("synced {}", ago(synced, now)), palette.faint),
                2,
            )
        });
    }
    if let Some(status) = moves {
        parts.push(SyncPart {
            compact: Some(if status == "finding moves and copies…" {
                "finding moves…"
            } else {
                "moves unavailable"
            }),
            ..part(Piece::new(status, palette.dim), 0)
        });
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
    parts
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
                    Mode::Diff => match &model.rows.data {
                        Some(data) => data.marks(),
                        None => model.hunk().is_some(),
                    },
                    Mode::Tree => model
                        .rows
                        .data
                        .as_ref()
                        .is_none_or(crate::rows::DataRows::marks),
                }
        }
        // A data view has nothing to review or fold.
        "NextOpenHunk" | "ToggleFold" => !(model.mode == Mode::Diff && model.shows_data()),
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

/// The hints of the bottom bar that fit `room.hints`, in rank order, where `width` measures a
/// text, and whether every hint fit.
///
/// When room is short, the highest-ranked hints make way whole; which hints show depends only
/// on the mode, the diff style's name and the room, so nothing moves as the selection changes.
fn bar_hints(
    model: &Model,
    palette: &Palette,
    room: BarRoom,
    width: impl Fn(&str) -> f32,
) -> (Vec<BarHint>, bool) {
    let area = model.area();
    // Before the review shows, only quitting works, except in an overlay opened meanwhile, such
    // as the settings, which takes the keys.
    if !matches!(model.phase, Phase::Ready) && model.overlay.is_none() {
        let quit = quit_hint(model, palette, area);
        let fits = quit.as_ref().is_none_or(|hint| {
            width(&hint.keys.text) + room.inner_gap + width(&hint.label.text) <= room.hints
        });
        return (quit.filter(|_| fits).into_iter().collect(), fits);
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
    // In scroll mode, `j` and `k` scroll a line, and in a data view they step its entries.
    if area == Area::Diff && model.scroll_mode {
        for hint in hints.iter_mut().filter(|hint| hint.action == "NextHunk") {
            hint.label = "scroll";
        }
    } else if area == Area::Diff && model.shows_data() {
        for hint in hints.iter_mut().filter(|hint| hint.action == "NextHunk") {
            hint.label = "entry";
        }
    }
    // `S` says which diff style shows, the one it moves on from; `f` says which view it
    // switches to, since `=` already says `file`.
    let style = model.look().style.name.clone();
    let label = |hint: &keymap::Hint| match hint.action {
        "ToggleDiffStyle" => style.clone(),
        // A PDF is one unit, whatever page shows.
        "ToggleApprove" if model.approves_pdf() => "approve PDF".to_owned(),
        "ToggleApprove" if area == Area::Diff && model.shows_packages() => {
            "approve file".to_owned()
        }
        // A data view approves every change it shows whole, whichever entry is selected.
        "ToggleApprove" if area == Area::Diff && model.shows_data() => {
            "approve shown changes".to_owned()
        }
        "ToggleView" => match model.look().view {
            crate::config::DiffView::File => "hunks".to_owned(),
            crate::config::DiffView::Hunks => "whole file".to_owned(),
        },
        _ => hint.label.to_owned(),
    };
    let kept = keymap::fit(
        &hints,
        room.hints,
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
    (shown, whole)
}

/// code-review's version, such as `v0.0.5`.
///
/// Every crate of the workspace takes the workspace's version, so this is the version of the
/// `cr` binary that users install, which `cr --version` prints too.
fn version() -> String {
    format!("v{}", env!("CARGO_PKG_VERSION"))
}

/// The status line, the row above the lower bottom bar, from the code view's left edge to the
/// row's end; under the files pane the row shows nothing.
///
/// It is fitted once to the room the front end passes ([`StatusRoom`]), its text measured as
/// the front end draws it, and its pieces and their places come back final: the selected
/// hunk's place at the code view's bottom-left corner, and at the row's right end the status,
/// then the newer revision.
/// Where the row runs short, its parts make way by one list of ranks, the last first:
///
/// 1. what work does or where the review stands, cut at its end;
/// 2. any message but a refusal or a failure, cut at its end;
/// 3. the newer revision, dropped whole, so its number and key never show cut;
/// 4. a refusal or a failure, which the reviewer must see, the last said first, cut at its end;
/// 5. the selected hunk's place, never cut: what follows it is dropped instead.
#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    /// The selected hunk's place, at the row's start, if it shows.
    pub place: Option<Piece>,
    /// The messages, a failure in the error color, and what follows them, with a separator
    /// between each two.
    pub text: Vec<Piece>,
    /// Where [`Self::text`] starts, from the row's start, so it ends at the newer revision or
    /// at the row's end.
    pub text_at: f32,
    /// The line's background: the surface, or the error color fading out after a failure.
    pub background: Hsla,
    /// A newer revision, such as `revision 3 available · R switches`, on the accent.
    pub newer: Option<Notice>,
    /// How far the row shows the messages: how many were said before the first refusal or
    /// failure that it leaves out or cuts behind another, which the reviewer has yet to see.
    pub said: u64,
}

/// A label on a solid background, at its place in its row.
#[derive(Debug, Clone, PartialEq)]
pub struct Notice {
    /// The label.
    pub text: Piece,
    /// Its background.
    pub background: Hsla,
    /// Where it starts, from the row's start.
    pub at: f32,
}

/// The room of the status line, in the front end's unit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StatusRoom {
    /// The row from the code view's left edge to the row's end, inside its padding.
    pub budget: f32,
    /// The gap between the place, the status and the newer revision.
    pub gap: f32,
    /// What the newer revision takes beyond its text: its padding.
    pub notice: f32,
}

impl StatusRoom {
    /// Room for all of the status line, in cells, as scripts and tests read it.
    pub const WHOLE: Self = Self {
        budget: f32::MAX,
        gap: 2.0,
        notice: 2.0,
    };
}

/// Where a part of the status line stands in keeping its place: where the row runs short, the
/// part of the last rank makes way first; see [`Status`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    /// The selected hunk's place.
    Place,
    /// A refusal or a failure, which the reviewer must see.
    Owed,
    /// The newer revision.
    Notice,
    /// Any other message.
    Message,
    /// What work does, or where the review stands, after the messages.
    After,
}

/// A part of the status line, and its rank.
type Part = super::fit::Part<Rank>;

/// The status line at `now` fitted to `room`, each of its pieces measured by `width` as the
/// front end draws it; see [`Status`].
///
/// The status is what was said of what happened ([`Model::said`]), followed by a state, which
/// is read from the model as it is now: what the app waits for to quit, or else what the work
/// the reviewer started does once it lasts (see the `loading` module), or without work and a
/// failure where the review stands (see [`standing`]).
#[must_use]
pub fn status(
    model: &Model,
    palette: &Palette,
    now: Instant,
    room: StatusRoom,
    width: impl Fn(&Piece) -> f32,
) -> Status {
    let width: &dyn Fn(&Piece) -> f32 = &width;
    let failed_at = last_failure(model);
    let failing = failed_at
        .map(|at| 1.0 - ease_out(now.duration_since(at).as_secs_f32() / FLASH.as_secs_f32()));
    let part = |text: String, color, rank| Part::new(Piece::new(text, color), rank, width);
    let mut parts: Vec<Part> = place_piece(model, palette)
        .map(|place| Part::new(place, Rank::Place, width))
        .into_iter()
        .collect();
    parts.extend(model.said().map(|said| {
        let color = match said.failed_at() {
            Some(_) => palette.error,
            None => palette.dim,
        };
        let rank = if said.owed() {
            Rank::Owed
        } else {
            Rank::Message
        };
        part(said.text().to_owned(), color, rank)
    }));
    let after = match (model.quitting_for(), model.shown_progress()) {
        (Some(waits), _) => Some(waits),
        (None, Some(progress)) => Some(progress_label(model, progress)),
        (None, None) if failed_at.is_some() || model.quitting != Quitting::No => None,
        (None, None) => standing(model),
    };
    parts.extend(after.map(|after| part(after, palette.dim, Rank::After)));
    if let Some(newer) = model.snapshot.as_ref().and_then(state::Snapshot::newer) {
        parts.push(part(
            format!("revision {newer} available · R switches"),
            palette.background,
            Rank::Notice,
        ));
    }
    let separator = Piece::new(SEPARATOR, palette.faint);
    let apart = width(&separator);
    fit(
        &mut parts,
        width,
        |rank| match rank {
            Rank::Place | Rank::Notice => Cut::Drop,
            Rank::Owed | Rank::Message | Rank::After => Cut::End,
        },
        |parts| status_widths(parts, room, apart).total - room.budget,
    );
    let Widths { text, notice, .. } = status_widths(&parts, room, apart);
    let notice_at = room.budget - notice;
    let text_end = if notice > 0.0 {
        notice_at - room.gap
    } else {
        room.budget
    };
    let mut owed = parts.iter().filter(|part| part.rank == Rank::Owed);
    let unseen =
        model
            .said()
            .filter(|said| said.owed())
            .enumerate()
            .find(|(index, said)| match owed.next() {
                // The first may be longer than any row, so its start has to do.
                Some(part) => *index > 0 && part.piece.text != said.text(),
                None => true,
            });
    let said = unseen.map_or(model.said_count(), |(_, said)| said.nth());
    let mut pieces: Vec<Piece> = Vec::new();
    let mut newer = None;
    // The place shows whole or, on a row too narrow even for it, not at all.
    let mut place = None;
    for Part { piece, rank, .. } in parts {
        match rank {
            Rank::Place => place = Some(piece),
            Rank::Notice => {
                newer = Some(Notice {
                    text: piece,
                    background: palette.accent,
                    at: notice_at,
                });
            }
            Rank::Owed | Rank::Message | Rank::After => {
                if !pieces.is_empty() {
                    pieces.push(separator.clone());
                }
                pieces.push(piece);
            }
        }
    }
    Status {
        place,
        text: pieces,
        text_at: text_end - text,
        background: match failing {
            Some(glow) => palette.error.alpha(0.25 * glow.max(0.0)),
            None => palette.surface,
        },
        newer,
        said,
    }
}

/// What the status line says at `now` with room for all of it, as one text, as scripts and
/// tests read it.
#[must_use]
pub fn status_text(model: &Model, palette: &Palette, now: Instant) -> String {
    status(model, palette, now, StatusRoom::WHOLE, cells)
        .text
        .into_iter()
        .map(|piece| piece.text)
        .collect()
}

/// The widths the parts of the status line take.
struct Widths {
    /// The whole row's, with the gaps between its sides.
    total: f32,
    /// The status's, with the separators between its parts.
    text: f32,
    /// The newer revision's, with its padding, or zero.
    notice: f32,
}

/// The widths `parts` take in `room`: the place, the status and the newer revision, with a gap
/// between each two that show, and a separator `apart` wide between the parts of the status.
fn status_widths(parts: &[Part], room: StatusRoom, apart: f32) -> Widths {
    let mut place = 0.0;
    let mut text = 0.0;
    let mut notice = 0.0;
    for part in parts {
        match part.rank {
            Rank::Place => place = part.width,
            Rank::Notice => notice = part.width + room.notice,
            Rank::Owed | Rank::Message | Rank::After => {
                let gap = if text > 0.0 { apart } else { 0.0 };
                text += gap + part.width;
            }
        }
    }
    let sides = [place, text, notice]
        .into_iter()
        .filter(|&width| width > 0.0)
        .count();
    Widths {
        total: place + text + notice + room.gap * scroll::float(sides.saturating_sub(1)),
        text,
        notice,
    }
}

/// Which match a search is on, such as `Match 11/12`, once its bar, which counts them, closed; or
/// else how many hunks are reviewed, such as `20/302 hunks`, while the files pane, whose meters
/// count them, is hidden. Nothing until the review state is verified, as no count is known before.
fn standing(model: &Model) -> Option<String> {
    model.view()?;
    if let Some(find) = model.search_of(model.mode).filter(|find| !find.editing)
        && let Some(current) = model.current_match_of(model.mode)
    {
        return Some(format!("Match {}/{}", current + 1, find.matches.len()));
    }
    (!model.sidebar_shown()).then(|| {
        let (reviewed, total) = model.totals();
        format!("{reviewed}/{}", plural(total, "hunk"))
    })
}

/// What the status line says the work the reviewer started does.
fn progress_label(model: &Model, progress: Progress) -> String {
    let label = match progress {
        Progress::Opening => "Opening…",
        Progress::Checking => model.opening_waits().unwrap_or("Checking…"),
        Progress::Fetching => "Fetching…",
        Progress::ApprovingCommitted => "Approving…",
        Progress::Deciding { granting: true } => "Granting trust…",
        Progress::Deciding { granting: false } => "Revoking trust…",
        Progress::CheckingDisk => "Checking the disk…",
        Progress::LookingUpDefinition => "Finding the definition…",
        Progress::Capturing => "Refreshing…",
        Progress::OpeningFile(_) => {
            return format!("Opening {}…", model.opening_path().unwrap_or_default());
        }
        Progress::ReadingData => {
            let path = model.selected.as_deref().unwrap_or_default();
            let name = path.rsplit('/').next().unwrap_or(path);
            return format!("Reading {name}…");
        }
    };
    label.to_owned()
}

/// Whether the status line's failure tint is still fading at `now`, so the front end keeps
/// drawing frames.
#[must_use]
pub fn flashing(model: &Model, now: Instant) -> bool {
    last_failure(model).is_some_and(|at| now.duration_since(at) < FLASH)
}

/// When the last failure the status line shows was reported.
fn last_failure(model: &Model) -> Option<Instant> {
    model.said().filter_map(Message::failed_at).max()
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
        let count = match model.current_match_of(model.mode) {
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
    /// How to rebind and close, beside the title or under it when narrow.
    pub note: Piece,
    /// code-review's version, such as `code-review v0.0.5`, faint, on a row of its own under
    /// the title and the note.
    pub version: Piece,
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
        note: Piece::new("[keys] in config.toml rebinds · Esc closes", palette.faint),
        version: Piece::new(format!("code-review {}", version()), palette.faint),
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
