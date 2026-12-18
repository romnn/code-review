//! The gpui forms of [`review_ui::paint`]'s pieces: text styles, weights and pieces of text.
//!
//! Code, and other text from the review such as paths and notes, shows as review-ui's
//! [`DisplayLine`] shows it, as review-tui draws it: control characters, bidi controls and
//! invisible characters as visible placeholders, which gpui's text shaping would otherwise
//! reorder text around or draw as nothing.

use std::ops::Range;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    Div, Font, FontStyle, FontWeight, HighlightStyle, StrikethroughStyle, StyledText,
    UnderlineStyle, div, px,
};
use review_ui::paint::display::DisplayLine;
use review_ui::paint::{self, Piece, Run, Style, Weight};

use crate::color::to_gpui;

/// The gpui weight of a piece's weight; `None` keeps the weight around it.
pub fn weight(weight: Weight) -> Option<FontWeight> {
    match weight {
        Weight::Regular => None,
        Weight::Semibold => Some(FontWeight::SEMIBOLD),
        Weight::Bold => Some(FontWeight::BOLD),
    }
}

/// The font `piece` draws in among text in `base`: `base` at the piece's weight, unless it is
/// regular, and in italics where it is, as [`piece`] and the panes' pieces style it.
pub fn font(base: &Font, piece: &Piece) -> Font {
    Font {
        weight: weight(piece.weight).unwrap_or(base.weight),
        style: if piece.italic {
            FontStyle::Italic
        } else {
            base.style
        },
        ..base.clone()
    }
}

/// The highlight style of a run's style, field for field.
pub fn highlight(style: &Style) -> HighlightStyle {
    let Style {
        color,
        background,
        bold,
        italic,
        underline,
        strikethrough,
    } = *style;
    HighlightStyle {
        color: color.map(to_gpui),
        background_color: background.map(to_gpui),
        font_weight: bold.then_some(FontWeight::BOLD),
        font_style: italic.then_some(FontStyle::Italic),
        underline: underline.map(|color| UnderlineStyle {
            thickness: px(1.0),
            color: Some(to_gpui(color)),
            wavy: false,
        }),
        strikethrough: strikethrough.then(|| StrikethroughStyle {
            thickness: px(1.0),
            color: color.map(to_gpui),
        }),
        ..HighlightStyle::default()
    }
}

/// The highlights of `runs`, for [`StyledText::with_highlights`].
pub fn highlights(runs: Vec<Run>) -> Vec<(Range<usize>, HighlightStyle)> {
    runs.into_iter()
        .map(|run| {
            let style = highlight(&run.style);
            (run.range, style)
        })
        .collect()
}

/// The runs of a line `len` bytes long, its `layers` over `ink` as review-ui flattens them,
/// each stretch's text in a color that reads on what the window draws it on, against the
/// editor's background `editor` ([`paint::readable`]): the line's own text between the runs
/// too.
pub fn readable_runs(
    len: usize,
    layers: &[paint::Layer],
    ink: paint::Ink,
    editor: review_ui::color::Hsla,
) -> Vec<Run> {
    paint::flatten(len, layers, ink)
        .into_iter()
        .map(|flat| {
            let behind = flat.background.into();
            let color = paint::readable(flat.foreground.into(), behind, editor, |color| color);
            Run {
                range: flat.range,
                style: Style {
                    color: Some(color),
                    background: (flat.background != ink.background).then_some(behind),
                    bold: flat.bold,
                    italic: flat.italic,
                    underline: flat.underline.map(Into::into),
                    strikethrough: flat.strikethrough,
                },
            }
        })
        .collect()
}

/// `styled`'s text with its runs.
pub fn styled(styled: paint::Styled) -> StyledText {
    let paint::Styled { text, runs } = styled;
    StyledText::new(text).with_highlights(highlights(runs))
}

/// A line of code `text` as the review shows it, with `runs` over its bytes, and the line that
/// maps the laid-out text back to them.
pub fn code(text: &str, runs: Vec<Run>) -> (StyledText, Rc<DisplayLine>) {
    let line = DisplayLine::new(text);
    let runs = line.shown_runs(runs);
    let styled = StyledText::new(line.text().to_owned()).with_highlights(highlights(runs));
    (styled, Rc::new(line))
}

/// `styled`, a line of code or a path from the review, as the review shows it.
pub fn shown_styled(styled: paint::Styled) -> StyledText {
    let paint::Styled { text, runs } = styled;
    let (styled, _) = code(&text, runs);
    styled
}

/// `piece`, text from the review such as a path, as the review shows it.
pub fn shown_text(piece: Piece) -> Piece {
    let Piece {
        text,
        color,
        weight,
        italic,
    } = piece;
    Piece {
        text: DisplayLine::new(&text).text().to_owned(),
        color,
        weight,
        italic,
    }
}

/// A div holding `piece` in its color, weight and slant.
pub fn piece(piece: Piece) -> Div {
    let Piece {
        text,
        color,
        weight: piece_weight,
        italic,
    } = piece;
    div()
        .text_color(to_gpui(color))
        .when_some(weight(piece_weight), gpui::Styled::font_weight)
        .when(italic, gpui::Styled::italic)
        .child(text)
}

#[cfg(test)]
mod tests {
    use review_ui::config::Background;
    use review_ui::paint::{Layer, Palette, merge};
    use review_ui::theme;

    use super::*;

    /// gpui's way of flattening layered highlights, as the window flattened them before the
    /// runs were merged in `review_ui::paint`: the same sweep, combining styles with gpui's own
    /// `HighlightStyle::highlight`.
    fn gpui_merge(
        len: usize,
        layers: &[Vec<(Range<usize>, HighlightStyle)>],
    ) -> Vec<(Range<usize>, HighlightStyle)> {
        let mut cuts: Vec<usize> = layers
            .iter()
            .flatten()
            .flat_map(|(range, _)| [range.start.min(len), range.end.min(len)])
            .collect();
        if cuts.is_empty() {
            return Vec::new();
        }
        cuts.sort_unstable();
        cuts.dedup();
        let mut cursors = vec![0_usize; layers.len()];
        let mut merged: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
        for pair in cuts.windows(2) {
            let &[start, end] = pair else {
                continue;
            };
            let mut style: Option<HighlightStyle> = None;
            for (layer, cursor) in layers.iter().zip(cursors.iter_mut()) {
                while layer
                    .get(*cursor)
                    .is_some_and(|(range, _)| range.end <= start)
                {
                    *cursor += 1;
                }
                if let Some((range, layered)) = layer.get(*cursor)
                    && range.start <= start
                    && end <= range.end
                {
                    style = Some(style.map_or(*layered, |style| style.highlight(*layered)));
                }
            }
            if let Some(style) = style {
                match merged.last_mut() {
                    Some((range, last)) if range.end == start && *last == style => {
                        range.end = end;
                    }
                    _ => merged.push((start..end, style)),
                }
            }
        }
        merged
    }

    fn run(range: Range<usize>, style: Style) -> Run {
        Run { range, style }
    }

    /// Merging the shared runs and mapping them gives exactly the highlights gpui's own
    /// merge gives for the mapped layers, in every theme: syntax colors, translucent and
    /// solid find matches, a translucent selection, underlined tokens and a translucent text
    /// color over an opaque one, overlapping every way.
    #[test]
    fn shared_runs_map_to_gpuis_highlights() {
        let (themes, _) = theme::all(None);
        for theme in &themes {
            let palette = Palette::new(theme, None, None, Background::Muted);
            let layers: Vec<Layer> = vec![
                vec![
                    run(0..4, Style::text(palette.accepted)),
                    run(4..9, Style::text(palette.moved)),
                    run(12..20, Style::text(palette.flagged)),
                ],
                vec![
                    run(2..6, Style::behind(palette.find)),
                    run(8..14, Style::block(palette.accent, palette.background)),
                ],
                vec![run(3..16, Style::behind(palette.selection))],
                vec![
                    run(
                        5..11,
                        Style {
                            underline: Some(palette.text.alpha(0.5)),
                            bold: true,
                            ..Style::default()
                        },
                    ),
                    run(13..18, Style::text(palette.text.alpha(0.6))),
                ],
            ];
            let gpui_layers: Vec<Vec<(Range<usize>, HighlightStyle)>> = layers
                .iter()
                .map(|layer| {
                    layer
                        .iter()
                        .map(|run| (run.range.clone(), highlight(&run.style)))
                        .collect()
                })
                .collect();
            assert_eq!(
                highlights(merge(20, &layers)),
                gpui_merge(20, &gpui_layers),
                "{}",
                theme.name
            );
        }
    }

    /// In every built-in theme, the runs a line of code is drawn in read on what the window
    /// draws each stretch on: a comment on a changed line and under the selection, and the
    /// line's own text between the runs, each as well as its color reads on the editor's
    /// background, counted up to 3:1, and a color that reads there keeps the theme's.
    #[test]
    fn code_reads_where_the_window_draws_it() {
        use review_ui::paint::{Ink, composite};
        use review_ui::theme::{LEGIBLE, contrast};
        let (themes, _) = theme::all(None);
        for theme in &themes {
            let palette = Palette::new(theme, None, None, Background::Bold);
            let editor = palette.background;
            let comment = theme.syntax["comment"];
            let line = composite(editor.to_rgb(), palette.added_line);
            let layers: Vec<Layer> = vec![
                vec![Run {
                    range: 0..4,
                    style: Style::text(comment),
                }],
                vec![Run {
                    range: 2..6,
                    style: Style::behind(palette.selection),
                }],
            ];
            let ink = Ink {
                foreground: palette.text,
                background: line,
            };
            let runs = readable_runs(8, &layers, ink, editor);
            let covered: usize = runs.iter().map(|run| run.range.len()).sum();
            assert_eq!(covered, 8, "{}: the line's own text too", theme.name);
            for run in runs {
                let behind = run
                    .style
                    .background
                    .map_or(line, |fill| composite(line, fill));
                let shown = run.style.color.unwrap();
                let wanted = if run.range.start < 4 {
                    comment
                } else {
                    palette.text
                };
                let floor = contrast(wanted, editor).min(LEGIBLE);
                let ratio = contrast(shown, behind.into());
                assert!(
                    ratio >= floor - 0.01,
                    "{} {:?}: {ratio:.2}",
                    theme.name,
                    run.range
                );
                if contrast(wanted, behind.into()) >= floor {
                    assert_eq!(
                        shown.to_rgb().to_bytes(),
                        wanted.to_rgb().to_bytes(),
                        "{} {:?} reads as it is",
                        theme.name,
                        run.range
                    );
                }
            }
        }
    }
}
