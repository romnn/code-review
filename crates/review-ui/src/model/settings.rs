//! The settings list, opened with `T` or `,`: themes, diff styles, density, layout, token
//! emphasis, approved hunks, approving reformatting automatically and font size, keyboard
//! first, with a search over every entry.
//!
//! The list and its search field own the keyboard apart, as two key contexts: the list takes
//! `j`/`k`, Space and `q`, the field takes everything typed, and Tab switches between them.
//! While the cursor rests on any entry, the review shows it as a preview over what the reviewer
//! applied, through the same transition that keeps the reviewer's place; moving off the entry,
//! filtering it out or closing the list in any way drops the preview.
//! The panel keeps the text size and row height it opened with, so previewing a density or a
//! font size changes the diff beside it and never the panel itself.
//! Applying moves the applied look and writes the entry's setting to the configuration; when
//! that write fails, the look stays applied and the status line says it could not be saved.

use review_core::ReviewPolicy;

use super::{Model, Overlay, present::Places};
use crate::config::{
    Approved, Density, DiffLayout, DiffView, HunkPosition, Remembered, points_to_pixels,
};
use crate::frame::{List, ListScroll, Request};
use crate::keymap::Area;
use crate::look::{self, DiffStyle, FONT_SIZES, Look};
use crate::theme::Theme;

/// What an entry of the list sets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// A theme, by name.
    Theme(String),
    /// A diff style, by name.
    Style(String),
    /// A row density.
    Density(Density),
    /// Unified or side-by-side diffs.
    Layout(DiffLayout),
    /// The whole file or each hunk apart.
    View(DiffView),
    /// Where a hunk the keys go to lands.
    HunkPosition(HunkPosition),
    /// Whether the hunk keys go on into the next or previous file.
    CrossFiles(bool),
    /// Whether changed tokens are underlined.
    Emphasis(bool),
    /// Whether deleted text is struck through.
    Strikethrough(bool),
    /// Whether long lines wrap onto more rows.
    Wrap(bool),
    /// Whether approved hunks fold to their header.
    Approved(Approved),
    /// Whether proven formatting-only hunks count as approved without a mark.
    AutoApprove(bool),
    /// Whether, with reformatting approved, a hunk that only rewraps comments counts too.
    AutoApproveRewraps(bool),
    /// A code size in points.
    FontSize(u8),
}

/// What the diff previews over what is applied; `None` drops that part of a preview.
#[derive(Debug, Clone, Default)]
struct Preview {
    /// A look over the applied one.
    look: Option<Look>,
    /// A code size over the one in use, in logical pixels.
    code_size: Option<f32>,
    /// Approved hunks folded or shown, over what is in use.
    approved: Option<Approved>,
    /// Which units need the reviewer, over the policy in use.
    policy: Option<ReviewPolicy>,
}

/// One entry of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The section it is listed under.
    pub section: &'static str,
    /// What it is called.
    pub label: String,
    /// What it does, in a few words.
    pub detail: String,
    /// More words the search finds it by, such as a theme's file name.
    pub(crate) keywords: String,
    /// What applying it sets.
    pub choice: Choice,
}

impl Entry {
    /// Whether every word of `query` appears in the entry's section, label or keywords; the
    /// detail only describes, so searching "head" finds no layout that merely mentions it.
    fn matches(&self, query: &str) -> bool {
        let haystack = format!("{} {} {}", self.section, self.label, self.keywords).to_lowercase();
        query
            .to_lowercase()
            .split_whitespace()
            .all(|word| haystack.contains(word))
    }
}

/// A line of the list: a section's title, or an entry by its index among the shown entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Line {
    /// A section's title.
    Section(&'static str),
    /// An entry, by its index among the shown entries.
    Entry(usize),
}

/// The open settings list.
#[derive(Debug, Clone)]
pub struct Panel {
    /// The search field's identity; see [`super::FieldState::id`].
    pub(super) id: u64,
    /// What the search field holds.
    pub query: String,
    /// The entry under the cursor, kept by what it sets so filtering keeps it when it can.
    pub cursor: Choice,
    /// Whether the search field has the keys; otherwise the list has them.
    pub searching: bool,
    /// Where the list is scrolled.
    pub(crate) scroll: ListScroll,
    /// The code size in use apart from a font size's preview, in logical pixels.
    code_size: f32,
    /// Whether approved hunks fold apart from a preview.
    approved: Approved,
    /// Which units need the reviewer apart from a preview.
    policy: ReviewPolicy,
    /// Where the lists were when the panel opened; every preview starts from there, so one
    /// that moved a list to fit it never moves the place for good.
    places: Places,
    /// The code size the panel's own text size and row height follow, taken when it opened.
    pub text_code_size: f32,
}

/// Every entry of the list, in order: themes, then each setting's options.
#[must_use]
pub fn entries(app: &Model) -> Vec<Entry> {
    let mut entries = Vec::new();
    for theme in &app.settings.themes {
        entries.push(Entry {
            section: "Theme",
            label: theme.title.clone(),
            detail: String::new(),
            keywords: theme.name.clone(),
            choice: Choice::Theme(theme.name.clone()),
        });
    }
    for style in &app.settings.styles {
        entries.push(Entry {
            section: "Diff style",
            label: style.name.clone(),
            detail: style.summary(),
            keywords: "S".to_owned(),
            choice: Choice::Style(style.name.clone()),
        });
    }
    entries.extend(options(app));
    entries
}

/// The settings with a fixed set of options, after the densities and before the font sizes:
/// each option's section, label, detail and what applying it sets.
const OPTIONS: &[(&str, &str, &str, Choice)] = &[
    (
        "Layout",
        "unified",
        "removed lines above added lines · |",
        Choice::Layout(DiffLayout::Unified),
    ),
    (
        "Layout",
        "side by side",
        "base on the left, head on the right · |",
        Choice::Layout(DiffLayout::SideBySide),
    ),
    (
        "View",
        "whole file",
        "every line, changes in place, no hunk headers · v",
        Choice::View(DiffView::File),
    ),
    (
        "View",
        "hunks",
        "each hunk under its header, unchanged lines folded · v",
        Choice::View(DiffView::Hunks),
    ),
    (
        "Hunk position",
        "with margins",
        "its start a fifth down · the diff moves only when it has to",
        Choice::HunkPosition(HunkPosition::Margin),
    ),
    (
        "Hunk position",
        "centered",
        "every hunk the keys go to, in the middle · z z once",
        Choice::HunkPosition(HunkPosition::Center),
    ),
    (
        "Past a file's last hunk",
        "stop",
        "j/k and ]/[ stay in the file · n/N for the next file",
        Choice::CrossFiles(false),
    ),
    (
        "Past a file's last hunk",
        "go on to the next file",
        "j/k and ]/[ go on into the next or previous file",
        Choice::CrossFiles(true),
    ),
    (
        "Long lines",
        "cut",
        "pan sideways to read their end · w",
        Choice::Wrap(false),
    ),
    (
        "Long lines",
        "wrap",
        "onto as many rows as they need · w",
        Choice::Wrap(true),
    ),
    (
        "Token emphasis",
        "off",
        "changed lines only",
        Choice::Emphasis(false),
    ),
    (
        "Token emphasis",
        "on",
        "mark the words removed and added lines changed",
        Choice::Emphasis(true),
    ),
    (
        "Deleted text",
        "plain",
        "red marks it, nothing strikes it out",
        Choice::Strikethrough(false),
    ),
    (
        "Deleted text",
        "struck through",
        "deleted words in a line and deleted files' names",
        Choice::Strikethrough(true),
    ),
    (
        "Approved hunks",
        "folded",
        "their header alone · zA",
        Choice::Approved(Approved::Folded),
    ),
    (
        "Approved hunks",
        "shown",
        "with their code · zA",
        Choice::Approved(Approved::Shown),
    ),
    (
        "Reformatting",
        "approved automatically",
        "proven formatting-only hunks need no mark",
        Choice::AutoApprove(true),
    ),
    (
        "Reformatting",
        "needs review",
        "every hunk needs a mark",
        Choice::AutoApprove(false),
    ),
    (
        "Comment rewraps",
        "approved automatically",
        "with reformatting, comments only rewrapped need no mark",
        Choice::AutoApproveRewraps(true),
    ),
    (
        "Comment rewraps",
        "need review",
        "a comment's moved line breaks need a mark",
        Choice::AutoApproveRewraps(false),
    ),
];

/// The entries of every setting but the theme and the diff style, in order.
fn options(app: &Model) -> Vec<Entry> {
    let entry = |section: &'static str, label: &str, detail: &str, choice: Choice| Entry {
        section,
        label: label.to_owned(),
        detail: detail.to_owned(),
        keywords: String::new(),
        choice,
    };
    let densities = Density::ALL.iter().map(|&density| {
        let detail = match density {
            Density::Compact => "tight, no blank rows",
            Density::Normal => "a blank row around hunks, gaps and notes",
            Density::Comfortable => "two blank rows, taller lines in a window",
        };
        entry("Density", density.name(), detail, Choice::Density(density))
    });
    let options = OPTIONS
        .iter()
        .map(|(section, label, detail, choice)| entry(section, label, detail, choice.clone()));
    // A front end without a code size, such as a terminal, offers no font sizes.
    let sizes = if app.settings.front_end.capabilities().code_size {
        FONT_SIZES
    } else {
        &[]
    };
    let sizes = sizes.iter().map(|&size| {
        let default = (look::points_of(app.default_code_size) - f32::from(size)).abs() < 0.5;
        entry(
            "Font size",
            &format!("{size} pt"),
            if default { "default" } else { "" },
            Choice::FontSize(size),
        )
    });
    densities.chain(options).chain(sizes).collect()
}

/// The lines of `entries`: each section's title before its first entry.
#[must_use]
pub fn lines(entries: &[Entry]) -> Vec<Line> {
    let mut lines = Vec::new();
    let mut section = None;
    for (index, entry) in entries.iter().enumerate() {
        if section != Some(entry.section) {
            section = Some(entry.section);
            lines.push(Line::Section(entry.section));
        }
        lines.push(Line::Entry(index));
    }
    lines
}

impl Model {
    /// The entries the search shows.
    #[must_use]
    pub fn shown_entries(&self) -> Vec<Entry> {
        let query = self
            .settings_panel
            .as_ref()
            .map(|panel| panel.query.clone())
            .unwrap_or_default();
        entries(self)
            .into_iter()
            .filter(|entry| entry.matches(&query))
            .collect()
    }

    /// The lines the open list shows, its sections' titles and entries; none while it is
    /// closed.
    #[must_use]
    pub(crate) fn settings_line_count(&self) -> usize {
        if self.settings_panel.is_none() {
            return 0;
        }
        lines(&self.shown_entries()).len()
    }

    /// Whether the list's search field has the keys.
    #[must_use]
    pub(crate) fn settings_searching(&self) -> bool {
        self.settings_panel
            .as_ref()
            .is_some_and(|panel| panel.searching)
    }

    /// The area the open settings list gives the keys to.
    pub(super) fn settings_area(&self) -> Area {
        if self.settings_searching() {
            Area::SettingsSearch
        } else {
            Area::SettingsList
        }
    }

    /// `T` and `,`: opens the list with its cursor on the theme in use.
    pub(super) fn open_settings(&mut self) {
        // One overlay owns the keys at a time.
        if self.picker.is_some() {
            self.close_picker();
        }
        let places = self.places();
        self.settings_panel = Some(Panel {
            id: self.next_field_id(),
            query: String::new(),
            cursor: Choice::Theme(self.settings.appearance.applied.theme.name.clone()),
            searching: false,
            scroll: ListScroll::default(),
            code_size: self.code_size,
            approved: self.folds.approved,
            policy: self.policy(),
            places,
            text_code_size: self.code_size,
        });
        self.set_overlay(Some(Overlay::Settings));
        self.settings_cursor_moved();
    }

    /// Closes the list, dropping a preview; what was applied stays.
    pub(super) fn close_settings(&mut self) {
        self.preview(Preview::default());
        self.settings_panel = None;
        if self.overlay == Some(Overlay::Settings) {
            self.set_overlay(None);
        }
    }

    /// Keeps the cursor on a shown entry, the first one when a filter took its entry away,
    /// scrolls to it, and previews it.
    pub(super) fn settings_cursor_moved(&mut self) {
        let shown = self.shown_entries();
        let Some(panel) = &mut self.settings_panel else {
            return;
        };
        if !shown.iter().any(|entry| entry.choice == panel.cursor)
            && let Some(first) = shown.first()
        {
            panel.cursor = first.choice.clone();
        }
        let cursor = shown
            .iter()
            .any(|entry| entry.choice == panel.cursor)
            .then(|| panel.cursor.clone());
        if let Some(line) = lines(&shown).iter().position(|line| match line {
            Line::Entry(index) => shown
                .get(*index)
                .is_some_and(|entry| Some(&entry.choice) == cursor.as_ref()),
            Line::Section(_) => false,
        }) {
            panel.scroll.request(Request::Nearest(line));
        }
        let preview = Preview {
            look: cursor.as_ref().and_then(|choice| self.preview_of(choice)),
            code_size: cursor
                .as_ref()
                .and_then(|choice| self.size_preview_of(choice)),
            approved: match cursor {
                Some(Choice::Approved(approved)) => Some(approved),
                _ => None,
            },
            policy: cursor
                .as_ref()
                .and_then(|choice| self.policy_of(choice))
                .map(|(policy, ..)| policy),
        };
        self.preview(preview);
    }

    /// The look an entry previews, when it differs from the applied one.
    fn preview_of(&self, choice: &Choice) -> Option<Look> {
        let applied = &self.settings.appearance.applied;
        let look = match choice {
            Choice::Theme(name) => Look {
                theme: std::sync::Arc::new(self.find_theme(name)?.clone()),
                ..applied.clone()
            },
            Choice::Style(name) => Look {
                style: self.find_style(name)?.clone(),
                ..applied.clone()
            },
            Choice::Density(density) => Look {
                density: *density,
                ..applied.clone()
            },
            Choice::Layout(layout) => Look {
                layout: *layout,
                ..applied.clone()
            },
            Choice::View(view) => Look {
                view: *view,
                ..applied.clone()
            },
            Choice::HunkPosition(position) => Look {
                hunk_position: *position,
                ..applied.clone()
            },
            Choice::CrossFiles(on) => Look {
                cross_files: *on,
                ..applied.clone()
            },
            Choice::Emphasis(on) => Look {
                token_emphasis: *on,
                ..applied.clone()
            },
            Choice::Strikethrough(on) => Look {
                strikethrough: *on,
                ..applied.clone()
            },
            Choice::Wrap(on) => Look {
                wrap: *on,
                ..applied.clone()
            },
            Choice::Approved(_)
            | Choice::AutoApprove(_)
            | Choice::AutoApproveRewraps(_)
            | Choice::FontSize(_) => return None,
        };
        (look != *applied).then_some(look)
    }

    /// The policy an entry chooses over the one in use, when it chooses one, with the switch it
    /// sets and to what.
    fn policy_of(&self, choice: &Choice) -> Option<(ReviewPolicy, &'static str, bool)> {
        let in_use = self.policy_in_use();
        match *choice {
            Choice::AutoApprove(on) => Some((
                ReviewPolicy {
                    auto_approve_formatting: on,
                    ..in_use
                },
                "auto_approve_formatting",
                on,
            )),
            Choice::AutoApproveRewraps(on) => Some((
                ReviewPolicy {
                    auto_approve_comment_rewraps: on,
                    ..in_use
                },
                "auto_approve_comment_rewraps",
                on,
            )),
            _ => None,
        }
    }

    /// The code size a font size entry previews, when it differs from the one in use.
    fn size_preview_of(&self, choice: &Choice) -> Option<f32> {
        let Choice::FontSize(size) = choice else {
            return None;
        };
        let pixels = points_to_pixels(f32::from(*size));
        ((pixels - self.code_size_in_use()).abs() > 0.01).then_some(pixels)
    }

    /// The code size in use apart from a font size's preview.
    fn code_size_in_use(&self) -> f32 {
        self.settings_panel
            .as_ref()
            .map_or(self.code_size, |panel| panel.code_size)
    }

    /// Whether approved hunks fold apart from a preview.
    fn approved_in_use(&self) -> Approved {
        self.settings_panel
            .as_ref()
            .map_or(self.folds.approved, |panel| panel.approved)
    }

    /// Which units need the reviewer apart from a preview.
    fn policy_in_use(&self) -> ReviewPolicy {
        self.settings_panel
            .as_ref()
            .map_or_else(|| self.policy(), |panel| panel.policy)
    }

    /// Whether the diff shows a preview rather than what was applied.
    #[must_use]
    pub fn previewing(&self) -> bool {
        self.settings.appearance.preview.is_some()
            || (self.code_size - self.code_size_in_use()).abs() > 0.01
            || self.folds.approved != self.approved_in_use()
            || self.policy() != self.policy_in_use()
    }

    /// Shows `preview` over what is applied and in use, dropping each part that is `None`,
    /// through the presentation transition so a preview's layout, density, size and folds keep
    /// the reviewer's place.
    fn preview(&mut self, preview: Preview) {
        let Preview {
            look,
            code_size,
            approved,
            policy,
        } = preview;
        let size = code_size.unwrap_or_else(|| self.code_size_in_use());
        let approved = approved.unwrap_or_else(|| self.approved_in_use());
        let policy = policy.unwrap_or_else(|| self.policy_in_use());
        if self.settings.appearance.preview == look
            && (self.code_size - size).abs() < 0.01
            && self.folds.approved == approved
            && self.policy() == policy
        {
            return;
        }
        self.settings_transition(|this| {
            this.settings.appearance.preview = look;
            this.code_size = size;
            this.folds.approved = approved;
            this.set_policy(policy);
        });
    }

    /// Changes what shows with `change`: while the list is open, from where the lists were when
    /// it opened, and otherwise from where they are.
    fn settings_transition(&mut self, change: impl FnOnce(&mut Self)) {
        match self
            .settings_panel
            .as_ref()
            .map(|panel| panel.places.clone())
        {
            Some(places) => self.transition_from(places, change),
            None => self.transition(change),
        }
    }

    /// The theme named `name`.
    #[must_use]
    pub fn find_theme(&self, name: &str) -> Option<&Theme> {
        self.settings.themes.iter().find(|theme| theme.name == name)
    }

    fn find_style(&self, name: &str) -> Option<&DiffStyle> {
        self.settings.styles.iter().find(|style| style.name == name)
    }

    /// Whether `choice` is what the review uses now, for the list's marker.
    #[must_use]
    pub fn is_applied(&self, choice: &Choice) -> bool {
        let applied = &self.settings.appearance.applied;
        match choice {
            Choice::Theme(name) => applied.theme.name == *name,
            Choice::Style(name) => applied.style.name == *name,
            Choice::Density(density) => applied.density == *density,
            Choice::Layout(layout) => applied.layout == *layout,
            Choice::View(view) => applied.view == *view,
            Choice::HunkPosition(position) => applied.hunk_position == *position,
            Choice::CrossFiles(on) => applied.cross_files == *on,
            Choice::Emphasis(on) => applied.token_emphasis == *on,
            Choice::Strikethrough(on) => applied.strikethrough == *on,
            Choice::Wrap(on) => applied.wrap == *on,
            Choice::Approved(approved) => self.approved_in_use() == *approved,
            Choice::AutoApprove(on) => self.policy_in_use().auto_approve_formatting == *on,
            Choice::AutoApproveRewraps(on) => {
                self.policy_in_use().auto_approve_comment_rewraps == *on
            }
            Choice::FontSize(size) => {
                (look::points_of(self.code_size_in_use()) - f32::from(*size)).abs() < 0.5
            }
        }
    }

    pub(super) fn settings_step(&mut self, forward: bool) {
        let shown = self.shown_entries();
        let Some(panel) = &mut self.settings_panel else {
            return;
        };
        let at = shown
            .iter()
            .position(|entry| entry.choice == panel.cursor)
            .unwrap_or(0);
        let next = if forward {
            (at + 1).min(shown.len().saturating_sub(1))
        } else {
            at.saturating_sub(1)
        };
        if let Some(entry) = shown.get(next) {
            panel.cursor = entry.choice.clone();
        }
        self.settings_cursor_moved();
    }

    /// Tab, `/` or a click in the list gives the search field the keys (`true`); Tab or Escape
    /// in the field gives them back to the list, keeping the filter.
    pub(super) fn settings_typing(&mut self, searching: bool) {
        if let Some(panel) = &mut self.settings_panel {
            panel.searching = searching;
        }
    }

    /// A click on the entry that sets `choice`: the cursor moves there and applies it.
    pub(super) fn click_setting(&mut self, choice: Choice) {
        if let Some(panel) = &mut self.settings_panel {
            panel.cursor = choice;
        }
        self.apply_cursor();
    }

    /// Applies the entry under the cursor.
    pub(super) fn apply_cursor(&mut self) {
        let cursor = self
            .settings_panel
            .as_ref()
            .map(|panel| panel.cursor.clone());
        let shown = self.shown_entries();
        if let Some(choice) =
            cursor.filter(|cursor| shown.iter().any(|entry| entry.choice == *cursor))
        {
            self.apply_choice(&choice);
            self.settings_cursor_moved();
        }
    }

    pub(super) fn apply_shown_choice(&mut self, choice: &Choice) {
        self.apply_choice(choice);
        self.settings_cursor_moved();
    }

    /// Applies `choice` and remembers it.
    fn apply_choice(&mut self, choice: &Choice) {
        let applied = self.settings.appearance.applied.clone();
        let (look, remembered, what) = match choice {
            Choice::Theme(name) => {
                let Some(theme) = self.find_theme(name).cloned() else {
                    return;
                };
                let what = format!("Theme {}", theme.title);
                let look = Look {
                    theme: std::sync::Arc::new(theme),
                    ..applied
                };
                let remembered = vec![Remembered {
                    table: "theme",
                    key: "name",
                    value: name.as_str().into(),
                }];
                (look, remembered, what)
            }
            Choice::Style(name) => {
                if let Some(style) = self.find_style(name).cloned() {
                    self.apply_style(style);
                }
                return;
            }
            Choice::Density(density) => (
                Look {
                    density: *density,
                    ..applied
                },
                vec![Remembered {
                    table: "diff",
                    key: "density",
                    value: density.name().into(),
                }],
                format!("Density {}", density.name()),
            ),
            Choice::Layout(layout) => {
                return self.apply_layout(*layout);
            }
            Choice::View(view) => {
                return self.apply_view(*view);
            }
            Choice::HunkPosition(position) => {
                return self.apply_hunk_position(*position);
            }
            Choice::CrossFiles(on) => {
                return self.apply_cross_files(*on);
            }
            Choice::Wrap(on) => {
                return self.apply_wrap(*on);
            }
            Choice::Approved(approved) => {
                return self.apply_approved(*approved);
            }
            Choice::AutoApprove(_) | Choice::AutoApproveRewraps(_) => {
                if let Some((policy, key, on)) = self.policy_of(choice) {
                    self.apply_policy(policy, key, on);
                }
                return;
            }
            Choice::Emphasis(on) => (
                Look {
                    token_emphasis: *on,
                    ..applied
                },
                vec![Remembered {
                    table: "diff",
                    key: "token_emphasis",
                    value: (*on).into(),
                }],
                format!("Token emphasis {}", if *on { "on" } else { "off" }),
            ),
            Choice::Strikethrough(on) => {
                return self.apply_strikethrough(*on);
            }
            Choice::FontSize(size) => {
                let pixels = points_to_pixels(f32::from(*size));
                if let Some(panel) = &mut self.settings_panel {
                    panel.code_size = pixels;
                }
                self.settings_transition(|this| {
                    this.code_size = pixels;
                    this.default_code_size = pixels;
                });
                self.remember(
                    &[Remembered {
                        table: "font",
                        key: "size",
                        value: i64::from(*size).into(),
                    }],
                    &format!("Code size {size} pt"),
                );
                return;
            }
        };
        self.apply_look(look, &remembered, &what);
    }

    /// Makes `look` the applied look, dropping any preview, and remembers `remembered`.
    pub(super) fn apply_look(&mut self, look: Look, remembered: &[Remembered], what: &str) {
        self.settings_transition(|this| {
            this.settings.appearance.applied = look;
            this.settings.appearance.preview = None;
        });
        self.remember(remembered, what);
    }

    /// Applies the diff style `style` and remembers it.
    pub(super) fn apply_style(&mut self, style: DiffStyle) {
        let what = format!("Diff style {}: {}", style.name, style.summary());
        let remembered = [Remembered {
            table: "diff",
            key: "style",
            value: style.name.as_str().into(),
        }];
        let look = Look {
            style,
            ..self.settings.appearance.applied.clone()
        };
        self.apply_look(look, &remembered, &what);
    }

    /// `S`: the next diff style, plain, bold, soft and then the user's, remembered.
    pub(super) fn next_diff_style(&mut self) {
        let current = self.settings.appearance.applied.style.name.clone();
        if let Some(style) = look::next_style(&self.settings.styles, &current).cloned() {
            self.apply_style(style);
        }
    }

    /// Applies the diff layout `layout` and remembers it; a narrow window still shows it
    /// unified until it is wide enough, and says so.
    pub(super) fn apply_layout(&mut self, layout: DiffLayout) {
        let look = Look {
            layout,
            ..self.settings.appearance.applied.clone()
        };
        let remembered = [Remembered {
            table: "diff",
            key: "layout",
            value: layout.name().into(),
        }];
        let what = match layout {
            DiffLayout::Unified => "Unified diff".to_owned(),
            DiffLayout::SideBySide => "Side by side".to_owned(),
        };
        self.apply_look(look, &remembered, &what);
        if layout == DiffLayout::SideBySide && !self.side_by_side() && self.failed_at.is_none() {
            self.set_status(
                "Side by side, once the diff is wider; it shows unified until then (Ctrl+B or + \
                 give it room).",
            );
        }
    }

    /// Shows the whole file or each hunk apart, keeping the reviewer's place, and remembers it.
    pub(super) fn apply_view(&mut self, view: DiffView) {
        let look = Look {
            view,
            ..self.settings.appearance.applied.clone()
        };
        let remembered = [Remembered {
            table: "diff",
            key: "view",
            value: view.name().into(),
        }];
        let what = match view {
            DiffView::File => "Whole files, changes in place",
            DiffView::Hunks => "Hunks apart, unchanged lines folded",
        };
        self.apply_look(look, &remembered, what);
    }

    /// Lands the hunks the keys go to where `position` says, and remembers it.
    fn apply_hunk_position(&mut self, position: HunkPosition) {
        let look = Look {
            hunk_position: position,
            ..self.settings.appearance.applied.clone()
        };
        let remembered = [Remembered {
            table: "diff",
            key: "hunk_position",
            value: position.name().into(),
        }];
        let what = match position {
            HunkPosition::Margin => "Hunks land a fifth down",
            HunkPosition::Center => "Hunks land in the middle",
        };
        self.apply_look(look, &remembered, what);
    }

    /// Lets the hunk keys go on into the next or previous file, or keeps them in the file, and
    /// remembers it.
    fn apply_cross_files(&mut self, on: bool) {
        let look = Look {
            cross_files: on,
            ..self.settings.appearance.applied.clone()
        };
        let remembered = [Remembered {
            table: "diff",
            key: "cross_files",
            value: on.into(),
        }];
        let what = if on {
            "Hunk keys go on into the next file"
        } else {
            "Hunk keys stay in the file"
        };
        self.apply_look(look, &remembered, what);
    }

    /// Wraps long lines of code onto more rows, or cuts them and pans sideways, and remembers
    /// it.
    pub(super) fn apply_wrap(&mut self, on: bool) {
        let look = Look {
            wrap: on,
            ..self.settings.appearance.applied.clone()
        };
        let remembered = [Remembered {
            table: "diff",
            key: "wrap",
            value: on.into(),
        }];
        let what = if on {
            "Long lines wrap"
        } else {
            "Long lines are cut; pan sideways to read them"
        };
        self.apply_look(look, &remembered, what);
    }

    /// Strikes deleted text through, or leaves it to its mark, everywhere it shows.
    fn apply_strikethrough(&mut self, on: bool) {
        let look = Look {
            strikethrough: on,
            ..self.settings.appearance.applied.clone()
        };
        let remembered = [Remembered {
            table: "view",
            key: "strikethrough",
            value: on.into(),
        }];
        let what = if on {
            "Deleted text is struck through"
        } else {
            "Deleted text shows in its mark alone"
        };
        self.apply_look(look, &remembered, what);
    }

    /// `f` or `v`: the whole file or each hunk apart.
    ///
    /// The code stays exactly where it is on screen: a line of code both views show keeps its
    /// row, the selected hunk's line nearest the reading line when one shows whole, else the
    /// line nearest the reading line, never a hunk header only the hunks view has.
    /// In the diff, the change of the selected hunk's line is the selected hunk in the other
    /// view, so the code around the change the reviewer looks at opens up or folds away around
    /// it; a selected hunk the other view puts off screen shows where the hunk keys put it, at
    /// once, so a review key never acts on it before it shows.
    pub(super) fn toggle_view(&mut self) {
        let view = self.settings.appearance.applied.view.toggled();
        let in_diff = self.mode == super::Mode::Diff;
        let hunk_line = if in_diff {
            self.hunk_line_shown()
        } else {
            None
        };
        let lines = self.lines_shown(|_| true);
        // The rows the lines were taken on, to keep a wrapped line's piece where the other
        // view shows the very same text.
        let old = std::sync::Arc::clone(&self.rows);
        // A cursor on a hunk the installed rows resolve: while a file's rows are laid out, the
        // cursor still names a hunk of the file before, and the opening file's own destination
        // stands. A line cursor, such as a search match's, follows its line instead.
        // A data view's selected entry stays selected and in view, also where the other view's
        // entries preface the text, as a lockfile's packages do in the file view.
        let entry = in_diff && self.shows_data();
        if entry {
            self.cursor.on = super::cursor::On::Entry;
        }
        if in_diff
            && self.diff_file().is_some()
            && matches!(self.cursor.on, super::cursor::On::Hunk(_))
            && let Some(hunk) = self.hunk().and_then(|hunk| self.rows.hunks.get(hunk))
        {
            self.pending_nav
                .set_destination(Some(super::selected::Destination::Unit {
                    unit: hunk.unit,
                    line: hunk.at(),
                }));
        }
        self.apply_view(view);
        if entry {
            if self.selected_layout.has_active() {
                self.pending_nav
                    .set_landing(super::selected::ViewLanding::DataTop { reveal: true });
            } else {
                self.reveal_entry();
            }
            return;
        }
        let viewport = self.grid().viewports.diff;
        // The first of those lines the other view shows too keeps its row.
        let kept = hunk_line.iter().chain(&lines).find_map(|line| {
            let source = line.key.find_line(&self.rows)?;
            Some((source, line))
        });
        if let Some((source, line)) = kept {
            let at = super::present::diff_offset(
                &self.rows,
                super::present::DiffAnchor {
                    top: super::present::Anchor {
                        row: source,
                        fraction: 0.0,
                    },
                    start: super::present::same_start(&old, line.screen, &self.rows, source),
                },
            );
            self.diff_scroll.jump(crate::frame::clamp(
                at - line.on_screen,
                self.scroll_rows(List::Diff),
                viewport,
            ));
        }
        if !in_diff {
            return;
        }
        // A hunk of code shows once a line of it shows whole, never by a sliver of a row.
        let offset = self.diff_scroll.offset();
        let shown = self
            .hunk()
            .and_then(|hunk| self.hunk_rows.get(hunk))
            .is_none_or(|rows| {
                let code = rows.clone().any(|index| {
                    self.rows
                        .row_on_screen(index)
                        .is_some_and(|row| row.is_code())
                });
                if code {
                    self.hunk_line_shown().is_some()
                } else {
                    crate::scroll::shows(rows, offset, viewport)
                }
            });
        if !shown && let Some(target) = self.hunk_target(offset) {
            self.diff_scroll.jump(crate::frame::clamp(
                target,
                self.scroll_rows(List::Diff),
                viewport,
            ));
        }
    }

    /// The line of code of the selected hunk whole in the diff's viewport nearest the reading
    /// line, and how far down the viewport it is.
    fn hunk_line_shown(&self) -> Option<LookedAt> {
        let hunk = self.hunk()?;
        self.lines_shown(|row| row.hunk == Some(hunk))
            .into_iter()
            .next()
    }

    /// The lines of code whole in the diff's viewport that `keep` takes, nearest the reading
    /// line first, where the eye is, each with how far down the viewport it is.
    ///
    /// Only lines whole on screen count, which every front end draws in full.
    fn lines_shown(&self, keep: impl Fn(&crate::rows::Row) -> bool) -> Vec<LookedAt> {
        let Some(viewport) = self.grid().viewports.diff else {
            return Vec::new();
        };
        let offset = self.diff_scroll.offset();
        let first = crate::scroll::whole_rows(offset.ceil());
        let last = crate::scroll::whole_rows(offset + viewport);
        let reading = offset + viewport * crate::scroll::READING_LINE;
        let mut lines: Vec<(usize, LookedAt)> = (first..last)
            .filter_map(|index| {
                let row = self.rows.row_on_screen(index)?;
                (row.is_code() && keep(&row)).then(|| {
                    let at = crate::scroll::rows(index);
                    (
                        index,
                        LookedAt {
                            key: super::present::RowKey::of(&self.rows, &row),
                            on_screen: at - offset,
                            screen: index,
                        },
                    )
                })
            })
            .collect();
        lines.sort_by(|(first, _), (second, _)| {
            let distance = |index: usize| (crate::scroll::rows(index) - reading).abs();
            distance(*first).total_cmp(&distance(*second))
        });
        lines.into_iter().map(|(_, line)| line).collect()
    }

    /// Folds approved hunks or shows them, keeping the reviewer's place, and remembers it.
    pub(super) fn apply_approved(&mut self, approved: Approved) {
        if let Some(panel) = &mut self.settings_panel {
            panel.approved = approved;
        }
        self.settings_transition(|this| this.folds.approved = approved);
        let what = match approved {
            Approved::Folded => "Approved hunks folded to their headers",
            Approved::Shown => "Approved hunks shown",
        };
        self.remember(
            &[Remembered {
                table: "diff",
                key: "approved",
                value: approved.name().into(),
            }],
            what,
        );
    }

    /// Decides under `policy` which units need the reviewer, keeping the reviewer's place, and
    /// remembers the switch `key` chosen, `on`.
    pub(super) fn apply_policy(&mut self, policy: ReviewPolicy, key: &'static str, on: bool) {
        if let Some(panel) = &mut self.settings_panel {
            panel.policy = policy;
        }
        self.settings.policy = policy;
        self.settings_transition(|this| this.set_policy(policy));
        let what = match (
            policy.auto_approve_formatting,
            policy.auto_approve_comment_rewraps,
        ) {
            (false, _) => "Formatting-only hunks need review",
            (true, false) => "Proven formatting-only hunks approved automatically",
            (true, true) => {
                "Proven formatting-only hunks and comment rewraps approved automatically"
            }
        };
        // Only the switch chosen, so another window's stale view of the other never lands.
        self.remember(
            &[Remembered {
                table: "review",
                key,
                value: on.into(),
            }],
            what,
        );
    }

    /// Says what was applied and writes `remembered` to the configuration in the background;
    /// the status line says so once the write fails.
    fn remember(&mut self, remembered: &[Remembered], what: &str) {
        self.set_status(format!("{what}."));
        self.save_config(
            remembered.to_vec(),
            format!("{what} applied, could not save"),
        );
    }

    /// `|` in the files and the diff: side by side or unified.
    pub(super) fn toggle_layout(&mut self) {
        let layout = self.settings.appearance.applied.layout.toggled();
        self.apply_layout(layout);
    }
}

/// An error and its causes, as one line.
pub(super) fn error_chain(err: &dyn std::error::Error) -> String {
    std::iter::successors(Some(err), |err| err.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

/// A line of code on screen, which a change of view keeps in place.
#[derive(Debug, Clone)]
struct LookedAt {
    /// What the line shows, to find it in the other view's rows.
    key: super::present::RowKey,
    /// How far down the viewport it is, in rows.
    on_screen: f64,
    /// Its screen row.
    screen: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every word of a query has to match, in any order and case.
    #[test]
    fn search_matches_every_word() {
        let entry = Entry {
            section: "Layout",
            label: "side by side".to_owned(),
            detail: "base on the left, head on the right · |".to_owned(),
            keywords: "split".to_owned(),
            choice: Choice::Layout(DiffLayout::SideBySide),
        };
        assert!(entry.matches(""));
        assert!(entry.matches("Side LAYOUT"));
        assert!(entry.matches("by side"));
        assert!(entry.matches("split"), "keywords count");
        assert!(!entry.matches("head"), "the detail only describes");
        assert!(!entry.matches("side unified"));
    }

    /// Section titles come before the first entry of each section, once.
    #[test]
    fn sections_head_their_entries() {
        let entry = |section, label: &str| Entry {
            section,
            label: label.to_owned(),
            detail: String::new(),
            keywords: String::new(),
            choice: Choice::Emphasis(false),
        };
        let entries = [entry("A", "1"), entry("A", "2"), entry("B", "3")];
        assert_eq!(
            lines(&entries),
            [
                Line::Section("A"),
                Line::Entry(0),
                Line::Entry(1),
                Line::Section("B"),
                Line::Entry(2),
            ]
        );
    }

    #[test]
    fn errors_read_as_one_line() {
        let err = crate::config::RememberError::Write {
            path: "/x/config.toml".into(),
            source: std::io::Error::other("disk full"),
        };
        assert_eq!(error_chain(&err), "cannot write /x/config.toml: disk full");
    }
}
