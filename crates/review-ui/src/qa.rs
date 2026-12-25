//! QA mode's `state` answer: what the review shows, which every front end reports alike, with
//! where it is on screen, which each front end measures in its own units.
//!
//! [`state`] writes the shared part from the model and asks the front end's [`Screen`] for its
//! geometry at the places it belongs, so the keys of the answer keep one order in every front
//! end and a script's expectations read the same apart from the numbers of the geometry:
//! review-gui reports logical pixels, review-tui terminal cells.

use std::ops::Range;
use std::time::SystemTime;

use serde_json::{Map, Value, json};

use crate::model::{DataState, Mode, Model, Phase};
use crate::paint::{Palette, bars, files};
use crate::rows::{Body, Cell};
use crate::state::{self, Progress};
use crate::text::{Column, Pane};

/// Where things are on a front end's screen, in its own units, for QA mode's `state`.
pub trait Screen {
    /// The diff rows on screen, from the first one any of shows to the end of the last.
    fn rows(&self) -> Range<usize>;

    /// Where diff row `row` is on screen.
    fn row_y(&self, row: usize) -> Value;

    /// Where the tree row at `position` among the visible ones is on screen.
    fn tree_y(&self, position: usize) -> Value;

    /// The diff list's geometry, reported after the rows: `visible_rows`, `scroll_offset`,
    /// `row_height` and `viewport`.
    fn list(&self) -> Map<String, Value>;

    /// The window's geometry, reported after `trusted`, such as `layout` with the files pane's
    /// width while it shows.
    fn window(&self) -> Map<String, Value>;

    /// The open settings panel's geometry.
    fn settings(&self) -> Value;

    /// The text's geometry, reported after `view`, such as `metrics`.
    fn text(&self) -> Map<String, Value>;
}

/// The observable state of `model` on `screen`, as one JSON object.
#[must_use]
pub fn state(model: &Model, screen: &dyn Screen) -> Value {
    let mut answer = Map::new();
    put_review(&mut answer, model);
    answer.insert(
        "rows".to_owned(),
        Value::Array(diff_rows(model, screen, screen.rows())),
    );
    answer.extend(screen.list());
    put_panes(&mut answer, model, screen);
    answer.extend(screen.window());
    answer.insert("view".to_owned(), view_state(model, screen));
    answer.extend(screen.text());
    // What the status line shows, the work's progress once it lasts among it.
    let status = bars::status_text(model, &Palette::of(model), std::time::Instant::now());
    answer.insert("status".to_owned(), json!(status));
    answer.insert("comparison".to_owned(), comparison(model));
    answer.insert("pages".to_owned(), json!(model.page_navigator()));
    answer.insert("viewer".to_owned(), viewer(model));
    answer.insert("data".to_owned(), data(model));
    // Nothing counts before the review state is checked.
    answer.insert(
        "progress".to_owned(),
        if model.checking().is_some() {
            Value::Null
        } else {
            json!({
                "files": model.file_totals(),
                "hunks": model.totals(),
                "auto_approved": model.auto_approved(),
            })
        },
    );
    let palette = Palette::of(model);
    let header = files::files_header(model, &palette);
    let review = header
        .number
        .iter()
        .map(|number| number.text.as_str())
        .chain([header.name.text.as_str()])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    answer.insert("files_header".to_owned(), json!(review));
    // The bottom bar's left side, whole, as a bar with room for all of it shows it, apart from
    // the version, which `bar` shows where it fits.
    let sync: String = bars::sync_label(model, &palette, SystemTime::now(), f32::MAX, |text| {
        crate::scroll::float(text.chars().count())
    })
    .into_iter()
    .map(|piece| piece.text)
    .collect();
    answer.insert("sync".to_owned(), json!(sync));
    // The lower bottom bar as the last frame drew it, what fit of its left side and its hints:
    // the last row of the bars, below the status line.
    let bar = model
        .drawn(Pane::Bars)
        .and_then(|drawn| drawn.rows.last())
        .map(|row| row.text.as_str());
    answer.insert("bar".to_owned(), json!(bar));
    Value::Object(answer)
}

/// Where the review is, the file shown and its selected hunk, and the marks under way.
fn put_review(answer: &mut Map<String, Value>, model: &Model) {
    let hunk_units = model.hunk_units();
    let hunk_badges: Vec<String> = model
        .hunk()
        .and_then(|hunk| model.hunk_badge(hunk))
        .into_iter()
        .map(|badge| format!("{badge:?}"))
        .collect();
    let snapshot = model.snapshot.as_ref();
    let shown = model.rows.files.first();
    let entries = [
        (
            "phase",
            json!(match &model.phase {
                Phase::Loading => "loading".to_owned(),
                // The last recorded revision shows while the review state is checked.
                Phase::Ready if model.checking().is_some() => "checking".to_owned(),
                Phase::Ready => "ready".to_owned(),
                Phase::Failed(err) => format!("failed: {err}"),
            }),
        ),
        (
            "revision",
            json!(
                snapshot
                    .map(|snapshot| snapshot.revision)
                    .or(model
                        .checking()
                        .and_then(|checking| Some(checking.record?.number)))
                    .map(|revision| revision.to_string())
            ),
        ),
        (
            "newer",
            json!(
                snapshot
                    .and_then(state::Snapshot::newer)
                    .map(|revision| revision.to_string())
            ),
        ),
        ("mode", json!(format!("{:?}", model.mode))),
        ("area", json!(format!("{:?}", model.area()))),
        ("screen", json!(format!("{:?}", model.screen))),
        ("selected", json!(model.selected)),
        ("shown", json!(shown.map(|section| section.path.clone()))),
        ("folder", json!(model.folder())),
        (
            "highlighted",
            json!(
                shown
                    .and_then(|section| model.folds.syntax.get(&section.path))
                    .is_some_and(|syntax| syntax.head.is_some() || syntax.base.is_some())
            ),
        ),
        ("hunk", json!(model.hunk())),
        ("hunks", json!(model.rows.hunks.len())),
        (
            "hunk_units",
            json!(
                hunk_units
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            ),
        ),
        ("hunk_badges", json!(hunk_badges)),
        (
            "hunk_place",
            json!(crate::paint::bars::hunk_place(model).map(|(text, _)| text)),
        ),
        (
            "hunk_rows",
            json!(
                model
                    .hunk()
                    .and_then(|hunk| model.hunk_rows.get(hunk))
                    .map(|rows| [rows.start, rows.end])
            ),
        ),
        ("pending", json!(model.pending.len())),
        ("queued", json!(model.saves_waiting())),
        (
            "target_file",
            json!(model.hunk_section().map(|section| &section.path)),
        ),
        ("row_count", json!(model.rows.screen_len())),
    ];
    answer.extend(entries.map(|(key, value)| (key.to_owned(), value)));
}

/// The tree and its filters, the buffer, the searches, the picker, the selection and the
/// trust.
fn put_panes(answer: &mut Map<String, Value>, model: &Model, screen: &dyn Screen) {
    let mut collapsed: Vec<&str> = model.tree_collapsed.iter().map(String::as_str).collect();
    collapsed.sort_unstable();
    let entries = [
        ("tree", Value::Array(tree_rows(model, screen))),
        ("tree_cursor", json!(model.tree_cursor)),
        ("collapsed", json!(collapsed)),
        ("buffer", buffer(model)),
        ("find", find(model)),
        ("filter", filter(model)),
        // How many files the review filter hides while the tree shows only what needs review.
        (
            "needs_review",
            json!(model.needs_review().then(|| model.review_hidden())),
        ),
        ("picker", picker(model)),
        ("selection", selection(model)),
        ("selected_text", json!(model.selected_text())),
        ("trusted", json!(model.trust.granted())),
        ("live", live(model)),
    ];
    answer.extend(entries.map(|(key, value)| (key.to_owned(), value)));
}

/// What the selected file's data view does, or `null` while it is off: whether its versions
/// are being read, its entries show, with how many moves among them, or its text shows and
/// why.
fn data(model: &Model) -> Value {
    match model.data_state() {
        None => Value::Null,
        Some(DataState::Reading) => json!({ "state": "reading" }),
        Some(DataState::Shown {
            entries,
            moves,
            entry,
            pointer,
            text_only,
        }) => json!({
            "state": "shown",
            "entries": entries,
            "moves": moves,
            "entry": entry,
            "pointer": pointer,
            "text_only": text_only,
        }),
        Some(DataState::Fallback(reason)) => json!({ "state": "fallback", "reason": reason }),
    }
}

/// What a review that follows the working tree shows besides its diff, or `null`: the branch
/// and base of the capture on screen, its pull request, and what keeps it from updating.
fn live(model: &Model) -> Value {
    let Some(live) = model.live_state() else {
        return Value::Null;
    };
    json!({
        "subject": live
            .subject
            .map(|subject| crate::model::branch_and_base(subject, live.unknown)),
        "pull_request": live
            .pull_request
            .and_then(|found| found.pull_request.as_ref())
            .map(|pull_request| pull_request.number),
        "lookup": live.lookup,
        "updating": live.updating,
        "busy": live.busy.map(|busy| busy.to_string()),
        "replaced": model.replaced().map(|replaced| format!("{replaced:?}")),
        "filtered": live.left_out.filtered.len(),
        "unreadable": live.left_out.unreadable.len(),
    })
}

/// The diff's screen rows in `range`: the row each shows a piece of, where it comes from, what
/// it is, where it is and its text: a line's piece, a folded unit's rule in the state its frame
/// shows, or any other note's own text.
fn diff_rows(model: &Model, screen: &dyn Screen, range: Range<usize>) -> Vec<Value> {
    range
        .filter_map(|index| {
            let row = model.rows.row_on_screen(index)?;
            let line = row.piece.row;
            let shown = |column| model.diff_shown(&row, column);
            // Where a row's code is in each file: one line across the width, or both sides.
            let code = match &row.body {
                Body::Code(cell) => json!({
                    "head": cell.head.as_ref().map(|head| head.line),
                    "base": cell.base,
                }),
                Body::Pair(pair) => json!({
                    "left": side(pair.left.as_ref(), shown(Column::Left)),
                    "right": side(pair.right.as_ref(), shown(Column::Right)),
                }),
                Body::Note(_) => Value::Null,
            };
            // A note's own text, the same in every front end, rather than what each draws of
            // it.
            let text = match &row.body {
                Body::Pair(_) => String::new(),
                Body::Code(_) => shown(Column::Whole).unwrap_or_default().to_owned(),
                Body::Note(note) if note.folded => {
                    note.rule_label(row.hunk.and_then(|hunk| model.hunk_badge(hunk)))
                }
                Body::Note(note) => note.text.clone(),
            };
            Some(json!({
                "row": index,
                "source": row.source,
                "kind": format!("{:?}", row.kind()),
                "hunk": row.hunk,
                "y": screen.row_y(index),
                "text": text.chars().take(80).collect::<String>(),
                "tag": row.note().and_then(|note| note.tag.clone()),
                "scope": row.note().and_then(|note| note.scope.clone()),
                "code": code,
                "line": line,
            }))
        })
        .collect()
}

/// A side of a pair: its kind, both positions and the text the screen row draws of it,
/// `shown`, or `null` for padding.
fn side(cell: Option<&Cell>, shown: Option<&str>) -> Value {
    cell.map_or(Value::Null, |cell| {
        json!({
            "kind": format!("{:?}", cell.kind),
            "head": cell.head.as_ref().map(|head| head.line),
            "base": cell.base,
            "text": shown.unwrap_or_default().chars().take(60).collect::<String>(),
        })
    })
}

/// The visible tree rows, each with its change kind, its progress and where it is.
fn tree_rows(model: &Model, screen: &dyn Screen) -> Vec<Value> {
    let palette = crate::paint::Palette::of(model);
    model
        .visible_tree()
        .iter()
        .enumerate()
        .filter_map(|(position, &index)| {
            let node = model.tree.get(index)?;
            let row = crate::paint::files::tree_row(model, &palette, position)?;
            Some(json!({
                "path": node.path,
                "kind": format!("{:?}", node.kind),
                "change": node.change.as_ref().map(|change| change.kind.letter().to_string()),
                "progress": format!("{:?}", Progress::of(&node.counts)),
                "marked": row.edge.is_some(),
                "y": screen.tree_y(position),
            }))
        })
        .collect()
}

/// The file buffer: its title, the scopes and line at its cursor and the hunk there.
fn buffer(model: &Model) -> Value {
    json!(model.buffer.as_ref().map(|buffer| {
        json!({
            "title": buffer.title(),
            "scope": buffer.scope(),
            "row": buffer.cursor.row,
            "col": buffer.cursor.col,
            "line": buffer.line(buffer.cursor.row).chars().take(80).collect::<String>(),
            "hunk": model.buffer_hunk(),
            "back": buffer.previous.is_some(),
        })
    }))
}

/// The `/` search of the diff or the buffer.
fn find(model: &Model) -> Value {
    json!(model.find.as_ref().map(|find| {
        let on = model.current_match_of(find.target);
        let current = on.and_then(|index| find.matches.get(index));
        json!({
            "target": format!("{:?}", find.target),
            "query": find.query,
            "matches": find.matches.len(),
            "current": on,
            "current_column": current.map(|found| format!("{:?}", found.column)),
            "current_file": current.and_then(|found| {
                if find.target == Mode::Buffer {
                    model.buffer.as_ref().map(crate::model::buffer::Buffer::title)
                } else {
                    model.rows.row(found.row).and_then(|row| model.rows.files.get(row.file))
                        .map(|section| section.path.as_str())
                }
            }),
            "editing": find.editing,
        })
    }))
}

/// The tree's `/` filter.
fn filter(model: &Model) -> Value {
    json!(model.filter.as_ref().map(|filter| {
        json!({
            "query": filter.query,
            "editing": filter.editing,
        })
    }))
}

/// The open picker and its first entries.
fn picker(model: &Model) -> Value {
    json!(model.picker.as_ref().map(|picker| {
        let entries: Vec<Value> = picker
            .entries()
            .iter()
            .take(8)
            .map(|entry| {
                json!({
                    "path": entry.path,
                    "line": entry.line,
                    "text": entry.text.chars().take(80).collect::<String>(),
                    "changed": entry.change.is_some(),
                })
            })
            .collect();
        json!({
            "kind": format!("{:?}", picker.kind),
            "scope": format!("{:?}", picker.scope),
            "query": picker.query,
            "editing": picker.editing,
            "searching": picker.searching,
            "count": picker.entries().len(),
            "truncated": picker.results.as_ref().is_some_and(|results| results.truncated),
            "selected": picker.selected,
            "entries": entries,
        })
    }))
}

/// The text selection in the diff or the buffer.
fn selection(model: &Model) -> Value {
    json!(model.selection().map(|selection| {
        json!({
            "pane": format!("{:?}", selection.pane),
            "column": format!("{:?}", selection.column),
            "anchor": [selection.anchor.row, selection.anchor.col],
            "head": [selection.head.row, selection.head.col],
        })
    }))
}

/// The selected file's image comparison, as its labels read: each version's name, detail and
/// note, whether the head shows its changed pixels, and the line under them.
fn comparison(model: &Model) -> Value {
    let Some(shown) = crate::paint::images::comparison(model, &Palette::of(model)) else {
        return Value::Null;
    };
    let version = |version: &crate::paint::images::VersionPaint| {
        json!({
            "detail": version.detail.text,
            "note": version.note.as_ref().map(|note| &note.text),
            "size": version.drawing.as_ref().map(|drawing| drawing.raster.dimensions()),
        })
    };
    json!({
        "base": version(&shown.base),
        "head": version(&shown.head),
        "tinted": shown.tinted,
        "status": shown
            .status
            .iter()
            .map(|piece| piece.text.as_str())
            .collect::<String>(),
    })
}

/// The page viewer, while it shows: the line over its rows, and each row it draws with each
/// side's label, whether its page rendered and what shows in its place.
fn viewer(model: &Model) -> Value {
    let Some(shown) = crate::paint::pages::pages(model, &Palette::of(model)) else {
        return Value::Null;
    };
    let text = |pieces: &[crate::paint::Piece]| -> String {
        pieces.iter().map(|piece| piece.text.as_str()).collect()
    };
    let side = |side: &crate::paint::pages::SidePaint| {
        json!({
            "label": text(&side.label),
            "rendered": side.drawing.is_some(),
            "note": side.note.as_ref().map(|note| &note.text),
        })
    };
    json!({
        "header": text(&shown.header),
        "rows": shown.rows.iter().map(|row| json!({
            "pair": row.pair,
            "base": side(&row.base),
            "head": side(&row.head),
        })).collect::<Vec<Value>>(),
    })
}

/// The look on screen and the settings list.
fn view_state(model: &Model, screen: &dyn Screen) -> Value {
    let look = model.look();
    json!({
        "overlay": model.overlay.map(|overlay| format!("{overlay:?}")),
        "token_emphasis": look.token_emphasis,
        "diff_style": look.style.name,
        "theme": look.theme.name,
        "layout": look.layout.name(),
        "effective_layout": model.rows.presentation.layout.name(),
        "density": look.density.name(),
        "effective_density": model.rows.presentation.density.name(),
        "approved": model.folds.approved.name(),
        "view": look.view.name(),
        "effective_view": model.rows.presentation.view.name(),
        "wrap": look.wrap,
        "hunk_position": look.hunk_position.name(),
        "cross_files": look.cross_files,
        "style": {
            "syntax": look.style.syntax,
            "background": look.style.background.name(),
            "change_bar": look.style.change_bar,
        },
        "applied_theme": model.settings.appearance.applied.theme.name,
        "previewing": model.previewing(),
        "settings": settings(model, screen),
    })
}

/// The open settings list: its geometry, its search, the entry under its cursor and how many
/// entries show.
fn settings(model: &Model, screen: &dyn Screen) -> Value {
    let Some(panel) = &model.settings_panel else {
        return Value::Null;
    };
    let shown = model.shown_entries();
    json!({
        "geometry": screen.settings(),
        "query": panel.query,
        "searching": panel.searching,
        "cursor": shown
            .iter()
            .find(|entry| entry.choice == panel.cursor)
            .map(|entry| format!("{}: {}", entry.section, entry.label)),
        "entries": shown.len(),
    })
}
