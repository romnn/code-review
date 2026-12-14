//! The files pane: its header, the review's progress under it, and the tree's rows.

use review_core::github::PullRequestState;
use review_core::tree::{NodeKind, TreeNode};
use review_core::{ChangeKind, ReviewInfo, ReviewTarget};

use super::display::display_width;
use super::{Bar, Palette, Piece, Room, Weight};
use crate::color::Hsla;
use crate::model::loading::Activity;
use crate::model::{Model, Phase};
use crate::scroll::float;
use crate::state::Progress;

/// The files pane's header, in a front end that has no title of its own to name the review
/// (review-tui): what the review is of, and the tree's filter while one narrows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilesHeader {
    /// A pull request's number, such as `#128`, bright while the tree has the keys; it never
    /// makes way.
    pub number: Option<Piece>,
    /// The pull request's head branch, such as `feature/reconcile`, or the range under review,
    /// such as `main..feature`; it is cut first when room runs out.
    pub name: Piece,
    /// A shorter name, for when `name` does not fit: the checkout's branch without its base.
    pub short: Option<Piece>,
    /// The filter while one narrows the tree.
    pub filter: Option<FilterLine>,
}

/// The tree's filter while it narrows the tree, with how many files it leaves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterLine {
    /// The query, such as `/engine`, in the accent.
    pub query: Piece,
    /// The files shown and all files, such as `3/17`.
    pub count: Piece,
}

/// The files pane's header: the pull request's number and head branch, or the range under
/// review, and the filter.
#[must_use]
pub fn files_header(model: &Model, palette: &Palette) -> FilesHeader {
    let focused = if tree_focused(model) {
        palette.text
    } else {
        palette.dim
    };
    // The pull request's metadata names its branch; before it is fetched, the target its
    // number.
    let target = model.meta.as_ref().map(|meta| &meta.target);
    let checkout = checkout_heading(model);
    let short = checkout.as_ref().and_then(|(_, _, short)| short.clone());
    let (number, name) = match (&model.info, target) {
        _ if let Some((number, name, _)) = checkout => (number, name),
        (Some(ReviewInfo::PullRequest(pr)), _) => (Some(pr.number), pr.head_ref.clone()),
        (_, Some(ReviewTarget::PullRequest { number, .. })) => (Some(*number), String::new()),
        (_, Some(ReviewTarget::Range { base, head })) => (None, format!("{base}..{head}")),
        (_, Some(ReviewTarget::Worktree { base })) => (None, format!("{base}..working tree")),
        (_, Some(ReviewTarget::Checkout { .. })) => (None, "working tree".to_owned()),
        (_, None) => (None, String::new()),
    };
    FilesHeader {
        number: number
            .map(|number| Piece::new(format!("#{number}"), focused).weighted(Weight::Semibold)),
        name: Piece::new(
            name,
            if number.is_some() {
                palette.dim
            } else {
                focused
            },
        ),
        short: short.map(|short| Piece::new(short, focused)),
        filter: filter_line(model, palette),
    }
}

/// The header of a review of the checkout: before its review state is checked, that it shows
/// its last recorded revision, or nothing without one; once a capture shows, the branch's pull
/// request's number, the branch with its base, such as `feat/x → origin/main`, led by the pull
/// request's state once it is merged or closed, and for when that does not fit, the branch
/// alone, or that the base is not the one the pull request names.
fn checkout_heading(model: &Model) -> Option<(Option<u64>, String, Option<String>)> {
    if !model.is_checkout() {
        return None;
    }
    if let Some(checking) = model.checking() {
        return Some(match checking.record {
            Some(_) if says_checking(model) => (
                None,
                "Last recorded revision · checking review state".to_owned(),
                Some("checking review state".to_owned()),
            ),
            Some(_) => (None, "Last recorded revision".to_owned(), None),
            None => (None, String::new(), None),
        });
    }
    let live = model.live_state()?;
    let Some(subject) = live.subject else {
        return Some((None, "working tree".to_owned(), None));
    };
    let label = crate::model::branch_and_base(subject, live.unknown);
    // Narrow, a base the pull request does not name says so before the branch: `→ main, not
    // feat/a`, or `PR base unavailable`.
    let base = subject.base.name().unwrap_or_default();
    let base = base.split_once('/').map_or(base, |(_, branch)| branch);
    let short = match (&subject.ancestry, &subject.pull_request) {
        _ if live.unknown => Some("PR base unavailable".to_owned()),
        (Some(review_core::Ancestry::Newer { .. }), Some(pull_request)) => {
            Some(format!("→ {base}, not {}", pull_request.base_branch))
        }
        _ => subject.branch.clone(),
    };
    // The pull request the capture resolved its base with, never one looked up since that it
    // has not seen.
    Some(match &subject.pull_request {
        None => (None, label, short),
        Some(pull_request) => {
            let (name, short) = match pull_request.state {
                PullRequestState::Open => (label, short),
                PullRequestState::Merged => {
                    (format!("merged · {label}"), Some("merged".to_owned()))
                }
                PullRequestState::Closed => {
                    (format!("closed · {label}"), Some("closed".to_owned()))
                }
            };
            (Some(pull_request.number), name, short)
        }
    })
}

/// The tree's filter while one narrows the tree: its query and how many files it leaves of
/// all of them.
#[must_use]
pub fn filter_line(model: &Model, palette: &Palette) -> Option<FilterLine> {
    let query = model.filter_query()?;
    let files = model
        .tree
        .iter()
        .filter(|node| node.kind == NodeKind::File)
        .count();
    let shown = model
        .visible_tree()
        .iter()
        .filter(|&&index| {
            model
                .tree
                .get(index)
                .is_some_and(|node| node.kind == NodeKind::File)
        })
        .count();
    Some(FilterLine {
        query: Piece::new(format!("/{query}"), palette.accent),
        count: Piece::new(format!("{shown}/{files}"), palette.dim),
    })
}

/// Whether the tree has the keys.
fn tree_focused(model: &Model) -> bool {
    model.mode == crate::model::Mode::Tree && model.overlay.is_none()
}

/// The cells each depth of the tree indents, as lazygit's file tree does: a marker and the
/// space after it, so a folder's children start under its name.
pub const TREE_INDENT_CELLS: usize = 2;

/// The cells before a tree row's name, after its indent: its marker and one space.
pub const TREE_MARKER_CELLS: usize = 2;

/// The cells the widest row of `tree` takes from its start to the end of its name: its
/// indent, marker and name, with every folder open, so folding and filtering never change it.
/// With `shorten`, a folder chain counts as [`tree_name`] shows it.
#[must_use]
pub fn tree_cells(tree: &[TreeNode], shorten: bool) -> usize {
    tree.iter()
        .map(|node| {
            node.depth * TREE_INDENT_CELLS
                + TREE_MARKER_CELLS
                + display_width(&tree_name(node, shorten))
        })
        .max()
        .unwrap_or(0)
}

/// The name a tree row shows for `node`: a folder chain's with its middle folders shortened to
/// their first letters when `shorten` asks, as `airtype-oauth/s/p/europace`, else the node's.
#[must_use]
pub fn tree_name(node: &TreeNode, shorten: bool) -> String {
    if shorten && node.kind == NodeKind::Directory {
        super::shorten_middle(&node.name)
    } else {
        node.name.clone()
    }
}

/// A row of the file tree, drawn as lazygit draws its file tree: the indent, one marker cell,
/// a space and the name, with our review state's glyph at the right.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeRow {
    /// The node, by index into the model's tree, for a press.
    pub index: usize,
    /// How deep the node is; it indents [`TREE_INDENT_CELLS`] cells per depth.
    pub depth: usize,
    /// One cell: a folder's lazygit arrow, `▶` when folded and `▼` when open, or a file's
    /// change kind letter, colored by kind.
    pub marker: Piece,
    /// Whether its name is struck through: a deleted file's, while strikethrough is on.
    pub struck: bool,
    /// The name, colored by review state and bold while its diff shows.
    /// A folder's is a little quieter and, as in lazygit, has no trailing `/`.
    pub name: Piece,
    /// The name whole, which `name` stands for even where it shows shortened, as a folder
    /// chain's; a front end hands it over with the row, so a double click on the row copies it.
    pub whole_name: String,
    /// The review state's glyph, only for state that needs action or confirms done.
    pub glyph: Piece,
    /// The row's background: the accent's tint on the tree's cursor while the tree has the
    /// keys, a fainter one on the shown file's row otherwise.
    pub background: Option<Hsla>,
    /// The accent bar at the row's left edge, only on the row of the file or folder whose diff
    /// shows, so that row is found by its shape as well as its color.
    pub edge: Option<Hsla>,
}

/// The row at `position` among the visible tree rows.
#[must_use]
pub fn tree_row(model: &Model, palette: &Palette, position: usize) -> Option<TreeRow> {
    let visible = model.visible_tree();
    let index = *visible.get(position)?;
    let node = model.tree.get(index)?;
    let directory = node.kind == NodeKind::Directory;
    let progress = Progress::of(&node.counts);
    let collapsed = model.folded(node);
    let shown = if directory {
        model.folder() == Some(node.path.as_str())
    } else {
        model.shown_file() == Some(node.path.as_str())
    };
    let cursor = model.tree_cursor.min(visible.len().saturating_sub(1));
    let on_cursor = position == cursor && tree_focused(model);
    // As lazygit colors staged files, a done file's name is green, so what is done and what
    // still needs the reviewer (bright, red when flagged) tell apart at a glance; its letter
    // keeps its change kind's color alone, so a reviewed, moved or reformatted `M` never reads
    // as anything but an `M`.
    let background = if on_cursor {
        Some(palette.cursor)
    } else {
        shown.then_some(palette.shown_cursor)
    };
    // Every ink reads at 3:1 on the fill the row has, as on the files pane, and on the
    // selection laid over a band.
    let behind: Hsla = background
        .map_or(palette.surface.to_rgb(), |fill| {
            super::composite(palette.surface.to_rgb(), fill)
        })
        .into();
    let ink = |color: Hsla| {
        let opaque = super::composite(behind.to_rgb(), color).into();
        palette.tree_ink(opaque, behind)
    };
    let name_color = palette.progress_ink(progress, false, background);
    // A folder's name is a little quieter than a file's.
    let folder_color = directory.then(|| palette.progress_ink(progress, true, background));
    let marker = match (&node.change, folder_color) {
        (_, Some(folder_color)) => Piece::new(if collapsed { "▶" } else { "▼" }, folder_color),
        (Some(change), None) => Piece::new(
            change.kind.letter().to_string(),
            ink(palette.kind(change.kind)),
        ),
        (None, None) => Piece::new(" ", palette.faint),
    };
    Some(TreeRow {
        index,
        depth: node.depth,
        marker,
        struck: model.look().strikethrough
            && node
                .change
                .as_ref()
                .is_some_and(|change| change.kind == ChangeKind::Deleted),
        name: Piece::new(
            tree_name(node, model.settings.shorten_chains),
            folder_color.unwrap_or(name_color),
        )
        .weighted(if shown { Weight::Bold } else { Weight::Regular }),
        whole_name: node.name.clone(),
        glyph: Piece::new(progress_glyph(progress), name_color),
        background,
        edge: shown.then(|| palette.legible(palette.accent, behind)),
    })
}

/// The glyph of a review progress: one per file or folder.
#[must_use]
pub fn progress_glyph(progress: Progress) -> &'static str {
    match progress {
        // Only state that needs action or confirms done carries ink.
        Progress::Open => "",
        Progress::Partial => "◐",
        Progress::Done => "✓",
        Progress::Flagged => "!",
        Progress::Changed => "↻",
    }
}

/// The cells of the files pane's progress labels, `files` and `hunks`.
const PROGRESS_LABEL_CELLS: usize = 5;

/// The cells of a progress line's percent, up to `100%`.
const PERCENT_CELLS: usize = 4;

/// The fewest cells a progress line's bar takes before it makes way.
const PROGRESS_BAR_CELLS: usize = 3;

/// Which parts of the files pane's progress lines show; the counts always do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressParts {
    /// The label, `files` or `hunks`.
    pub label: bool,
    /// The bar.
    pub bar: bool,
    /// The share done, such as `40%`.
    pub percent: bool,
}

/// One labeled progress line of the files pane: a bar across the pane, the done and total
/// counts, and the share done in whole percent, rounded down so 100% means all of it.
///
/// Its text is padded to the widest counts of the lines, so in a monospace font the bars of
/// lines with equally long labels line up.
#[derive(Debug, Clone, PartialEq)]
pub struct ProgressLine {
    /// `files` or `hunks`, when it shows.
    pub label: Option<Piece>,
    /// The bar, when it shows.
    pub bar: Option<Bar>,
    /// The counts, `done/total`, padded on the left.
    pub counts: Piece,
    /// The share done, such as ` 40%`, when it shows.
    pub percent: Option<Piece>,
}

/// Whether the bar says the review state is checked, which the files pane says with it.
fn says_checking(model: &Model) -> bool {
    matches!(model.shown_activity(), Some(Activity::Checking(_)))
}

/// The files pane's two progress lines, files then hunks, with the parts that fit `room`; the
/// hunks approved automatically fill the end of their bar in a quieter color, and while the
/// tree shows only the files that need review, the files line says so instead.
///
/// Before the review state is checked, nothing counts, so each line says so instead once the
/// bar says it is checked (see the `loading` module), or that it could not be; before the
/// review opens, each line is only its label.
#[must_use]
pub fn progress_lines(model: &Model, palette: &Palette, room: Room) -> [ProgressLine; 2] {
    if matches!(model.phase, Phase::Loading) {
        let line = |label| ProgressLine {
            label: Some(Piece::new(label, palette.dim)),
            bar: None,
            counts: Piece::new("", palette.faint),
            percent: None,
        };
        return [line("files"), line("hunks")];
    }
    if let Some(checking) = model.checking() {
        let counts = match checking.step {
            _ if says_checking(model) => "checking…",
            Some(_) => "",
            None => "not checked",
        };
        let line = |label| ProgressLine {
            label: Some(Piece::new(label, palette.dim)),
            bar: None,
            counts: Piece::new(counts, palette.faint),
            percent: None,
        };
        return [line("files"), line("hunks")];
    }
    let (reviewed, total) = model.totals();
    let (files_done, files) = model.file_totals();
    let counts = count_width(&[(files_done, files), (reviewed, total)]);
    let parts = progress_parts(room, PROGRESS_LABEL_CELLS, counts);
    let line = |label, done, auto, total| ProgressCounts {
        label,
        done,
        auto,
        total,
    };
    let files_line = if model.needs_review() {
        needs_review_line(model.review_hidden(), room, palette)
    } else {
        progress_line(&line("files", files_done, 0, files), counts, parts, palette)
    };
    [
        files_line,
        progress_line(
            &line("hunks", reviewed, model.auto_approved(), total),
            counts,
            parts,
            palette,
        ),
    ]
}

/// The files line while the tree shows only the files that need review: `Needs review` and how
/// many files it hides, such as `14 hidden`, in place of the files' progress.
/// The label makes way first, then all of the count but its number.
fn needs_review_line(hidden: usize, room: Room, palette: &Palette) -> ProgressLine {
    let label = "Needs review";
    let cells = |text: &str| float(display_width(text)) * room.cell;
    let full = format!("{hidden} hidden");
    let count = if cells(&full) <= room.budget {
        full
    } else {
        hidden.to_string()
    };
    let labeled = cells(label) + room.gap + cells(&count) <= room.budget;
    ProgressLine {
        label: labeled.then(|| Piece::new(label, palette.accent)),
        bar: None,
        counts: Piece::new(count, palette.text),
        percent: None,
    }
}

/// What one progress line counts.
struct ProgressCounts {
    /// `files` or `hunks`.
    label: &'static str,
    /// How many are done.
    done: usize,
    /// How many of those were approved automatically.
    auto: usize,
    /// How many there are.
    total: usize,
}

/// The parts of a progress line that fit `room` with a label of `label` cells and counts of
/// `counts` cells: the bar makes way first, then the percent, then the label.
#[must_use]
pub fn progress_parts(room: Room, label: usize, counts: usize) -> ProgressParts {
    let candidates = [
        ProgressParts {
            label: true,
            bar: true,
            percent: true,
        },
        ProgressParts {
            label: true,
            bar: false,
            percent: true,
        },
        ProgressParts {
            label: true,
            bar: false,
            percent: false,
        },
    ];
    let width = |parts: &ProgressParts| {
        let cells = [
            Some(counts),
            parts.label.then_some(label),
            parts.bar.then_some(PROGRESS_BAR_CELLS),
            parts.percent.then_some(PERCENT_CELLS),
        ];
        let shown: Vec<usize> = cells.into_iter().flatten().collect();
        float(shown.iter().sum::<usize>()) * room.cell
            + room.gap * float(shown.len().saturating_sub(1))
    };
    candidates
        .into_iter()
        .find(|parts| width(parts) <= room.budget)
        .unwrap_or(ProgressParts {
            label: false,
            bar: false,
            percent: false,
        })
}

/// One progress line with only `parts` showing, so a narrow pane drops whole parts instead
/// of clipping them.
fn progress_line(
    line: &ProgressCounts,
    count_width: usize,
    parts: ProgressParts,
    palette: &Palette,
) -> ProgressLine {
    let &ProgressCounts {
        label,
        done,
        auto,
        total,
    } = line;
    let percent = (done * 100).checked_div(total).unwrap_or(0);
    let complete = total > 0 && done >= total;
    let fill = if complete {
        palette.accepted
    } else {
        palette.accent
    };
    let fraction = float(percent) / 100.0;
    ProgressLine {
        label: parts.label.then(|| Piece::new(label, palette.dim)),
        bar: parts.bar.then_some(Bar {
            fraction,
            fill,
            auto: (float(auto) / float(total.max(1))).min(fraction),
            auto_fill: palette.auto_approved(fill),
            track: palette.hairline,
        }),
        counts: Piece::new(
            format!("{:>count_width$}", format!("{done}/{total}")),
            palette.dim,
        ),
        percent: parts.percent.then(|| {
            Piece::new(
                format!("{percent:>3}%"),
                if complete {
                    palette.accepted
                } else {
                    palette.text
                },
            )
        }),
    }
}

/// The characters the longest of `counts` takes as `done/total`.
fn count_width(counts: &[(usize, usize)]) -> usize {
    counts
        .iter()
        .map(|(done, total)| format!("{done}/{total}").len())
        .max()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The widest row counts its indent, its marker and its name in the cells it shows in, a
    /// wide character taking two; an empty tree takes none.
    #[test]
    fn the_widest_row_counts_indent_marker_and_name() {
        let node = |name: &str, depth| TreeNode {
            name: name.to_owned(),
            path: name.to_owned(),
            depth,
            kind: NodeKind::File,
            counts: review_core::Counts::default(),
            renamed_from: None,
            tone: review_core::FileTone::Generated,
            change: None,
        };
        assert_eq!(tree_cells(&[], false), 0);
        // `src` at depth 0 takes 2 + 3 cells, `main.rs` at depth 1 takes 2 + 2 + 7.
        assert_eq!(tree_cells(&[node("src", 0), node("main.rs", 1)], false), 11);
        // `漢字.rs` takes 7 cells, though only 5 characters.
        assert_eq!(
            tree_cells(&[node("a", 0), node("漢字.rs", 1), node("b.rs", 0)], false),
            2 + 2 + 7
        );
    }

    /// The hunks bar draws its share approved automatically in the palette's quieter tone of
    /// its fill, complete or not, in every built-in theme and in both color modes.
    #[test]
    fn the_hunks_bar_draws_its_automatic_share_in_the_quieter_tone() {
        let (themes, _) = crate::theme::all(None);
        let parts = ProgressParts {
            label: true,
            bar: true,
            percent: true,
        };
        for theme in &themes {
            for palette in [
                Palette::new(theme, None, None, crate::config::Background::Bold),
                Palette::indexed(theme, None, None, crate::config::Background::Bold),
            ] {
                for done in [1, 2] {
                    let line = ProgressCounts {
                        label: "hunks",
                        done,
                        auto: 1,
                        total: 2,
                    };
                    let bar = progress_line(&line, 3, parts, &palette)
                        .bar
                        .expect("the bar shows with room for every part");
                    assert_eq!(
                        bar.auto_fill,
                        palette.auto_approved(bar.fill),
                        "{}",
                        theme.name
                    );
                }
            }
        }
    }

    /// A narrowing files pane drops the bar first, then the percent, then the label; the
    /// counts always show.
    #[test]
    fn progress_lines_drop_parts_by_priority() {
        let parts = |label, bar, percent| ProgressParts {
            label,
            bar,
            percent,
        };
        // Cells 10 px wide and 8 px gaps: `files`, `12/34` and `100%` take 156 px, and the
        // bar's 30 px and its gap make 194.
        let fits = |budget| {
            progress_parts(
                Room {
                    budget,
                    cell: 10.0,
                    gap: 8.0,
                },
                PROGRESS_LABEL_CELLS,
                5,
            )
        };
        assert_eq!(fits(400.0), parts(true, true, true));
        assert_eq!(fits(194.0), parts(true, true, true));
        assert_eq!(fits(193.0), parts(true, false, true));
        assert_eq!(fits(156.0), parts(true, false, true));
        assert_eq!(fits(155.0), parts(true, false, false));
        assert_eq!(fits(108.0), parts(true, false, false));
        assert_eq!(fits(107.0), parts(false, false, false));
    }

    /// In a terminal's cells with one-cell gaps, the same parts make way in the same order.
    #[test]
    fn progress_lines_fit_cells_too() {
        let fits = |budget| {
            progress_parts(
                Room {
                    budget,
                    cell: 1.0,
                    gap: 1.0,
                },
                PROGRESS_LABEL_CELLS,
                5,
            )
        };
        // `files 12/34 100%` takes 16 cells and the bar 4 more.
        assert!(fits(20.0).bar);
        assert!(!fits(19.0).bar && fits(19.0).percent);
        assert!(!fits(15.0).percent && fits(15.0).label);
    }
}
