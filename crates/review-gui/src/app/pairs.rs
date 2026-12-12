//! The side-by-side diff: each row a base line beside a head line, each half a fixed viewport
//! with its own gutter, and one text offset that every row's text shares.
//!
//! The list itself never scrolls sideways here: that would carry the gutters and the middle
//! divider off screen.
//! Instead, the code of every row (both halves, and nested lines across the width) moves left
//! by one offset inside its own clipped area, so line numbers, signs and the divider always
//! stay put.
//! The tool's own rows (hunk headers, gaps, notes and moves) move with the code only as far as
//! their text runs past its room, so one that fits never moves, what a hunk is and where a move
//! goes stay in view however far the code is panned, and a long note's end comes into view.
//! How far the code can move is the largest overflow of any half or full-width line of code or
//! of the tool's rows, and showing another file starts it back at the left edge.
//! The model keeps the offset in code cells ([`review_ui::frame::TextPan`]); the window measures
//! how far it can go.

use gpui::prelude::*;
use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::{Arc, Weak};

use gpui::{
    AnyElement, App, Bounds, Div, Pixels, TextAlign, TextRun, Window, canvas, div, fill,
    pattern_slash, point, px, size,
};
use gpui_component::h_flex;
use review_ui::color::Hsla;
use review_ui::frame::CodeWidths;
use review_ui::paint::Palette;
use review_ui::paint::annotation::NotePan;
use review_ui::paint::code::{CLIP, Changes, ClipMark, Clips, Frame};
use review_ui::rows::{Cell as RowCell, Layout, Pair, Row};
use review_ui::text::{Column, Pane};

use super::measure::DIVIDER;
use super::render::frame_bar;
use super::select::{CutOff, SLACK, SelectedRegions, cut_off};
use super::{PaintedLine, ReviewApp};
use crate::color::to_gpui;

/// Code widths observed as the virtual list paints the current rows and font.
#[derive(Default)]
pub(super) struct WidthCache {
    rows: Weak<Layout>,
    code_size: f32,
    syntax: bool,
    pub widest: Rc<Cell<CodeWidths>>,
}

impl WidthCache {
    fn matches(&self, rows: &Arc<Layout>, size: f32, syntax: bool) -> bool {
        std::ptr::eq(self.rows.as_ptr(), Arc::as_ptr(rows))
            && self.code_size.to_bits() == size.to_bits()
            && self.syntax == syntax
    }

    pub(super) fn widths(&self, rows: &Arc<Layout>, size: f32, syntax: bool) -> CodeWidths {
        if self.matches(rows, size, syntax) {
            self.widest.get()
        } else {
            CodeWidths::default()
        }
    }

    pub(super) fn follow(&mut self, rows: &Arc<Layout>, size: f32, syntax: bool) {
        if !self.matches(rows, size, syntax) {
            self.rows = Arc::downgrade(rows);
            self.code_size = size;
            self.syntax = syntax;
            self.widest = Rc::default();
        }
    }

    pub(super) fn probe(&self, column: Column, estimate: f32) -> WidthProbe {
        WidthProbe {
            widest: Rc::clone(&self.widest),
            column,
            estimate,
        }
    }
}

/// An observation of a line that has actually been laid out.
#[derive(Clone)]
pub(super) struct WidthProbe {
    widest: Rc<Cell<CodeWidths>>,
    column: Column,
    estimate: f32,
}

impl WidthProbe {
    pub(super) fn observe(&self, width: Pixels) {
        let width = f32::from(width);
        let mut widest = self.widest.get();
        let column = match self.column {
            Column::Whole => &mut widest.full,
            Column::Left | Column::Right => &mut widest.half,
        };
        if width > self.estimate.max(*column) {
            *column = width;
            self.widest.set(widest);
        }
    }
}

impl ReviewApp {
    /// How far the diff's code has moved left, in pixels.
    pub(super) fn text_offset_px(&self) -> f32 {
        super::scroll::narrow(self.code_offset() * f64::from(self.sizes().code_cell()))
    }

    /// `content`, the code of a full-width row with `changes` that gpui lays out as `painted`,
    /// clipped to the room it has and moved by the diff's text offset, with its clip markers
    /// over its edges on the line's opaque `background`.
    pub(super) fn shifted(
        &self,
        content: Div,
        painted: PaintedLine,
        changes: Changes,
        background: Hsla,
        column: Column,
    ) -> Div {
        let room = div().relative().flex_1().min_w_0().h_full();
        let content = content.h_full().ml(px(-self.text_offset_px()));
        let code_cell = self.sizes().code_cell();
        let regions = Rc::clone(&self.selected_regions);
        let editor = self.palette().background;
        let clip_frames = self.clip_frames.clone().filter(|_| column != Column::Left);
        before_markers(
            room,
            content,
            0.0,
            [background, editor],
            code_cell,
            regions,
            move |room, marker| {
                let clips = measured_clips(&changes, &painted, room, marker);
                if let Some(frames) = clip_frames
                    && let Some(right) = &clips.right
                {
                    frames.right_marker(right);
                }
                clips
            },
        )
    }

    /// `content`, the text of one of the tool's own rows, in the room up to the list's right
    /// edge: moved left with the code as `pan` says, with the clip marker over the right edge,
    /// on the row's opaque `background`, while some of it is still cut.
    pub(super) fn noted(
        &self,
        content: Div,
        pan: NotePan,
        background: Hsla,
        colors: &Palette,
    ) -> Div {
        let code_cell = self.sizes().code_cell();
        let shift = super::scroll::narrow(pan.shift * f64::from(code_cell));
        let clips = Clips {
            left: None,
            right: pan.cut.then(|| ClipMark::quiet(colors)),
        };
        let kept = if pan.cut { code_cell.round() } else { 0.0 };
        let room = div().relative().flex_1().min_w_0().h_full();
        let content = content.h_full().ml(px(-shift));
        let regions = Rc::clone(&self.selected_regions);
        before_markers(
            room,
            content,
            kept,
            [background, colors.background],
            code_cell,
            regions,
            move |_, _| clips,
        )
    }

    /// `content`, the text of one of the tool's own rows that never runs past its room, such as
    /// a gap's count, clipped to the room it has; unchanged in the unified layout.
    pub(super) fn clipped(&self, content: Div) -> Div {
        if !self.side_by_side() {
            return content;
        }
        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .child(content.h_full())
    }

    /// A paired row: the frame bar, the base half, the divider and the head half.
    pub(super) fn pair_row(
        &self,
        index: usize,
        line: &Row,
        pair: &Pair,
        frame: Frame,
        colors: &Palette,
    ) -> AnyElement {
        let half =
            |cell: Option<&RowCell>, column| self.half(index, line, cell, column, frame, colors);
        let left = half(pair.left.as_ref(), Column::Left);
        let right = half(pair.right.as_ref(), Column::Right);
        h_flex()
            .w_full()
            .h(px(self.sizes().row_height()))
            .whitespace_nowrap()
            .when_some(frame.band(colors).map(to_gpui), gpui::Styled::bg)
            .child(frame_bar(frame, colors))
            .child(left)
            .child(
                div()
                    .w(px(DIVIDER))
                    .h_full()
                    .flex_none()
                    .bg(to_gpui(colors.hairline)),
            )
            .child(right)
            .into_any_element()
    }

    /// One half of a paired row: a line's gutter, sign and text on its background, or padding
    /// where the side has no line.
    fn half(
        &self,
        index: usize,
        line: &Row,
        cell: Option<&RowCell>,
        column: Column,
        frame: Frame,
        colors: &Palette,
    ) -> Div {
        let base = div().flex_1().min_w_0().h_full().flex().items_center();
        let Some(cell) = cell else {
            return base.bg(pattern_slash(to_gpui(colors.hairline), 1.0, 6.0));
        };
        let (parts, layout) = self.code_cell(index, line, cell, column, frame.band(colors), colors);
        let painted = layout.clone();
        self.painted
            .borrow_mut()
            .insert((Pane::Diff, column, index), layout);
        let behind = parts.behind;
        base.when_some(parts.background, gpui::Styled::bg)
            .when_some(parts.text_color, gpui::Styled::text_color)
            .child(parts.gutter)
            .child(parts.sign)
            .child(self.shifted(
                h_flex().child(parts.text).children(parts.blank),
                painted,
                parts.changes,
                behind,
                column,
            ))
    }
}

/// The opaque color behind a line of code: `layers` (such as its hunk's band and its own
/// background) laid on the editor background in order, as gpui blends them.
pub(super) fn line_background(colors: &Palette, layers: &[Option<Hsla>]) -> Hsla {
    layers
        .iter()
        .flatten()
        .fold(colors.background.to_rgb(), |below, &color| {
            review_ui::paint::composite(below, color)
        })
        .into()
}

/// `content` in `room`, centered across its height and clipped short of the right edge by
/// `kept` pixels, with the clip markers `clips` decides from the room's bounds once gpui placed
/// it, and the width of a marker, code cells being `code_cell` pixels wide: over the room's
/// edges, on the line's opaque `background` or the mark of the change they hide, in a color that
/// reads there against the editor's background `editor`.
///
/// A marker decided before layout keeps its cell clear of the content, so the text under it
/// never counts as shown; one decided from the laid out text covers it, and takes its cell out
/// of the selected `regions`, so a right click on it copies nothing.
pub(super) fn before_markers(
    room: Div,
    content: impl IntoElement,
    kept: f32,
    [background, editor]: [Hsla; 2],
    code_cell: f32,
    regions: SelectedRegions,
    clips: impl FnOnce(Bounds<Pixels>, Pixels) -> Clips + 'static,
) -> Div {
    let width = px(code_cell.round());
    let markers = canvas(
        |_, _, _| {},
        move |room, (), window, cx| {
            let Clips { left, right } = clips(room, width);
            let size = size(width, room.size.height);
            for (marker, left) in [(left, room.left()), (right, room.right() - width)] {
                if let Some(marker) = marker {
                    let at = Bounds::new(point(left, room.top()), size);
                    super::select::uncover(&regions, at);
                    paint_marker(window, cx, at, marker, [background, editor]);
                }
            }
        },
    );
    room.child(
        div()
            .absolute()
            .top_0()
            .bottom_0()
            .left_0()
            .right(px(kept))
            .overflow_hidden()
            .flex()
            .items_center()
            .child(content),
    )
    .child(markers.absolute().inset_0())
}

/// The clip markers of a line of code with `changes` that gpui laid out as `painted` in
/// `room`, keeping `marker` pixels at the right edge for its marker where it runs past: the
/// glyphs it drew whole decide them, measured where they show, since a code font need not give
/// every character the same width.
fn measured_clips(
    changes: &Changes,
    painted: &PaintedLine,
    room: Bounds<Pixels>,
    marker: Pixels,
) -> Clips {
    let layout = &painted.layout;
    let origin = layout.bounds().origin;
    let lines = layout.line_layouts();
    // Only a line that runs past an edge is measured glyph by glyph.
    let width = lines
        .first()
        .map_or(px(0.0), |line| line.unwrapped_layout.width);
    if let Some(probe) = &painted.width_probe {
        probe.observe(width);
    }
    if origin.x >= room.left() - SLACK && origin.x + width <= room.right() + SLACK {
        return Clips::default();
    }
    let laid = super::select::laid_out(origin, layout.line_height(), &lines);
    let CutOff { left, right } = cut_off(&laid, room, marker);
    let line = &painted.line;
    let bytes = |shown: Vec<Range<usize>>| -> Vec<Range<usize>> {
        shown
            .into_iter()
            .map(|range| line.byte_at_shown(range.start)..line.byte_at_shown(range.end))
            .collect()
    };
    changes.clips(&bytes(left), &bytes(right))
}

/// Paints `marker` over the cell `at`, on the opaque `background` or the mark it stands on, in a
/// color that reads there against the editor's background `editor`.
fn paint_marker(
    window: &mut Window,
    cx: &mut App,
    at: Bounds<Pixels>,
    marker: ClipMark,
    [background, editor]: [Hsla; 2],
) {
    let background = marker.mark.map_or(background, |mark| {
        review_ui::paint::composite(background.to_rgb(), mark).into()
    });
    let color = review_ui::paint::composite(background.to_rgb(), marker.color).into();
    let color = review_ui::paint::readable(color, background, editor, |color| color);
    window.paint_quad(fill(at, to_gpui(background)));
    let style = window.text_style();
    let run = TextRun {
        len: CLIP.len(),
        font: style.font(),
        color: to_gpui(color),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let size = style.font_size.to_pixels(window.rem_size());
    let glyph = window
        .text_system()
        .shape_line(CLIP.into(), size, &[run], None);
    let origin = point(at.left() + (at.size.width - glyph.width) / 2.0, at.top());
    // A glyph that cannot be painted, as when the atlas is full, leaves the marker's mark.
    glyph
        .paint(origin, at.size.height, TextAlign::Left, None, window, cx)
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observed_widths_follow_the_rows_and_font() {
        let rows = Arc::new(Layout::default());
        let mut cache = WidthCache::default();
        cache.follow(&rows, 17.0, true);
        let full = cache.probe(Column::Whole, 200.0);
        full.observe(Pixels::from(180.0));
        assert_eq!(cache.widest.get(), CodeWidths::default());
        full.observe(Pixels::from(240.0));
        cache
            .probe(Column::Left, 100.0)
            .observe(Pixels::from(125.0));
        cache
            .probe(Column::Right, 100.0)
            .observe(Pixels::from(106.0));
        cache.follow(&rows, 17.0, true);
        assert_eq!(
            cache.widths(&rows, 17.0, true),
            CodeWidths {
                full: 240.0,
                half: 125.0
            }
        );
        assert_eq!(cache.widths(&rows, 20.0, true), CodeWidths::default());
        assert_eq!(cache.widths(&rows, 17.0, false), CodeWidths::default());

        let other = Arc::new(Layout::default());
        assert_eq!(cache.widths(&other, 17.0, true), CodeWidths::default());
        cache.follow(&other, 17.0, true);
        full.observe(Pixels::from(300.0));
        assert_eq!(cache.widths(&other, 17.0, true), CodeWidths::default());
    }
}
