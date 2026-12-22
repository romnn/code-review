//! The selected data file's data view: its changes by path in place of its text (ADR 17).
//!
//! The reviewer turns it on for a JSON, TOML or YAML file whose both versions are regular files,
//! and off again, with `d`; that choice stands for that file, by display path, for the session.
//! A template, such as a Helm chart's `templates/deployment.yaml`, has none, since its text is
//! YAML only once it is rendered.
//! A `Cargo.lock`'s data view lists its packages' changes rather than its paths, whose array
//! indices are positions, and it is on until the reviewer turns it off, since a lockfile's text
//! is noise: in the hunks view in place of the text, and in the file view above it.
//! While it is on, a job reads both versions in the background and compares them by path, or by
//! package, keyed by their blobs and what the file's name says to compare them as, as a PDF's
//! read is keyed by its blobs (see the `pages` module): one job reads at a time, and one result
//! is kept, for the pair read last.
//! Two files with the same blobs compared otherwise never share a result.
//! A result lands only while its pair is still the one the selected file shows, and shows with
//! the next frame, as anything that replaces the rows does (ADR 13); until then the text shows.
//! A job whose pair the selected file no longer shows stops before it reads and before it
//! compares, and lands nothing.
//!
//! Its rows belong to no hunk: the review keys act on every unit of the file the view shows
//! whole, as the engine finds them against the versions read and the edits that show, and the
//! others follow the entries, where Enter shows a unit's hunk in the text, as it shows the
//! selected entry's.
//! A lockfile's packages show no unit whole, since a package's checksum and dependencies stay
//! folded, so there the review keys show the text instead, where they mark; the cursor moves
//! from the packages into the text below them in the file view, and back.
//! `K` hides the key reorders, for that file, for the session, and the units that make them
//! then need the text.
//! The moves between the same two containers show as one summary, folded until Enter on it
//! shows its moves; what is expanded is kept for the session, for each file's pair it was
//! expanded in.
//! A document the comparison cannot read exactly shows its text, under a line that says why.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use review_core::analysis::Unit;
use review_core::structure::{
    DataFormat, LockfileDiff, PackageChange, StructuralDiff, diff_cargo_lock, diff_json, diff_toml,
    diff_yaml,
};
use review_core::syntax::Language;
use review_core::{Changes, Collapse, LineBytes, Review, Side, Standing, UnitId, UnitsShown};

use super::compare::{Pair, Running, read};
use super::cursor::On;
use super::effects::{Because, Outcome, Subject};
use super::pool::Lane;
use super::presented::Refusal;
use super::{Mode, Model};
use crate::images::Encoded;
use crate::rows::{self, DataEntry, DataShows, DataStop, DataView, EntryKind, Spot, TextOnly};

/// What a data view shows of a pair, once its versions are read.
#[derive(Debug, Clone)]
enum Structured {
    /// The changes by path.
    Entries(Arc<Compared>),
    /// A lockfile's changes by package.
    Packages(Arc<LockfileDiff>),
    /// Why the data cannot show, such as `the new version has a comment at line 3`.
    Fallback(String),
}

/// A pair's versions compared by path: the entries that show, and what approving from them is
/// checked against.
#[derive(Debug)]
struct Compared {
    entries: Arc<Vec<DataEntry>>,
    old: String,
    new: String,
    diff: StructuralDiff,
}

/// What a data view reads: a file's blobs and how it compares them.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DataPair {
    blobs: Pair,
    compares: Compares,
}

/// How a data view compares a file's versions, as its name says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Compares {
    /// By path, in a format.
    Paths(DataFormat),
    /// A `Cargo.lock`, by package.
    Packages,
}

/// A pair, with what reading and comparing its versions found.
#[derive(Debug)]
pub struct DataRead {
    pair: DataPair,
    shows: Structured,
}

#[cfg(test)]
impl DataRead {
    /// Lets a test supply value rows for an entry before the read is published.
    pub(super) fn entries_mut(&mut self) -> &mut [DataEntry] {
        let Structured::Entries(compared) = &mut self.shows else {
            panic!("the fixture must have structured entries");
        };
        let compared = Arc::get_mut(compared).unwrap();
        Arc::get_mut(&mut compared.entries).unwrap()
    }
}

/// What the selected file's data view does, for QA mode's `state`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataState {
    /// Its versions are being read, while the text shows.
    Reading,
    /// Its changes by path show.
    Shown {
        /// How many entries there are, summaries of moves among them.
        entries: usize,
        /// How many of them are moves.
        moves: usize,
        /// The selected entry.
        entry: usize,
        /// The selected entry's path, when there is one.
        pointer: Option<String>,
        /// How many of the file's units have a change only the text shows.
        text_only: usize,
    },
    /// Its text shows, under why the data cannot.
    Fallback(String),
}

/// The selected file's data view, and the job that reads it.
#[derive(Debug, Default)]
pub(super) struct Data {
    /// Whether the reviewer turned each file's data view on or off, by display path, for the
    /// session; a file without a choice shows it only when it is a lockfile.
    chosen: HashMap<String, bool>,
    /// The pair the selected file's data view shows, while it is on.
    wanted: Option<DataPair>,
    /// The pair read last, and what reading it found.
    read: Option<DataRead>,
    /// A read that landed for the pair wanted, which shows with the next frame.
    arrived: Option<DataRead>,
    /// The job that reads a pair now.
    reading: Option<Running<DataPair>>,
    /// The selected entry.
    pub(super) entry: usize,
    /// The summaries of moves the reviewer expanded, by the display path of their file, for the
    /// session: one entry per file, for the pair it was last expanded in.
    expanded: HashMap<String, Expanded>,
    /// The files whose key reorders the reviewer hid, by display path, for the session.
    orders_hidden: HashSet<String>,
    /// Count of [`Model::data_view`] computations in tests to guard against duplicate UI-thread
    /// builds.
    #[cfg(test)]
    pub(super) view_builds: std::cell::Cell<usize>,
}

/// The summaries of moves expanded in one pair's data view, by entry.
#[derive(Debug)]
struct Expanded {
    pair: DataPair,
    summaries: HashSet<usize>,
}

/// The data-view inputs that affect a single file's laid-out rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DataLayoutKey {
    wanted: Option<DataPair>,
    entries: bool,
    orders_hidden: bool,
    expanded: HashSet<usize>,
}

impl DataLayoutKey {
    /// Whether this data view replaces the file's text with structured entries (which always
    /// wrap).
    pub(super) fn is_entries(&self) -> bool {
        self.entries
    }
}

impl Data {
    /// Whether a job reads a pair now.
    pub(super) fn busy(&self) -> bool {
        self.reading.is_some()
    }

    /// Whether the ready data view replaces the file's text with structured entries (O(1)).
    pub(super) fn shows_entries(&self) -> bool {
        matches!(
            self.shown(),
            Some(Structured::Entries(_) | Structured::Packages(_))
        )
    }

    /// The data-view state affecting `path`'s rows, or `None` when no data view is ready for it.
    pub(super) fn layout_key(&self, path: &str) -> Option<DataLayoutKey> {
        let shown = self.shown()?;
        Some(DataLayoutKey {
            wanted: self.wanted.clone(),
            entries: !matches!(shown, Structured::Fallback(_)),
            orders_hidden: self.orders_hidden.contains(path),
            expanded: self.expanded(path),
        })
    }

    /// Selects the first data-view entry when a data view shows.
    pub(super) fn select_first_entry(&mut self, rows: &rows::Layout) {
        if let Some(first) = rows.data.as_ref().and_then(|data| data.stops.first()) {
            self.entry = first.entry;
        }
    }

    /// Notes that the job reading a pair ended, whether or not what it found lands.
    pub(super) fn ended(&mut self) {
        self.reading = None;
    }

    /// Whether a read waits to show with the next frame.
    pub(super) fn waits(&self) -> bool {
        self.arrived.is_some()
    }

    /// Whether `pair` was read, or its read waits to show.
    fn holds(&self, pair: &DataPair) -> bool {
        [&self.read, &self.arrived]
            .into_iter()
            .flatten()
            .any(|read| read.pair == *pair)
    }

    /// What was read for the pair wanted, once it shows.
    fn shown(&self) -> Option<&Structured> {
        let read = self.read.as_ref()?;
        (self.wanted.as_ref() == Some(&read.pair)).then_some(&read.shows)
    }

    /// The summaries of moves expanded in the pair wanted, the data view of `path`.
    fn expanded(&self, path: &str) -> HashSet<usize> {
        self.expanded
            .get(path)
            .filter(|expanded| self.wanted.as_ref() == Some(&expanded.pair))
            .map(|expanded| expanded.summaries.clone())
            .unwrap_or_default()
    }
}

impl Model {
    /// Whether the diff's keys act on a data view's entry: always while its entries take the
    /// place of the file's text, and while the cursor is on them where they preface it, as a
    /// lockfile's packages do in the file view.
    #[must_use]
    pub fn shows_data(&self) -> bool {
        self.rows
            .data
            .as_ref()
            .is_some_and(|data| data.replace_text() || matches!(self.cursor.on, On::Entry))
    }

    /// Whether a data view's entries take the place of the file's text, so no hunk shows.
    #[must_use]
    pub fn data_replaces_text(&self) -> bool {
        self.rows
            .data
            .as_ref()
            .is_some_and(rows::DataRows::replace_text)
    }

    /// Whether some of the entries that preface the file's text show on screen.
    pub(super) fn preface_shows(&self) -> bool {
        let Some(data) = self.rows.data.as_ref() else {
            return false;
        };
        let (Some(first), Some(end)) = (data.stops.first(), data.end) else {
            return false;
        };
        let rows = self.rows.first_on_screen(first.row)..self.rows.first_on_screen(end);
        crate::scroll::shows(&rows, self.diff_scroll.offset(), self.grid().viewports.diff)
    }

    /// What the selected file's data view does, while it is on.
    #[must_use]
    pub fn data_state(&self) -> Option<DataState> {
        self.data.wanted.as_ref()?;
        Some(match self.data.shown() {
            Some(Structured::Fallback(why)) => DataState::Fallback(why.clone()),
            Some(Structured::Entries(compared)) if self.shows_data() => DataState::Shown {
                entries: compared.entries.len(),
                moves: compared
                    .entries
                    .iter()
                    .filter(|entry| entry.kind == EntryKind::Moved && !entry.summarizes())
                    .count(),
                entry: self.data.entry,
                pointer: compared
                    .entries
                    .get(self.data.entry)
                    .map(|entry| entry.pointer.clone()),
                text_only: self.text_only_count(),
            },
            Some(Structured::Packages(lockfile)) if self.shows_data() => DataState::Shown {
                entries: lockfile.packages.len(),
                moves: 0,
                entry: self.data.entry,
                pointer: None,
                text_only: self.text_only_count(),
            },
            _ => DataState::Reading,
        })
    }

    /// Why the selected file's data view shows its text instead, while it does.
    #[must_use]
    pub fn data_fallback(&self) -> Option<&str> {
        match self.data.shown()? {
            Structured::Fallback(why) => Some(why),
            Structured::Entries(_) | Structured::Packages(_) => None,
        }
    }

    /// How many units the data view leaves to the text, while it shows.
    fn text_only_count(&self) -> usize {
        self.rows
            .data
            .as_ref()
            .map_or(0, |data| data.text_only.len())
    }

    /// The screen rows of the selected entry, while a data view shows.
    #[must_use]
    pub fn entry_screen_rows(&self) -> Option<Range<usize>> {
        self.rows.entry_screen_rows(self.data.entry)
    }

    /// Whether the selected file's data view waits for its versions to be read.
    pub(crate) fn reading_data(&self) -> bool {
        self.data.wanted.is_some() && self.data.shown().is_none()
    }

    /// The first key of `ToggleData` in the diff, as the status line names keys.
    fn data_key(&self) -> String {
        self.action_key("ToggleData", "d")
    }

    /// The first key of `action` in the diff, as the status line names keys, or `fallback`
    /// when it has none.
    fn action_key(&self, action: &str, fallback: &str) -> String {
        self.settings
            .keymap
            .iter()
            .find(|binding| binding.action == action && binding.area == crate::keymap::Area::Diff)
            .and_then(|binding| binding.keys.first())
            .map_or_else(
                || crate::keymap::display(fallback),
                |key| crate::keymap::display(key),
            )
    }

    /// Whether the data view of the file at `path` is on: as the reviewer last chose for it,
    /// else only for a lockfile.
    fn data_on(&self, path: &str) -> bool {
        self.data
            .chosen
            .get(path)
            .copied()
            .unwrap_or_else(|| compares(path) == Ok(Compares::Packages))
    }

    /// Follows the pair the selected file's data view shows in `view`, as its rows are laid
    /// out, and starts reading it unless it is read or another pair is being read.
    pub(super) fn follow_data(&mut self, view: &rows::Source<'_>) {
        let wanted = self
            .diff_file()
            .filter(|&path| self.data_on(path))
            .and_then(|path| data_pair(view, path).ok());
        if wanted != self.data.wanted {
            // The selection stays with the pair read last, for when the reviewer comes back to
            // it, such as with `d` after Enter showed an entry's text.
            let read = self.data.read.as_ref().map(|read| &read.pair);
            if wanted.is_some() && wanted.as_ref() != read {
                self.data.entry = 0;
            }
            self.data.wanted = wanted;
            if let Some(running) = &self.data.reading {
                running.follow(|pair| self.data.wanted.as_ref() == Some(pair));
            }
            if self
                .data
                .arrived
                .as_ref()
                .is_some_and(|arrived| self.data.wanted.as_ref() != Some(&arrived.pair))
            {
                self.data.arrived = None;
            }
        }
        self.read_wanted_data();
    }

    /// Starts reading the pair the data view shows, unless it is read or a job reads another.
    fn read_wanted_data(&mut self) {
        let Some(pair) = self.data.wanted.clone() else {
            return;
        };
        if self.data.reading.is_some() || self.data.holds(&pair) {
            return;
        }
        let (running, still) = Running::start(&pair);
        self.data.reading = Some(running);
        // Keyed by blobs, whose content never changes, so it lands whatever shows meanwhile and
        // `data_read` decides whether it still applies.
        self.spawn_with(
            Lane::Selected,
            Subject::Always(Because::Content),
            move |parts| {
                let shows = read_data(&parts.review, &pair, &|| still.wanted());
                Outcome::DataRead(shows.map(|shows| Box::new(DataRead { pair, shows })))
            },
        );
    }

    /// Takes in what a job's read found, if it ran to its end: keeps it to show with the next
    /// frame while its pair is the one shown, and starts the pair shown now.
    pub(super) fn data_read(&mut self, read: Option<DataRead>) {
        if let Some(read) = read
            && self.data.wanted.as_ref() == Some(&read.pair)
        {
            self.data.arrived = Some(read);
        }
        self.read_wanted_data();
    }

    /// Shows the read that waits for the next frame, while its pair is still the one shown:
    /// the changes by path from their first entry, the place in the text kept for `d`.
    pub(super) fn show_arrived_data(&mut self) {
        let Some(arrived) = self.data.arrived.take() else {
            return;
        };
        if self.data.wanted.as_ref() != Some(&arrived.pair) {
            return;
        }
        let text = !self.shows_data();
        if text {
            self.remember_place();
        }
        self.data.read = Some(arrived);
        self.data.entry = 0;
        if text {
            self.pending_nav
                .set_landing(super::selected::ViewLanding::DataTop { reveal: false });
        }
        self.rebuild();
    }

    /// What the selected file's data view shows, for the rows of `path` in `view`.
    pub(super) fn data_view(&self, view: &rows::Source<'_>, path: &str) -> Option<DataView> {
        #[cfg(test)]
        self.data.view_builds.set(self.data.view_builds.get() + 1);
        let shows = match self.data.shown()? {
            Structured::Entries(compared) => {
                let shown = self.data_units(view, path, compared);
                let text_only = shown
                    .text_only
                    .iter()
                    .map(|&unit| TextOnly {
                        unit,
                        lines: view.location(unit).map_or_else(
                            |_| String::new(),
                            |at| {
                                if at.end_line > at.line {
                                    format!("L{}–{}", at.line, at.end_line)
                                } else {
                                    format!("L{}", at.line)
                                }
                            },
                        ),
                        // A mark still saving decides before the saved standing.
                        open: self
                            .pending
                            .get(&unit)
                            .map(|&verdict| crate::state::pending_standing(verdict))
                            .or_else(|| view.review().and_then(|review| review.standing(unit).ok()))
                            .is_none_or(Standing::needs_review),
                    })
                    .collect();
                let hidden = self.data.orders_hidden.contains(path).then(|| {
                    let count = compared
                        .entries
                        .iter()
                        .filter(|entry| entry.kind == EntryKind::KeyOrder)
                        .count();
                    format!(
                        "{} hidden · {} shows them",
                        super::plural(count, "key reorder"),
                        self.action_key("ToggleKeyOrder", "shift-k")
                    )
                });
                DataShows::Entries {
                    entries: Arc::clone(&compared.entries),
                    expanded: self.data.expanded(path),
                    hidden,
                    whole: shown.whole,
                    text_only,
                }
            }
            Structured::Packages(lockfile) => DataShows::Packages {
                lockfile: Arc::clone(lockfile),
                outside: units_outside(view, path, lockfile),
            },
            Structured::Fallback(why) => DataShows::Fallback(format!(
                "No data view: {why} · {} hides this",
                self.data_key()
            )),
        };
        Some(DataView {
            path: path.to_owned(),
            shows,
        })
    }

    /// The units of the file at `path` in `view` that its data view, `compared`, shows whole,
    /// and the others: its key reorders, while hidden, show nothing, so the units that make
    /// them need the text.
    /// Folded moves count as shown here; marking waits until they are expanded.
    fn data_units(&self, view: &Changes<'_>, path: &str, compared: &Compared) -> UnitsShown {
        let hide_orders = self.data.orders_hidden.contains(path);
        view.units_shown(
            path,
            &compared.old,
            &compared.new,
            &compared.diff,
            &|edit| {
                !(hide_orders
                    && matches!(
                        compared.diff.edits.get(edit),
                        Some(review_core::structure::DataEdit::KeyOrder { .. })
                    ))
            },
        )
    }

    /// `K`: hides the selected data view's key reorders, which then keep the units that make
    /// them open, or shows them again; for that file, for the session.
    pub(super) fn toggle_key_order(&mut self) {
        let Some(path) = self
            .diff_file()
            .filter(|_| self.shows_data())
            .map(str::to_owned)
        else {
            self.set_status("Only a data view shows key reorders.");
            return;
        };
        let hidden = if self.data.orders_hidden.remove(&path) {
            false
        } else {
            self.data.orders_hidden.insert(path);
            true
        };
        self.rebuild_in_place();
        // The selection moves to the first entry that shows, since a hidden one has no row.
        if self.selected_layout.has_active() {
            self.pending_nav.mark_select_first_entry();
        } else {
            self.data.select_first_entry(&self.rows);
        }
        self.set_status(if hidden {
            "Key reorders hidden: the hunks that make them show only in the text view."
        } else {
            "Key reorders show."
        });
    }

    /// `d`: shows the selected JSON, TOML or YAML file's changes by path in place of its text,
    /// or its text again at the place it was left, or says why it has no data view.
    pub(super) fn toggle_data(&mut self) {
        let path = match self.data_target() {
            Ok(path) => path,
            Err(why) => {
                self.set_status(why);
                return;
            }
        };
        if self.data_on(&path) {
            self.data.chosen.insert(path, false);
            if self.shows_data() {
                self.show_selected(super::selected::Destination::ReturnToText);
            } else {
                self.rebuild_in_place();
            }
            return;
        }
        // The place in the text, where `d` comes back to.
        self.remember_place();
        self.data.chosen.insert(path, true);
        self.pending_nav
            .set_landing(super::selected::ViewLanding::DataTop { reveal: true });
        self.rebuild();
    }

    /// Scrolls the selected entry into view at once, as a hunk shows when the text shows.
    pub(super) fn reveal_entry(&mut self) {
        let Some(target) = self
            .entry_screen_rows()
            .and_then(|rows| self.stop_target(&rows, self.diff_scroll.offset()))
        else {
            return;
        };
        let viewport = self.grid().viewports.diff;
        self.diff_scroll.jump(crate::frame::clamp(
            target,
            self.scroll_rows(crate::frame::List::Diff),
            viewport,
        ));
    }

    /// The file `d` turns the data view on or off for: the shown file, when it has one.
    fn data_target(&self) -> Result<String, &'static str> {
        if self.folder.is_some() && self.diff_file().is_none() {
            return Err(
                "A folder's diff has no data view: open one of its JSON, TOML or YAML files.",
            );
        }
        let path = self.diff_file().ok_or(NOT_DATA)?;
        let laid = self.laid_out().ok_or(NOT_DATA)?;
        let view = laid.source().ok_or(NOT_DATA)?;
        data_pair(&view, path)?;
        Ok(path.to_owned())
    }

    /// `j` and `k` in a data view: the next or previous entry that shows, a folded summary of
    /// moves standing for its moves.
    pub(super) fn step_entry(&mut self, forward: bool) {
        let stops = self.entry_stops();
        let here = stops.partition_point(|stop| stop.entry < self.data.entry);
        let next = if forward {
            let after = if stops.get(here).map(|stop| stop.entry) == Some(self.data.entry) {
                here + 1
            } else {
                here
            };
            stops.get(after)
        } else {
            here.checked_sub(1).and_then(|before| stops.get(before))
        };
        let (next, none) = (next.map(|stop| stop.entry), stops.is_empty());
        match next {
            Some(next) => self.select_entry(next),
            // Past the entries that preface the text, its hunks follow.
            None if forward && !self.data_replaces_text() => self.step_hunk(true),
            None if none => {
                self.set_status("The data is the same: there is no entry.");
            }
            None => self.set_status(if forward {
                "This is the last entry."
            } else {
                "This is the first entry."
            }),
        }
    }

    /// The entries that show in the data view, in order: all but the moves a folded summary
    /// holds.
    fn entry_stops(&self) -> &[DataStop] {
        self.rows
            .data
            .as_ref()
            .map(|data| data.stops.as_slice())
            .unwrap_or_default()
    }

    /// Selects entry `entry` of the data view, or the last that shows before it, such as the
    /// last of all for `usize::MAX`, and scrolls it into view as a hunk scrolls.
    pub(super) fn select_entry(&mut self, entry: usize) {
        let stops = self.entry_stops();
        let Some(shown) = stops
            .get(
                stops
                    .partition_point(|stop| stop.entry <= entry)
                    .saturating_sub(1),
            )
            .map(|stop| stop.entry)
        else {
            return;
        };
        self.data.entry = shown;
        self.take_entry_cursor();
        self.drop_list_selection();
        if let Some(target) = self
            .entry_screen_rows()
            .and_then(|rows| self.stop_target(&rows, self.diff_scroll.target()))
        {
            self.ease_diff_to(target);
        }
    }

    /// The zero-based line of the new version the selected entry starts at, while a data view
    /// shows; none for a removal.
    pub(super) fn entry_head_line(&self) -> Option<usize> {
        let entry = self.data_entries()?.get(self.data.entry)?;
        Some(entry.new.as_ref()?.lines.start)
    }

    /// Selects entry `entry` of the data view where it is, as a click does.
    pub(super) fn select_entry_at(&mut self, entry: usize) {
        self.data.entry = entry;
        self.take_entry_cursor();
    }

    /// Puts the cursor on the selected entry where the entries preface the text, whose hunks
    /// it otherwise names; while the entries take the text's place, the cursor keeps the place
    /// in the text that `d` comes back to.
    pub(super) fn take_entry_cursor(&mut self) {
        if !self.data_replaces_text() {
            self.set_cursor(On::Entry);
        }
    }

    /// Selects the entry on screen nearest the reading line when the selected one is not on
    /// screen, so Enter acts on what shows, as [`Self::follow_view`] does for hunks.
    pub(super) fn follow_entries(&mut self) {
        let stops = self.entry_stops();
        let rows: Vec<Range<usize>> = stops
            .iter()
            .filter_map(|stop| self.rows.entry_screen_rows(stop.entry))
            .collect();
        let selected = stops
            .iter()
            .position(|stop| stop.entry == self.data.entry)
            .unwrap_or(usize::MAX);
        if let Some(entry) = self
            .nearest_stop(&rows, selected)
            .and_then(|stop| stops.get(stop))
            .map(|stop| stop.entry)
        {
            self.data.entry = entry;
        }
    }

    /// The data view's entries, while they show.
    pub(super) fn data_entries(&self) -> Option<&[DataEntry]> {
        self.rows.data.as_ref()?;
        match self.data.shown()? {
            Structured::Entries(compared) => Some(&compared.entries),
            Structured::Packages(_) | Structured::Fallback(_) => None,
        }
    }

    /// Enter in a data view: shows or folds the moves of the selected summary, or else the
    /// text of the selected entry.
    pub(super) fn activate_entry(&mut self, selected: usize) {
        if self
            .data_entries()
            .and_then(|entries| entries.get(selected))
            .is_some_and(DataEntry::summarizes)
        {
            self.toggle_moves(selected);
        } else {
            self.jump_to_text(selected);
        }
    }

    /// Shows the moves of the selected summary, or folds them, in place.
    fn toggle_moves(&mut self, selected: usize) {
        let (Some(path), Some(pair)) = (
            self.diff_file().map(str::to_owned),
            self.data.wanted.clone(),
        ) else {
            return;
        };
        let expanded = self.data.expanded.entry(path).or_insert_with(|| Expanded {
            pair: pair.clone(),
            summaries: HashSet::new(),
        });
        if expanded.pair != pair {
            *expanded = Expanded {
                pair,
                summaries: HashSet::new(),
            };
        }
        if !expanded.summaries.remove(&selected) {
            expanded.summaries.insert(selected);
        }
        self.rebuild_in_place();
    }

    /// Shows the text at the hunk of the selected entry; the press revealed it, so no repeat
    /// of a held review key marks it.
    ///
    /// The hunk is the first unit that deletes or inserts a key of a reorder or a moved
    /// member's key, else the first that changes a reordered key's line or the lines of what
    /// the entry changed, else any of the entry's lines, each looked for in the new version and
    /// then in the old one, which alone has what a change only removed; a move's are its
    /// value's lines where it went, then where it was, then a unit that deletes or inserts a
    /// bracket of the container it went into or came from, which the text diff changes when it
    /// keeps the value's lines, and last one that deletes or inserts that container's key, as
    /// when two arrays only swapped names.
    /// A unit listed as having a change only the text shows is its own hunk.
    fn jump_to_text(&mut self, selected: usize) {
        let Some(path) = self.diff_file().map(str::to_owned) else {
            return;
        };
        let compared = match self.data.shown().cloned() {
            Some(Structured::Entries(compared)) => compared,
            Some(Structured::Packages(lockfile)) => {
                self.show_package_text(&path, selected, &lockfile.packages);
                return;
            }
            Some(Structured::Fallback(_)) | None => return,
        };
        let entries = &compared.entries;
        let Some(entry) = entries.get(selected) else {
            let text_only = selected.checked_sub(entries.len()).and_then(|index| {
                self.rows
                    .data
                    .as_ref()
                    .and_then(|data| data.text_only.get(index).copied())
            });
            if let Some(unit) = text_only {
                self.show_text_at(&path, unit, None, "this hunk");
            }
            return;
        };
        let target = self.laid_out().and_then(|laid| {
            let view = laid.source()?;
            let spots = || {
                [(Side::Head, &entry.new), (Side::Base, &entry.old)]
                    .into_iter()
                    .filter_map(|(side, spot)| Some((side, spot.as_ref()?)))
            };
            let spans = |stretches: fn(&Spot) -> &[LineBytes]| {
                [&entry.new, &entry.old]
                    .map(|spot| spot.as_ref().map(stretches).unwrap_or_default())
            };
            let [head_keys, base_keys] = spans(|spot| &spot.keys);
            let [head_key, base_key] = spans(|spot| spot.key.as_slice());
            let [head_brackets, base_brackets] = spans(|spot| {
                spot.brackets
                    .as_ref()
                    .map(<[LineBytes; 2]>::as_slice)
                    .unwrap_or_default()
            });
            let [head_holder, base_holder] = spans(|spot| spot.container_key.as_slice());
            let touching = |lines: fn(&Spot) -> &[Range<usize>]| {
                spots().find_map(|(side, spot)| {
                    let (unit, lines) = view.first_unit_touching(&path, side, lines(spot))?;
                    Some((unit, side, lines.start))
                })
            };
            let (unit, side, line) = view
                .first_unit_showing(&path, head_keys, base_keys)
                .or_else(|| view.first_unit_changing(&path, head_key, base_key))
                .or_else(|| touching(|spot| &spot.changed))
                .or_else(|| touching(|spot| std::slice::from_ref(&spot.lines)))
                .or_else(|| view.first_unit_changing(&path, head_brackets, base_brackets))
                .or_else(|| view.first_unit_changing(&path, head_holder, base_holder))?;
            // A hunk starts at a line of the new version.
            Some((unit, (side == Side::Head).then_some(line)))
        });
        let Some((unit, line)) = target else {
            self.set_status("No hunk shows this entry's text.");
            return;
        };
        self.show_text_at(&path, unit, line, &entry.title());
    }

    /// Shows the text of the lockfile at `path` at the first hunk that changes a line of the
    /// selected package's record, in the new version and then in the old one, which alone has
    /// a removed package; past the packages, at the first hunk that changes the lockfile outside
    /// them.
    /// Where the text follows the packages, its hunk is selected there.
    fn show_package_text(&mut self, path: &str, selected: usize, changes: &[PackageChange]) {
        let Some(change) = changes.get(selected) else {
            let outside = self
                .rows
                .data
                .as_ref()
                .and_then(|data| data.text_only.first().copied());
            if let Some(unit) = outside {
                self.show_text_at(path, unit, None, "the hunks outside the packages");
            }
            return;
        };
        let [old, new] = change.records();
        let target = self.laid_out().and_then(|laid| {
            let view = laid.source()?;
            [(Side::Head, new), (Side::Base, old)]
                .into_iter()
                .find_map(|(side, record)| {
                    let lines = std::slice::from_ref(&record?.lines);
                    let (unit, lines) = view.first_unit_touching(path, side, lines)?;
                    // A hunk starts at a line of the new version.
                    Some((unit, (side == Side::Head).then_some(lines.start)))
                })
        });
        let Some((unit, line)) = target else {
            self.set_status("No hunk shows this package's text.");
            return;
        };
        self.show_text_at(path, unit, line, change.name());
    }

    /// Shows the text of the data file at `path` at the hunk of `unit` that starts at `line` of
    /// the new version, or its first, and says it shows `what`.
    ///
    /// A noise file's change shows its code, which its rule would hide.
    fn show_text_at(&mut self, path: &str, unit: UnitId, line: Option<usize>, what: &str) {
        let view = match self.data.shown() {
            Some(Structured::Packages(_)) => "packages",
            _ => "data",
        };
        let in_place = !self.data_replaces_text();
        if !in_place {
            self.data.chosen.insert(path.to_owned(), false);
        }
        let noise = self
            .view()
            .is_some_and(|changes| matches!(changes.collapse(unit), Ok(Some(Collapse::Noise(_)))));
        if noise {
            self.folds.expanded.insert(unit);
        }
        self.pending_nav
            .set_destination(Some(super::selected::Destination::Unit { unit, line }));
        self.request_layout();
        self.revealed();
        if in_place {
            self.set_status(format!("Showing the text of {what}."));
        } else {
            self.set_status(format!(
                "Showing the text of {what} · {} shows the {view} again",
                self.data_key()
            ));
        }
    }

    /// Why the review keys mark nothing on a lockfile's packages, which leave every package's
    /// checksum and dependencies folded: in the diff while one is selected, and from the files
    /// while they take the place of the text; the refusal shows the text instead, where the keys
    /// mark.
    pub(super) fn packages_refusal(&self) -> Option<Refusal> {
        let packages = matches!(self.data.shown(), Some(Structured::Packages(_)));
        let on_them = match self.mode {
            Mode::Diff => self.shows_data(),
            Mode::Tree | Mode::Buffer => self.data_replaces_text(),
        };
        (packages && on_them).then(|| Refusal {
            message: "Not marked: packages mark nothing; their text shows, where the keys mark."
                .to_owned(),
            reveal: None,
            text: true,
        })
    }

    /// Shows the text of the data view a review key refused to mark from: in the diff at the
    /// selected entry, as Enter does, and from the files where the text was left, as `d` does,
    /// since the files' keys mark the whole file.
    pub(super) fn refused_to_text(&mut self, frame: &super::PresentedFrame) {
        if frame.shown != self.shown
            || frame.layout_generation != self.layout_generation
            || !self.shows_data()
        {
            return;
        }
        match frame.data_entry {
            Some(entry) if frame.mode == Mode::Diff => self.jump_to_text(entry),
            _ => self.toggle_data(),
        }
    }

    /// Why no mark is taken in a review buffer while its file's diff shows the data: the
    /// buffer then shows no hunks, and the data view approves only what it shows.
    pub(super) fn data_refusal(&self) -> Option<String> {
        (self.shows_data() && self.mode == Mode::Buffer).then(|| {
            "The diff shows the data view: leave the file to mark from it, or press d there to \
             show the text."
                .to_owned()
        })
    }

    /// Why `gA` approves nothing while a data view shows: it would approve the units the view
    /// lists as needing the text.
    pub(super) fn committed_refusal(&self) -> Option<String> {
        self.shows_data().then(|| {
            format!(
                "Not approved: the data view shows; press {} to show the text, then gA.",
                self.data_key()
            )
        })
    }
}

/// What a file without a data view is told.
const NOT_DATA: &str = "Only a JSON, TOML or YAML file has a data view.";

/// What a template named as YAML is told.
const TEMPLATE: &str = "A template has no data view: its text is YAML only once it is rendered.";

/// How `path`'s data view compares its versions, by its name, or why it has none.
fn compares(path: &str) -> Result<Compares, &'static str> {
    let file_name = path.rsplit('/').next().unwrap_or(path);
    if file_name == "Cargo.lock" {
        return Ok(Compares::Packages);
    }
    match Language::from_path(path) {
        Some(Language::Json) => return Ok(Compares::Paths(DataFormat::Json)),
        Some(Language::Toml) => return Ok(Compares::Paths(DataFormat::Toml)),
        _ => {}
    }
    let extension = file_name.rsplit_once('.').map(|(_, extension)| extension);
    if !matches!(extension, Some("yaml" | "yml")) {
        return Err(NOT_DATA);
    }
    if crate::syntax::is_template(path) {
        return Err(TEMPLATE);
    }
    Ok(Compares::Paths(DataFormat::Yaml))
}

/// The pair `path`'s data view reads in `view`, or why it has none: it must be a JSON, TOML or
/// YAML file, by its name, that is no template, changed between two regular files.
fn data_pair(view: &rows::Source<'_>, path: &str) -> Result<DataPair, &'static str> {
    let compares = compares(path)?;
    let units = view.units_of_file(path);
    let file = units
        .first()
        .and_then(|&unit| view.file(unit).ok())
        .ok_or(NOT_DATA)?;
    match (&file.old, &file.new) {
        (Some(old), Some(new)) if super::is_regular(old) && super::is_regular(new) => {
            Ok(DataPair {
                blobs: Pair {
                    base: Some(old.oid.clone()),
                    head: Some(new.oid.clone()),
                    page: None,
                },
                compares,
            })
        }
        _ => Err("Only a JSON, TOML or YAML file changed on both sides has a data view."),
    }
}

/// Reads `pair`'s versions as text within the text blob ceiling and compares them by path in
/// its format; runs in the background, and ends with nothing before it reads and before it
/// compares once it is no longer `wanted`.
#[tracing::instrument(skip_all)]
fn read_data(review: &Review, pair: &DataPair, wanted: &dyn Fn() -> bool) -> Option<Structured> {
    if !wanted() {
        return None;
    }
    let (base, head) = read(review, &pair.blobs, review_core::git::MAX_TEXT_BLOB_BYTES);
    if !wanted() {
        return None;
    }
    let text = |version: Encoded, name: &str| match version {
        Encoded::Bytes(bytes) => {
            String::from_utf8(bytes).map_err(|_| format!("the {name} version is not UTF-8"))
        }
        Encoded::TooLarge(size) => Err(format!(
            "the {name} version is too large to compare ({} MiB)",
            size.div_ceil(1 << 20)
        )),
        Encoded::Absent | Encoded::Unreadable => {
            Err(format!("the {name} version could not be read"))
        }
    };
    let (old, new) = match (text(base, "old"), text(head, "new")) {
        (Ok(old), Ok(new)) => (old, new),
        (Err(why), _) | (_, Err(why)) => return Some(Structured::Fallback(why)),
    };
    let diff = match pair.compares {
        Compares::Paths(DataFormat::Json) => diff_json(&old, &new),
        Compares::Paths(DataFormat::Toml) => diff_toml(&old, &new),
        Compares::Paths(DataFormat::Yaml) => diff_yaml(&old, &new),
        Compares::Packages => {
            return Some(match diff_cargo_lock(&old, &new) {
                Ok(lockfile) => Structured::Packages(Arc::new(lockfile)),
                Err(fallback) => Structured::Fallback(fallback.to_string()),
            });
        }
    };
    Some(match diff {
        Ok(diff) => Structured::Entries(Arc::new(Compared {
            entries: Arc::new(rows::data_entries(&old, &new, &diff)),
            old,
            new,
            diff,
        })),
        Err(fallback) => Structured::Fallback(fallback.to_string()),
    })
}

/// The units of the lockfile at `path` in `view` that change it outside its packages, as
/// `lockfile` finds by their data: each that changes a line holding such a change in either
/// version, and each without lines, such as a mode change.
fn units_outside(view: &Changes<'_>, path: &str, lockfile: &LockfileDiff) -> Vec<UnitId> {
    view.units_of_file(path)
        .into_iter()
        .filter(|&unit| {
            let Some(chunk) = view.unit(unit).ok().and_then(Unit::chunk) else {
                return true;
            };
            let touches = |lines: &[std::ops::Range<usize>],
                           side: review_core::analysis::LineRange| {
                lines.iter().any(|lines| side.changes_within(lines.clone()))
            };
            touches(&lockfile.old_outside, chunk.old) || touches(&lockfile.new_outside, chunk.new)
        })
        .collect()
}
