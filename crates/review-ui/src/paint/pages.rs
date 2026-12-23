//! review-gui's page viewer: what each row in view, and one more on either side, labels and
//! draws, where the model's layout puts each page, and the line over the rows.
//!
//! Each side is labelled with its own page number, the head's with what changed: the pages'
//! text and place at once, their size where it differs, and their pixels once they rendered.
//! A page the pair lacks says so in its place; one not rendered yet leaves its place empty.
//! A page wider than the part of its column that shows pans within it, at most until its right
//! edge shows, and a narrower one is centered in it.

use std::sync::Arc;

use crate::images::{Changes, Drawing, Extent, Version};
use crate::model::Model;
use crate::model::compare::{Page, Pair};
use crate::model::viewer::{PageView, PairSizes, Pixels};
use crate::paint::{Palette, Piece, Weight};
use crate::pdf::{PageKind, Pages};

/// What the page viewer draws.
#[derive(Debug, Clone, PartialEq)]
pub struct PagesPaint {
    /// The line over the rows: which pairs show of how many, and the zoom.
    pub header: Vec<Piece>,
    /// The rows that show and one more on either side, top to bottom.
    pub rows: Vec<RowPaint>,
}

/// One page pair's row.
#[derive(Debug, Clone, PartialEq)]
pub struct RowPaint {
    /// The pair's index among the PDF's pairs.
    pub pair: usize,
    /// The base's page.
    pub base: SidePaint,
    /// The head's page.
    pub head: SidePaint,
}

/// One side of a row: its label over its column, and its page.
#[derive(Debug, Clone, PartialEq)]
pub struct SidePaint {
    /// Where its label goes: the column's left edge and the label's top.
    pub label_at: Point,
    /// The label, such as `Base 2/6`, the head's followed by what changed.
    pub label: Vec<Piece>,
    /// Where its page goes, none for a page the pair lacks.
    pub page: Option<PagePlace>,
    /// The page's render, once it rendered.
    pub drawing: Option<Drawing>,
    /// What shows in the page's place instead, at the top of its column.
    pub note: Option<Piece>,
}

/// A point in the viewport, from its top left, in the front end's units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    /// From the left.
    pub x: f32,
    /// From the top.
    pub y: f32,
}

/// Where a page goes in the viewport.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PagePlace {
    /// The part of the viewport the page shows through: its column, as high as the page.
    pub clip: Bounds,
    /// The whole page, which reaches past the clip once zoomed past the column's width.
    pub page: Bounds,
}

/// A box in the viewport, from its top left, in the front end's units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bounds {
    /// Its top left corner.
    pub origin: Point,
    /// Its size.
    pub size: Extent,
}

/// What the page viewer draws, once its viewport was measured.
#[must_use]
pub fn pages(model: &Model, palette: &Palette) -> Option<PagesPaint> {
    let view = model.page_view()?;
    let PageView {
        viewer,
        layout,
        pages,
        ..
    } = &view;
    let offset = layout.offset(viewer.top);
    let visible = layout.visible(offset);
    let count = pages.pairs.len();
    let zoom = if (viewer.zoom - 1.0).abs() < f32::EPSILON {
        "fit width".to_owned()
    } else {
        format!("{:.0}%", viewer.zoom * 100.0)
    };
    let shown = match (visible.start + 1, visible.end) {
        (first, last) if first >= last => format!("page pair {last} of {count}"),
        (first, last) => format!("page pairs {first}–{last} of {count}"),
    };
    let header = vec![
        Piece::new(shown, palette.dim),
        Piece::new(" · ", palette.faint),
        Piece::new(zoom, palette.dim),
    ];
    // A row more on either side, laid out as it will show once scrolled to.
    let drawn = visible.start.saturating_sub(1)..(visible.end + 1).min(count);
    let tinted = model.changed_pixels_shown();
    let rows = drawn
        .filter_map(|index| row(&view, index, tinted, palette))
        .collect();
    Some(PagesPaint { header, rows })
}

/// Pair `index`'s row of `view`, its head tinted where its pixels changed when `tinted`.
fn row(view: &PageView<'_>, index: usize, tinted: bool, palette: &Palette) -> Option<RowPaint> {
    let PageView {
        viewer,
        layout,
        pages,
        kept,
    } = view;
    let row = layout.rows.get(index)?;
    let pair = pages.pairs.get(index)?;
    let sizes = PairSizes::of(pages, index);
    let key = Pair {
        page: Some(Page {
            base: pair.base,
            head: pair.head,
        }),
        ..viewer.pair().clone()
    };
    let render = kept.render(&key);
    let label_y = row.top + layout.viewport.gap - layout.offset(viewer.top);
    let page_y = label_y + layout.viewport.label;
    let [base_column, head_column] = layout.clips();
    let side = |column: f32, size: Option<Extent>, version: Option<&Version>| {
        let page = size.map(|size| {
            let size = Extent {
                width: size.width * row.scale,
                height: size.height * row.scale,
            };
            PagePlace {
                clip: Bounds {
                    origin: Point {
                        x: column,
                        y: page_y,
                    },
                    size: Extent {
                        width: layout.clip,
                        height: size.height,
                    },
                },
                page: Bounds {
                    origin: Point {
                        x: layout.page_left(column, viewer.pan, size.width),
                        y: page_y,
                    },
                    size,
                },
            }
        });
        let (drawing, note) = match (size, version) {
            (None, _) => (None, Some("No paired page")),
            (Some(_), Some(Version::Image(picture))) => {
                let drawing = Drawing {
                    raster: Arc::clone(&picture.raster),
                    marks: None,
                };
                (Some(drawing), None)
            }
            (Some(_), Some(Version::Absent) | None) => (None, None),
            (Some(_), Some(_)) => (None, Some("could not be rendered")),
        };
        SidePaint {
            label_at: Point {
                x: column,
                y: label_y,
            },
            label: Vec::new(),
            page,
            drawing,
            note: note.map(|note| Piece::new(note, palette.faint).italicized()),
        }
    };
    let mut base = side(base_column, sizes.base, render.map(|render| &render.base));
    let mut head = side(head_column, sizes.head, render.map(|render| &render.head));
    if tinted
        && let Some(drawing) = &mut head.drawing
        && let Some(Changes::Pixels {
            marks,
            changed: 1..,
            ..
        }) = render.map(|render| &render.changes)
    {
        drawing.marks = Some(Arc::clone(marks));
    }
    let name = |name: &str, page: Option<u32>, of: u32| {
        page.map(|page| {
            Piece::new(format!("{name} {}/{of}", page + 1), palette.text).weighted(Weight::Bold)
        })
    };
    base.label.extend(name("Base", pair.base, pages.base));
    head.label.extend(name("Head", pair.head, pages.head));
    for mark in marks(pages, index, sizes, kept.seen(&key), palette) {
        if !head.label.is_empty() {
            head.label.push(Piece::new(" · ", palette.faint));
        }
        head.label.push(mark);
    }
    Some(RowPaint {
        pair: index,
        base,
        head,
    })
}

/// What changed between pair `index`'s pages of `pages`, whose sizes are `sizes`: their text
/// or place, their size where it differs, and their pixels once `seen`.
fn marks(
    pages: &Pages,
    index: usize,
    sizes: PairSizes,
    seen: Option<Pixels>,
    palette: &Palette,
) -> Vec<Piece> {
    let Some(pair) = pages.pairs.get(index) else {
        return Vec::new();
    };
    let (text, changed) = match pair.kind {
        PageKind::Same => ("same text", false),
        PageKind::NoText => ("no text", false),
        PageKind::LineBreaks => ("line breaks differ", false),
        PageKind::Moved => ("text moved", true),
        PageKind::Changed => ("text changed", true),
        PageKind::Added => ("added page", true),
        PageKind::Removed => ("removed page", true),
        PageKind::Reordered => ("reordered", true),
        PageKind::Unmatched => ("unmatched page", true),
    };
    let mark = |text: String, changed: bool| {
        Piece::new(
            text,
            if changed {
                palette.changed
            } else {
                palette.dim
            },
        )
    };
    let mut marks = vec![mark(text.to_owned(), changed)];
    match (sizes.base, sizes.head, seen) {
        (Some(base), Some(head), _) if base != head => {
            marks.push(mark("size changed".to_owned(), true));
        }
        (_, _, Some(Pixels::Changed { changed, total })) => marks.push(mark(
            format!(
                "{} of pixels changed",
                crate::paint::images::share(changed, total)
            ),
            true,
        )),
        (_, _, Some(Pixels::Same)) => marks.push(mark("same pixels".to_owned(), false)),
        (_, _, Some(Pixels::NotCompared) | None) => {}
    }
    marks
}
