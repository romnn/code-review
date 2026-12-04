//! The selected data file's data view: its changes by path in place of its text, read only
//! (ADR 17).
//!
//! The reviewer turns it on for a JSON file whose both versions are regular files, and off
//! again, with `d`; it stays on for that file, by display path, for the session.
//! While it is on, a job reads both versions in the background and compares them by path, keyed
//! by their blobs, as a PDF's read is (see the `pages` module): one job reads at a time, and
//! one result is kept, for the pair read last.
//! A result lands only while its pair is still the one the selected file shows, and shows with
//! the next frame, as anything that replaces the rows does (ADR 13); until then the text shows.
//! A job whose pair the selected file no longer shows stops before it reads and before it
//! compares, and lands nothing.
//!
//! Nothing in the data view is marked: its rows belong to no hunk, the review keys refuse
//! there, and Enter shows the text of the selected entry's hunk, where it is marked as any
//! hunk is.
//! A document the comparison cannot read exactly shows its text, under a line that says why.

use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;

use review_core::structure::diff_json;
use review_core::syntax::Language;
use review_core::{Review, Side};

use super::compare::{Pair, Running, read};
use super::effects::{Because, Outcome, Subject};
use super::pool::Lane;
use super::{Mode, Model};
use crate::images::Encoded;
use crate::rows::{self, DataEntry, DataShows, DataView};

/// What a data view shows of a pair, once its versions are read.
#[derive(Debug, Clone)]
enum Structured {
    /// The changes by path, and both versions' text, which their places are in.
    Entries {
        /// The changes.
        entries: Arc<Vec<DataEntry>>,
        /// Both versions' text.
        versions: Arc<Versions>,
    },
    /// Why the data cannot show, such as `the new version has a comment at line 3`.
    Fallback(String),
}

/// Both versions of a data file, as its read found them.
struct Versions {
    old: String,
    new: String,
}

impl std::fmt::Debug for Versions {
    /// The sizes alone, never the text.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Versions")
            .field("old", &self.old.len())
            .field("new", &self.new.len())
            .finish()
    }
}

/// A pair, with what reading and comparing its versions found.
#[derive(Debug)]
pub struct DataRead {
    pair: Pair,
    shows: Structured,
}

/// What the selected file's data view does, for QA mode's `state`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataState {
    /// Its versions are being read, while the text shows.
    Reading,
    /// Its changes by path show.
    Shown {
        /// How many entries there are.
        entries: usize,
        /// The selected entry.
        entry: usize,
        /// The selected entry's path, when there is one.
        pointer: Option<String>,
    },
    /// Its text shows, under why the data cannot.
    Fallback(String),
}

/// The selected file's data view, and the job that reads it.
#[derive(Debug, Default)]
pub(super) struct Data {
    /// The files whose data view the reviewer turned on, by display path, for the session.
    on: HashSet<String>,
    /// The pair the selected file's data view shows, while it is on.
    wanted: Option<Pair>,
    /// The pair read last, and what reading it found.
    read: Option<DataRead>,
    /// A read that landed for the pair wanted, which shows with the next frame.
    arrived: Option<DataRead>,
    /// The job that reads a pair now.
    reading: Option<Running>,
    /// The selected entry.
    entry: usize,
}

impl Data {
    /// Whether a job reads a pair now.
    pub(super) fn busy(&self) -> bool {
        self.reading.is_some()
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
    fn holds(&self, pair: &Pair) -> bool {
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
}

impl Model {
    /// Whether the diff shows a data file's changes by path, where nothing is marked.
    #[must_use]
    pub fn shows_data(&self) -> bool {
        self.rows.data.is_some()
    }

    /// What the selected file's data view does, while it is on.
    #[must_use]
    pub fn data_state(&self) -> Option<DataState> {
        self.data.wanted.as_ref()?;
        Some(match self.data.shown() {
            Some(Structured::Fallback(why)) => DataState::Fallback(why.clone()),
            Some(Structured::Entries { entries, .. }) if self.shows_data() => DataState::Shown {
                entries: entries.len(),
                entry: self.data.entry,
                pointer: entries
                    .get(self.data.entry)
                    .map(|entry| entry.pointer.clone()),
            },
            _ => DataState::Reading,
        })
    }

    /// Why the selected file's data view shows its text instead, while it does.
    #[must_use]
    pub fn data_fallback(&self) -> Option<&str> {
        match self.data.shown()? {
            Structured::Fallback(why) => Some(why),
            Structured::Entries { .. } => None,
        }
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
        self.settings
            .keymap
            .iter()
            .find(|binding| {
                binding.action == "ToggleData" && binding.area == crate::keymap::Area::Diff
            })
            .and_then(|binding| binding.keys.first())
            .map_or_else(|| "d".to_owned(), |key| crate::keymap::display(key))
    }

    /// Follows the pair the selected file's data view shows in `view`, as its rows are laid
    /// out, and starts reading it unless it is read or another pair is being read.
    pub(super) fn follow_data(&mut self, view: &rows::Source<'_>) {
        let wanted = match (&self.folder, &self.selected) {
            (None, Some(path)) if self.data.on.contains(path) => data_pair(view, path).ok(),
            _ => None,
        };
        if wanted != self.data.wanted {
            self.data.wanted = wanted;
            self.data.entry = 0;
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
                let shows = read_data(&parts.review, &pair, &still);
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
        self.rebuild();
        if text && self.shows_data() {
            self.diff_scroll.stop();
            self.diff_scroll.jump(0.0);
        }
    }

    /// What the selected file's data view shows, for the rows of `path`.
    pub(super) fn data_view(&self, path: &str) -> Option<DataView> {
        if self.folder.is_some() {
            return None;
        }
        let shows = match self.data.shown()? {
            Structured::Entries { entries, .. } => DataShows::Entries(Arc::clone(entries)),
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

    /// `d`: shows the selected JSON file's changes by path in place of its text, or its text
    /// again at the place it was left, or says why it has no data view.
    pub(super) fn toggle_data(&mut self) {
        let path = match self.data_target() {
            Ok(path) => path,
            Err(why) => {
                self.set_status(why);
                return;
            }
        };
        if self.data.on.remove(&path) {
            if self.shows_data() {
                self.show_selected();
            } else {
                self.rebuild_in_place();
            }
            return;
        }
        // The place in the text, where `d` comes back to.
        self.remember_place();
        self.data.on.insert(path);
        self.rebuild();
        if self.shows_data() {
            self.diff_scroll.stop();
            self.diff_scroll.jump(0.0);
        }
    }

    /// The file `d` turns the data view on or off for: the shown file, when it has one.
    fn data_target(&self) -> Result<String, &'static str> {
        if self.folder.is_some() {
            return Err("A folder's diff has no data view: open one of its JSON files.");
        }
        let path = self.selected.clone().ok_or(NOT_JSON)?;
        let laid = self.laid_out().ok_or(NOT_JSON)?;
        let view = laid.source().ok_or(NOT_JSON)?;
        data_pair(&view, &path)?;
        Ok(path)
    }

    /// Whether the diff's keys step through a data view's entries: it shows, and scroll mode
    /// does not have the keys.
    pub(super) fn entry_keys(&self) -> bool {
        self.mode == Mode::Diff && self.shows_data() && !self.scroll_mode
    }

    /// `j` and `k` in a data view: the next or previous entry.
    pub(super) fn step_entry(&mut self, forward: bool) {
        let count = self.data_entries().map_or(0, <[DataEntry]>::len);
        let next = if forward {
            Some(self.data.entry + 1).filter(|&next| next < count)
        } else {
            self.data.entry.checked_sub(1).filter(|_| count > 0)
        };
        match next {
            Some(next) => self.select_entry(next),
            None if count == 0 => self.set_status("The data is the same: there is no entry."),
            None => self.set_status(if forward {
                "This is the last entry."
            } else {
                "This is the first entry."
            }),
        }
    }

    /// Selects entry `entry` of the data view, the last past the end, and scrolls it into
    /// view as a hunk scrolls.
    pub(super) fn select_entry(&mut self, entry: usize) {
        let Some(last) = self
            .data_entries()
            .and_then(|entries| entries.len().checked_sub(1))
        else {
            return;
        };
        self.data.entry = entry.min(last);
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
    }

    /// Selects the entry on screen nearest the reading line when the selected one is not on
    /// screen, so Enter acts on what shows, as [`Self::follow_view`] does for hunks.
    pub(super) fn follow_entries(&mut self) {
        let stops: Vec<Range<usize>> = (0..self.data_entries().map_or(0, <[DataEntry]>::len))
            .filter_map(|entry| self.rows.entry_screen_rows(entry))
            .collect();
        if let Some(entry) = self.nearest_stop(&stops, self.data.entry) {
            self.data.entry = entry;
        }
    }

    /// `z z` in a data view: the selected entry in the middle of the diff once.
    pub(super) fn center_entry(&mut self) {
        if let Some(rows) = self.entry_screen_rows() {
            self.center_rows(&rows);
        }
    }

    /// The data view's entries, while they show.
    fn data_entries(&self) -> Option<&[DataEntry]> {
        self.rows.data.as_ref()?;
        match self.data.shown()? {
            Structured::Entries { entries, .. } => Some(entries),
            Structured::Fallback(_) => None,
        }
    }

    /// Enter in a data view: shows the text at the hunk of the selected entry, the first unit
    /// that changes the lines of what it changed, looked for in the new version and then in the
    /// old one, which alone has what a change only removed; the press revealed it, so no repeat
    /// of a held review key marks it.
    pub(super) fn jump_to_text(&mut self) {
        let Some(path) = self.selected.clone() else {
            return;
        };
        let Some(Structured::Entries { entries, versions }) = self.data.shown().cloned() else {
            return;
        };
        let Some(entry) = entries.get(self.data.entry) else {
            return;
        };
        let target = self.laid_out().and_then(|laid| {
            let view = laid.source()?;
            [
                (Side::Head, &entry.new, &versions.new),
                (Side::Base, &entry.old, &versions.old),
            ]
            .into_iter()
            .filter_map(|(side, spot, text)| Some((side, spot.as_ref()?, text)))
            .flat_map(|(side, spot, text)| {
                spot.changed.iter().map(move |bytes| (side, text, bytes))
            })
            .find_map(|(side, text, bytes)| {
                let unit = *view
                    .units_touching(&path, side, text, bytes.clone())
                    .first()?;
                // A hunk starts at a line of the new version.
                let line = (side == Side::Head).then(|| {
                    text.get(..bytes.start)
                        .map_or(0, |before| before.matches('\n').count())
                });
                Some((unit, line))
            })
        });
        let Some((unit, line)) = target else {
            self.set_status("No hunk shows this entry's text.");
            return;
        };
        self.data.on.remove(&path);
        self.rebuild();
        if let Some(hunk) = self.rows.hunk_of(unit, line) {
            self.select_hunk_at_once(hunk);
        }
        self.revealed();
        self.set_status(format!(
            "Showing the text of {} · {} shows the data again",
            entry.title(),
            self.data_key()
        ));
    }

    /// Why no mark is taken while a data view shows: what shows was not read as text, and
    /// every mark, whatever it acts on, waits until it is.
    pub(super) fn data_refusal(&self) -> Option<String> {
        self.shows_data().then(|| {
            // The buffer's text shows no hunks while its diff shows the data.
            let back = if self.mode == Mode::Buffer {
                "leave the file and press"
            } else {
                "press"
            };
            format!(
                "The data view is read-only: {back} {} to show the text, then mark it.",
                self.data_key()
            )
        })
    }
}

/// What a file without a data view is told.
const NOT_JSON: &str = "Only a JSON file has a data view.";

/// The pair of blobs `path`'s data view reads in `view`, or why it has none: it must be a
/// JSON file, changed between two regular files.
fn data_pair(view: &rows::Source<'_>, path: &str) -> Result<Pair, &'static str> {
    if Language::from_path(path) != Some(Language::Json) {
        return Err(NOT_JSON);
    }
    let units = view.units_of_file(path);
    let file = units
        .first()
        .and_then(|&unit| view.file(unit).ok())
        .ok_or(NOT_JSON)?;
    match (&file.old, &file.new) {
        (Some(old), Some(new)) if super::is_regular(old) && super::is_regular(new) => Ok(Pair {
            base: Some(old.oid.clone()),
            head: Some(new.oid.clone()),
            page: None,
        }),
        _ => Err("Only a JSON file changed on both sides has a data view."),
    }
}

/// Reads `pair`'s versions as text within the text blob ceiling and compares them by path;
/// runs in the background, and ends with nothing before it reads and before it compares once
/// it is no longer `wanted`.
#[tracing::instrument(skip_all)]
fn read_data(review: &Review, pair: &Pair, wanted: &dyn Fn() -> bool) -> Option<Structured> {
    if !wanted() {
        return None;
    }
    let (base, head) = read(review, pair, review_core::git::MAX_TEXT_BLOB_BYTES);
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
    let versions = match (text(base, "old"), text(head, "new")) {
        (Ok(old), Ok(new)) => Versions { old, new },
        (Err(why), _) | (_, Err(why)) => return Some(Structured::Fallback(why)),
    };
    Some(match diff_json(&versions.old, &versions.new) {
        Ok(diff) => Structured::Entries {
            entries: Arc::new(rows::data_entries(&versions.old, &versions.new, &diff)),
            versions: Arc::new(versions),
        },
        Err(fallback) => Structured::Fallback(fallback.to_string()),
    })
}
