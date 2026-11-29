//! review-gui's page viewer: the selected PDF's page pairs read as one document, base beside
//! head, scrolled together.
//!
//! It shows the pairs the text diff's page navigator steps through, in its order, one row per
//! pair with both pages top-aligned under their labels, in one viewport the front end measures.
//! There is one place to scroll, the pair at the viewport's top and how far into its row, and one
//! sideways pan both columns share.
//! A row's height follows from the page sizes the PDF's read found, so every row has its final
//! height before any page renders.
//! A zoom of 1 fits the wider page of each pair to its column, at one scale for both its pages;
//! zooming and resizing keep the pair at the top where it was.
//!
//! Only the pairs in view render, one at a time in the job the image comparison takes, from the
//! bytes the read kept and at the comparison's fixed resolution, so zooming, resizing and the
//! tint reuse each render.
//! A render whose pair left the view stops at its next boundary, and one that ends with its pair
//! out of view lands nothing.
//! The renders kept are bounded in count and bytes, the least recently in view going first, and
//! those in view are never let go: once they fill the bounds, the rest of the view shows
//! placeholders until it moves, so a still view never renders a pair again.
//! What a rendered pair's pixels showed stays known after its render goes.
//!
//! Review state is untouched: the PDF stays one unit, approved in the diff or the files.

use std::collections::{HashMap, VecDeque};
use std::ops::Range;

use super::Model;
use super::compare::{Compared, Page, Pair};
use crate::images::{Changes, Comparison, Extent, Raster};
use crate::pdf::Pages;

/// The zooms `+` and `-` step through, as multiples of the size that fits each pair's wider
/// page to its column.
const ZOOMS: [f32; 8] = [0.5, 0.75, 1.0, 1.25, 1.5, 2.0, 3.0, 4.0];

/// The most page pairs whose renders are kept.
const KEPT: usize = 12;

/// The most bytes the kept renders' rasters take together, about four pairs of letter-sized
/// pages with their tint at the comparison's resolution.
const KEPT_BYTES: usize = 96 * 1024 * 1024;

/// The viewer's viewport as the front end measured it, in its units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    /// Its width.
    pub width: f32,
    /// Its height.
    pub height: f32,
    /// The height of the line that labels a row's pages above them.
    pub label: f32,
    /// The room above each row, under the last, and around and between the columns.
    pub gap: f32,
}

/// A place in the rows: pair `pair`'s row, `within` of its height below its top.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Anchor {
    pub(crate) pair: usize,
    pub(crate) within: f32,
}

/// One pair's row, in the front end's units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Row {
    /// Its top, below the first row's.
    pub(crate) top: f32,
    /// Its height: the gap above it, its labels and its taller page.
    pub(crate) height: f32,
    /// How large a point of its pages draws.
    pub(crate) scale: f32,
}

/// The rows laid out in one viewport at one zoom.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Layout {
    pub(crate) viewport: Viewport,
    /// One column's width.
    pub(crate) column: f32,
    pub(crate) rows: Vec<Row>,
    /// The height of every row and the gap under the last.
    pub(crate) height: f32,
}

/// The sizes of a pair's pages, in points; none for a page it lacks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PairSizes {
    pub(crate) base: Option<Extent>,
    pub(crate) head: Option<Extent>,
}

impl PairSizes {
    /// The sizes of pair `index` of `pages`.
    pub(crate) fn of(pages: &Pages, index: usize) -> Self {
        let pair = pages.pairs.get(index);
        let size =
            |sizes: &[Extent], page: Option<u32>| sizes.get(usize::try_from(page?).ok()?).copied();
        Self {
            base: size(&pages.base_sizes, pair.and_then(|pair| pair.base)),
            head: size(&pages.head_sizes, pair.and_then(|pair| pair.head)),
        }
    }

    /// The larger width and the larger height of its pages.
    fn largest(self) -> Extent {
        [self.base, self.head].into_iter().flatten().fold(
            Extent {
                width: 0.0,
                height: 0.0,
            },
            |largest, size| Extent {
                width: largest.width.max(size.width),
                height: largest.height.max(size.height),
            },
        )
    }
}

impl Layout {
    /// The rows of `pages` in `viewport` at `zoom`.
    fn of(pages: &Pages, viewport: Viewport, zoom: f32) -> Self {
        let column = ((viewport.width - 3.0 * viewport.gap) / 2.0).max(1.0) * zoom;
        let mut rows = Vec::with_capacity(pages.pairs.len());
        let mut top = 0.0;
        for index in 0..pages.pairs.len() {
            let largest = PairSizes::of(pages, index).largest();
            // Both pages at one scale, the wider filling its column; a pair without a size
            // takes only its labels.
            let scale = if largest.width > 0.0 {
                column / largest.width
            } else {
                0.0
            };
            let height = viewport.gap + viewport.label + largest.height * scale;
            rows.push(Row { top, height, scale });
            top += height;
        }
        Self {
            viewport,
            column,
            rows,
            height: top + viewport.gap,
        }
    }

    /// The width of both columns and the gaps around them.
    fn width(&self) -> f32 {
        3.0f32.mul_add(self.viewport.gap, 2.0 * self.column)
    }

    /// How far the rows scroll.
    fn max_offset(&self) -> f32 {
        (self.height - self.viewport.height).max(0.0)
    }

    /// How far the columns pan.
    fn max_pan(&self) -> f32 {
        (self.width() - self.viewport.width).max(0.0)
    }

    /// How far the rows scroll for `anchor` to be at the viewport's top, within how far they
    /// scroll.
    pub(crate) fn offset(&self, anchor: Anchor) -> f32 {
        let offset = self.rows.get(anchor.pair).map_or(self.height, |row| {
            anchor.within.mul_add(row.height, row.top)
        });
        offset.clamp(0.0, self.max_offset())
    }

    /// The place `offset` below the first row's top.
    fn anchor_at(&self, offset: f32) -> Anchor {
        let pair = self
            .rows
            .partition_point(|row| row.top <= offset)
            .saturating_sub(1);
        let within = self.rows.get(pair).map_or(0.0, |row| {
            ((offset - row.top) / row.height.max(f32::EPSILON)).clamp(0.0, 1.0)
        });
        Anchor { pair, within }
    }

    /// The rows any part of which shows with the rows scrolled `offset`.
    pub(crate) fn visible(&self, offset: f32) -> Range<usize> {
        let start = self
            .rows
            .partition_point(|row| row.top + row.height <= offset);
        let end = self
            .rows
            .partition_point(|row| row.top < offset + self.viewport.height);
        start..end.max(start)
    }

    /// Where the base's and the head's columns start, panned `pan`: centered while both fit
    /// the viewport, else moved left by the pan.
    pub(crate) fn columns(&self, pan: f32) -> [f32; 2] {
        let start = if self.width() < self.viewport.width {
            (self.viewport.width - self.width()) / 2.0
        } else {
            -pan
        };
        let base = start + self.viewport.gap;
        [base, base + self.column + self.viewport.gap]
    }
}

/// The page viewer over the selected PDF.
#[derive(Debug)]
pub(crate) struct Viewer {
    /// The PDF's blobs, whose pages it shows.
    pair: Pair,
    /// The place at the viewport's top.
    pub(crate) top: Anchor,
    /// The zoom, one of [`ZOOMS`].
    pub(crate) zoom: f32,
    /// How far the columns are panned left.
    pub(crate) pan: f32,
    /// The rows in the viewport last measured, at the zoom.
    pub(crate) layout: Option<Layout>,
}

impl Viewer {
    /// The PDF's blobs, whose pages it shows.
    pub(crate) fn pair(&self) -> &Pair {
        &self.pair
    }
}

/// What a rendered pair's pixels showed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pixels {
    /// `changed` of its `total` pixels changed.
    Changed { changed: u64, total: u64 },
    /// No pixel changed.
    Same,
    /// No pixels were compared: a page is missing, failed to render or has another size.
    NotCompared,
}

impl Pixels {
    /// What `changes` showed.
    fn of(changes: &Changes) -> Self {
        match changes {
            Changes::Pixels { changed: 0, .. } => Self::Same,
            Changes::Pixels { changed, total, .. } => Self::Changed {
                changed: *changed,
                total: *total,
            },
            Changes::Sizes | Changes::None => Self::NotCompared,
        }
    }
}

/// The page pairs the viewer rendered, and what their pixels showed.
#[derive(Debug, Default)]
pub(crate) struct Kept {
    /// The renders, the least recently in view first.
    renders: VecDeque<Compared>,
    /// What each pair rendered showed, kept after its render goes.
    seen: HashMap<Pair, Pixels>,
}

impl Kept {
    /// Lets go of every render and finding not of `pair`'s blobs.
    pub(super) fn retain(&mut self, pair: Option<&Pair>) {
        let of = |kept: &Pair| {
            pair.is_some_and(|pair| (&pair.base, &pair.head) == (&kept.base, &kept.head))
        };
        self.renders.retain(|compared| of(&compared.pair));
        self.seen.retain(|kept, _| of(kept));
    }

    /// The render of `pair`, while it is kept.
    pub(crate) fn render(&self, pair: &Pair) -> Option<&Comparison> {
        self.renders
            .iter()
            .find(|compared| compared.pair == *pair)
            .map(|compared| &compared.comparison)
    }

    /// What `pair`'s pixels showed, once it rendered.
    pub(crate) fn seen(&self, pair: &Pair) -> Option<Pixels> {
        self.seen.get(pair).copied()
    }

    /// Every raster kept.
    pub(crate) fn rasters(&self) -> impl Iterator<Item = &Raster> {
        self.renders
            .iter()
            .flat_map(|compared| compared.comparison.rasters())
    }

    /// Makes the renders of `shown` the most recently in view, in their order.
    fn touch(&mut self, shown: &[Pair]) {
        for pair in shown {
            if let Some(index) = self
                .renders
                .iter()
                .position(|compared| compared.pair == *pair)
                && let Some(compared) = self.renders.remove(index)
            {
                self.renders.push_back(compared);
            }
        }
    }

    /// Whether the renders of `shown` fill the bounds, so no other renders.
    fn full(&self, shown: &[Pair]) -> bool {
        let renders: Vec<&Compared> = self
            .renders
            .iter()
            .filter(|compared| shown.contains(&compared.pair))
            .collect();
        let bytes: usize = renders
            .iter()
            .map(|compared| bytes(&compared.comparison))
            .sum();
        renders.len() >= KEPT || bytes >= KEPT_BYTES
    }

    /// Keeps `compared` and what its pixels showed while it is among `shown`, and lets go of the
    /// least recently shown renders not in view while the renders are past the bounds.
    fn keep(&mut self, compared: Compared, shown: &[Pair]) {
        if !shown.contains(&compared.pair) {
            return;
        }
        self.seen.insert(
            compared.pair.clone(),
            Pixels::of(&compared.comparison.changes),
        );
        self.renders.push_back(compared);
        loop {
            let bytes: usize = self
                .renders
                .iter()
                .map(|compared| bytes(&compared.comparison))
                .sum();
            if self.renders.len() <= KEPT && bytes <= KEPT_BYTES {
                break;
            }
            let Some(index) = self
                .renders
                .iter()
                .position(|compared| !shown.contains(&compared.pair))
            else {
                break;
            };
            self.renders.remove(index);
        }
    }
}

/// How many bytes `comparison`'s rasters take.
fn bytes(comparison: &Comparison) -> usize {
    comparison
        .rasters()
        .map(|raster| raster.as_raw().len())
        .sum()
}

/// What the viewer shows, for its paint.
pub(crate) struct PageView<'a> {
    pub(crate) viewer: &'a Viewer,
    pub(crate) layout: &'a Layout,
    pub(crate) pages: &'a Pages,
    pub(crate) kept: &'a Kept,
}

impl Model {
    /// Whether the page viewer shows the selected PDF's pages.
    #[must_use]
    pub fn viewing_pages(&self) -> bool {
        self.pdfs.viewer.is_some() && self.shows_pdf()
    }

    /// What the viewer shows once its viewport was measured.
    pub(crate) fn page_view(&self) -> Option<PageView<'_>> {
        let viewer = self.pdfs.viewer.as_ref().filter(|_| self.viewing_pages())?;
        Some(PageView {
            viewer,
            layout: viewer.layout.as_ref()?,
            pages: self.pdfs.pages()?,
            kept: &self.pdfs.kept,
        })
    }

    /// The rasters the viewer keeps, which a front end that converts them may let go of the
    /// conversions of once they go.
    pub fn page_rasters(&self) -> impl Iterator<Item = &Raster> {
        self.pdfs.kept.rasters()
    }

    /// `P` in the files or the diff: opens the viewer over the selected PDF at the page pair the
    /// text diff shows; `P` or Esc in the viewer: closes it, back to the text where it was.
    pub(super) fn view_pages(&mut self) {
        if self.viewing_pages() {
            self.pdfs.viewer = None;
        } else if let Some(pair) = self.pdfs.wanted.clone().filter(|_| self.shows_pdf()) {
            self.pdfs.viewer = Some(Viewer {
                pair,
                top: Anchor {
                    pair: self.pdfs.page,
                    within: 0.0,
                },
                zoom: 1.0,
                pan: 0.0,
                layout: None,
            });
        } else {
            self.set_status("Only a changed PDF has pages to show.");
            return;
        }
        // The diff's comparison gives way to the viewer, and shows again after it.
        self.rebuild_in_place();
    }

    /// The viewer's viewport as the front end measured it this frame: lays the rows out again
    /// when it changed, keeping the pair at the top, and renders what shows.
    pub fn measure_pages(&mut self, viewport: Viewport) {
        let measured = self
            .pdfs
            .viewer
            .as_ref()
            .and_then(|viewer| viewer.layout.as_ref())
            .map(|layout| layout.viewport);
        if measured != Some(viewport) {
            self.lay_out_pages(viewport);
            self.render_pages();
        }
    }

    /// Lays the viewer's rows out in `viewport` at its zoom, keeping the pair at the top within
    /// how far the rows scroll, and the pan within how far the columns pan.
    fn lay_out_pages(&mut self, viewport: Viewport) {
        let Some(pages) = self.pdfs.pages().filter(|_| self.viewing_pages()) else {
            return;
        };
        let Some(viewer) = &self.pdfs.viewer else {
            return;
        };
        let layout = Layout::of(pages, viewport, viewer.zoom);
        let Some(viewer) = &mut self.pdfs.viewer else {
            return;
        };
        viewer.top = layout.anchor_at(layout.offset(viewer.top));
        viewer.pan = viewer.pan.clamp(0.0, layout.max_pan());
        viewer.layout = Some(layout);
    }

    /// The wheel over the viewer: scrolls its rows `down` and pans its columns `across`, in the
    /// front end's units.
    pub fn scroll_pages(&mut self, down: f32, across: f32) {
        let Some(Viewer {
            top,
            pan,
            layout: Some(layout),
            ..
        }) = &mut self.pdfs.viewer
        else {
            return;
        };
        *top = layout.anchor_at((layout.offset(*top) + down).clamp(0.0, layout.max_offset()));
        *pan = (*pan + across).clamp(0.0, layout.max_pan());
        self.render_pages();
    }

    /// `+` and `-` in the viewer: the next larger or smaller zoom, keeping the pair at the top.
    pub(super) fn step_zoom(&mut self, larger: bool) {
        let Some(viewer) = &self.pdfs.viewer else {
            return;
        };
        let zoom = viewer.zoom;
        let next = if larger {
            ZOOMS.into_iter().find(|&step| step > zoom)
        } else {
            ZOOMS.into_iter().rev().find(|&step| step < zoom)
        };
        match next {
            Some(next) => self.set_zoom(next),
            None if larger => self.set_status("The pages are as large as they zoom."),
            None => self.set_status("The pages are as small as they zoom."),
        }
    }

    /// `0` in the viewer: fits each pair's wider page to its column again, unpanned.
    pub(super) fn fit_pages(&mut self) {
        if let Some(viewer) = &mut self.pdfs.viewer {
            viewer.pan = 0.0;
        }
        self.set_zoom(1.0);
    }

    /// Zooms the viewer to `zoom`, keeping the pair at the top, and renders what shows.
    fn set_zoom(&mut self, zoom: f32) {
        let Some(viewer) = &mut self.pdfs.viewer else {
            return;
        };
        viewer.zoom = zoom;
        if let Some(viewport) = viewer.layout.take().map(|layout| layout.viewport) {
            self.lay_out_pages(viewport);
        }
        self.render_pages();
    }

    /// `}` and `{` in the viewer: puts the next pair's row at the top, or the previous one's,
    /// or the top of the pair at the top when it is scrolled into.
    pub(super) fn step_viewer(&mut self, forward: bool) {
        let Some(Viewer {
            top,
            layout: Some(layout),
            ..
        }) = &mut self.pdfs.viewer
        else {
            return;
        };
        let pair = if forward {
            top.pair + 1
        } else if top.within > 0.0 {
            top.pair
        } else {
            top.pair.saturating_sub(1)
        };
        // Where the rows can scroll to, which the last rows may not reach the top of.
        let next = layout.anchor_at(layout.offset(Anchor { pair, within: 0.0 }));
        if next == *top {
            self.set_status(if forward {
                "This is the last page."
            } else {
                "This is the first page."
            });
            return;
        }
        *top = next;
        self.render_pages();
    }

    /// `o` in the viewer: shows or hides the changed pixels over the heads in view, or says why
    /// there are none.
    pub(super) fn toggle_viewer_pixels(&mut self) {
        let changed = self
            .shown_page_pairs()
            .iter()
            .any(|pair| matches!(self.pdfs.kept.seen(pair), Some(Pixels::Changed { .. })));
        if changed || self.changed_pixels_shown() {
            self.flip_changed_pixels();
        } else {
            self.set_status("No page pair in view has changed pixels to tint.");
        }
    }

    /// The page pairs in view, top to bottom, each with the PDF's blobs.
    fn shown_page_pairs(&self) -> Vec<Pair> {
        let Some(view) = self.page_view() else {
            return Vec::new();
        };
        let PageView {
            viewer,
            layout,
            pages,
            ..
        } = view;
        layout
            .visible(layout.offset(viewer.top))
            .filter_map(|index| pages.pairs.get(index))
            .map(|pair| Pair {
                page: Some(Page {
                    base: pair.base,
                    head: pair.head,
                }),
                ..viewer.pair.clone()
            })
            .collect()
    }

    /// Whether the viewer shows `pair`'s pages.
    pub(super) fn page_pair_shown(&self, pair: &Pair) -> bool {
        self.shown_page_pairs().contains(pair)
    }

    /// Takes in a render of a page pair, keeping it while the viewer shows it.
    pub(super) fn page_pair_rendered(&mut self, compared: Compared) {
        let shown = self.shown_page_pairs();
        self.pdfs.kept.keep(compared, &shown);
    }

    /// Renders the first pair in view without a render, unless a job compares or renders a pair
    /// now or the renders in view fill the bounds; tells a render whose pair left the view that
    /// it is superseded.
    pub(super) fn render_pages(&mut self) {
        let shown = self.shown_page_pairs();
        self.pdfs.kept.touch(&shown);
        self.follow_renders();
        if self.images.busy() || self.pdfs.kept.full(&shown) {
            return;
        }
        if let Some(pair) = shown
            .into_iter()
            .find(|pair| self.pdfs.kept.render(pair).is_none())
        {
            self.start_comparing(pair);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::images::Version;
    use crate::pdf::{PageKind, PagePair, PageRead};
    use crate::rows::PageRows;

    /// A viewport 1030 wide and 600 high, with labels 20 high and gaps of 10, so each column is
    /// 500 wide at a zoom of 1.
    const VIEWPORT: Viewport = Viewport {
        width: 1030.0,
        height: 600.0,
        label: 20.0,
        gap: 10.0,
    };

    /// A page `width` × `height` points large.
    fn page(width: f32, height: f32) -> Extent {
        Extent { width, height }
    }

    /// Pages of the base and head sizes given, paired as `pairs` says by index.
    fn pages(base: &[Extent], head: &[Extent], pairs: &[(Option<u32>, Option<u32>)]) -> Pages {
        let read = |sizes: &[Extent]| -> Vec<PageRead> {
            sizes
                .iter()
                .map(|&size| PageRead {
                    text: String::new(),
                    size,
                })
                .collect()
        };
        Pages {
            pairs: pairs
                .iter()
                .map(|&(base, head)| PagePair {
                    base,
                    head,
                    kind: PageKind::Same,
                    rows: PageRows::Edits(Arc::new(Vec::new())),
                })
                .collect(),
            ..Pages::of(Some(&read(base)), Some(&read(head)))
        }
    }

    /// Each row's height follows its pages' sizes before anything renders: the wider page of a
    /// pair fills its column, both at its scale, so a landscape page beside a portrait one sets
    /// the scale and the portrait one the height.
    /// A page its rotation turns comes in turned, as `pdfium_reads_renders_and_refuses` shows.
    #[test]
    fn rows_follow_the_page_sizes() {
        let (portrait, landscape) = (page(200.0, 300.0), page(400.0, 200.0));
        let pages = pages(
            &[portrait, portrait, landscape],
            &[portrait, landscape, landscape, portrait],
            &[
                (Some(0), Some(0)),
                (Some(1), Some(1)),
                (Some(2), Some(2)),
                (None, Some(3)),
            ],
        );
        let layout = Layout::of(&pages, VIEWPORT, 1.0);
        assert_eq!(layout.column, 500.0);
        let heights: Vec<f32> = layout.rows.iter().map(|row| row.height).collect();
        // Portrait pages fill the column at 2.5 a point, 750 high; beside a landscape page the
        // portrait one draws at the landscape page's 1.25 a point; a pair of landscape pages is
        // 250 high; an added page fills the column alone.
        assert_eq!(heights, [780.0, 405.0, 280.0, 780.0]);
        let tops: Vec<f32> = layout.rows.iter().map(|row| row.top).collect();
        assert_eq!(tops, [0.0, 780.0, 1185.0, 1465.0]);
        assert_eq!(layout.height, 2255.0);
    }

    /// Scrolling finds the row at an offset by its top, and the rows in view are the ones any
    /// part of which shows.
    #[test]
    fn the_rows_in_view_are_found_by_offset() {
        let portrait = page(200.0, 300.0);
        let pairs: Vec<(Option<u32>, Option<u32>)> =
            (0..4).map(|page| (Some(page), Some(page))).collect();
        let layout = Layout::of(
            &pages(&[portrait; 4], &[portrait; 4], &pairs),
            VIEWPORT,
            1.0,
        );
        assert_eq!(
            layout.anchor_at(1170.0),
            Anchor {
                pair: 1,
                within: 0.5
            }
        );
        assert_eq!(layout.visible(0.0), 0..1);
        assert_eq!(layout.visible(500.0), 0..2);
        assert_eq!(layout.visible(780.0), 1..2);
        // The last row's bottom reaches the viewport's bottom, never past it.
        assert_eq!(
            layout.offset(Anchor {
                pair: 3,
                within: 0.5
            }),
            3130.0 - 600.0
        );
    }

    /// Zooming keeps the pair at the top where it was, and so does a resize: the place is the
    /// pair and how far into its row, which a new layout puts at the top again.
    #[test]
    fn zoom_and_resize_keep_the_pair_at_the_top() {
        let portrait = page(200.0, 300.0);
        let pairs: Vec<(Option<u32>, Option<u32>)> =
            (0..6).map(|page| (Some(page), Some(page))).collect();
        let pages = pages(&[portrait; 6], &[portrait; 6], &pairs);
        let fit = Layout::of(&pages, VIEWPORT, 1.0);
        let top = fit.anchor_at(fit.rows[2].top + fit.rows[2].height / 4.0);
        for layout in [
            Layout::of(&pages, VIEWPORT, 2.0),
            Layout::of(&pages, VIEWPORT, 0.5),
            Layout::of(
                &pages,
                Viewport {
                    width: 700.0,
                    ..VIEWPORT
                },
                1.0,
            ),
        ] {
            let offset = layout.offset(top);
            let kept = layout.anchor_at(offset);
            assert_eq!(kept.pair, 2);
            assert!((kept.within - 0.25).abs() < 1e-4, "{kept:?}");
        }
        // Zoomed in, the columns pan together; at the fit width they are centered.
        let zoomed = Layout::of(&pages, VIEWPORT, 2.0);
        assert_eq!(zoomed.max_pan(), 1000.0);
        assert_eq!(zoomed.columns(100.0), [-90.0, 920.0]);
        let small = Layout::of(&pages, VIEWPORT, 0.5);
        assert_eq!(small.columns(100.0), [260.0, 520.0]);
    }

    /// A render of page pair `page` whose one raster takes `bytes`, a row of pixels.
    fn render(page: u32, bytes: usize) -> Compared {
        let image = Version::Image(crate::images::Picture {
            size: crate::images::Size {
                format: String::new(),
                width: 1,
                height: 1,
            },
            raster: Arc::new(image::RgbaImage::new(u32::try_from(bytes / 4).unwrap(), 1)),
            first_frame: false,
        });
        Compared {
            pair: at(page),
            comparison: Comparison {
                base: image,
                head: Version::Absent,
                changes: Changes::None,
            },
        }
    }

    /// Page pair `page` of one PDF.
    fn at(page: u32) -> Pair {
        Pair {
            base: None,
            head: None,
            page: Some(Page {
                base: Some(page),
                head: Some(page),
            }),
        }
    }

    /// The renders kept are bounded in count and bytes, the least recently in view going first;
    /// those in view are never let go, and once they fill the bounds no other render is asked
    /// for, so a still view never renders a pair again; what a pair showed stays known after its
    /// render goes.
    #[test]
    fn renders_are_bounded_and_those_in_view_stay() {
        let mut kept = Kept::default();
        let quarter = KEPT_BYTES / 4;
        let shown = |pages: Range<u32>| -> Vec<Pair> { pages.map(at).collect() };
        for page in 0..4 {
            kept.keep(render(page, quarter), &shown(0..4));
        }
        assert!(kept.full(&shown(0..4)), "four quarters fill the bounds");
        // Scrolled on, a render past the bounds lets go of the oldest one out of view.
        kept.touch(&shown(2..5));
        kept.keep(render(4, quarter), &shown(2..5));
        assert!(kept.render(&at(0)).is_none());
        assert!(kept.render(&at(1)).is_some());
        assert_eq!(kept.seen(&at(0)), Some(Pixels::NotCompared));
        // Six pairs in view, each a quarter of the bounds: none in view goes, and a still view
        // asks for no more once they fill the bounds.
        let view = shown(0..6);
        for page in [0, 5] {
            kept.keep(render(page, quarter), &view);
        }
        assert!(view.iter().all(|pair| kept.render(pair).is_some()));
        assert!(kept.full(&view));
        // A render that lands out of view is not kept.
        kept.keep(render(9, 1), &view);
        assert!(kept.render(&at(9)).is_none());
        // Never more than the count, whatever the bytes.
        let mut small = Kept::default();
        let many = shown(0..20);
        for page in 0..20 {
            small.keep(render(page, 4), &shown(page..page + 1));
        }
        assert_eq!(small.renders.len(), KEPT);
        assert!(!small.full(&many[..1]));
    }

    /// A render the reviewer scrolls past stops before each page renders and between the two,
    /// letting go of pdfium.
    #[cfg(feature = "pdf")]
    #[test]
    fn a_render_superseded_between_its_pages_stops() {
        let pdf = crate::pdf::testing::pdf(&["One"]);
        let versions = super::super::pages::Versions {
            base: Some(pdf.clone()),
            head: Some(pdf),
        };
        let page = Page {
            base: Some(0),
            head: Some(0),
        };
        let rendered = super::super::pages::render_pair(&versions, page, &|| true);
        assert!(rendered.is_some_and(|comparison| comparison.has_image()));
        // Wanted before the base renders, and no longer before the head does.
        let asked = std::cell::Cell::new(0);
        let once = || {
            asked.set(asked.get() + 1);
            asked.get() <= 2
        };
        assert_eq!(
            super::super::pages::render_pair(&versions, page, &once),
            None
        );
    }
}
