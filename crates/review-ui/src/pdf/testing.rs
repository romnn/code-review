//! Tiny PDFs written out for tests.
//!
//! Their pages show text in `/F1`, Helvetica, `/F2`, a Helvetica whose `A` draws a glyph no text
//! maps to, `/F3`, a Helvetica whose `A` reads as `B`, `/F4`, a font of a kind no engine knows,
//! and `/F5`, a Helvetica whose `A` reads as U+FFFD, and draw `/Fg`, a form XObject that shows
//! `Form` in a font of its own resources, and `/Fx`, one whose content does not decode.

use std::fmt::Write as _;

/// A content stream of a page or a form.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Part<'c> {
    /// A content stream that draws as written.
    Drawn(&'c str),
    /// A content stream whose data does not decode with the filter it names.
    Corrupt,
}

/// A PDF of one page for each of `pages`, each line of a page's text on a line of its own.
pub(crate) fn pdf(pages: &[&str]) -> Vec<u8> {
    write(&lines(pages), PAGE, 0, false, 0)
}

/// A PDF of `pages`, each `width` × `height` points large.
pub(crate) fn sized(pages: &[&str], width: f32, height: f32) -> Vec<u8> {
    write(&lines(pages), &format!("0 0 {width} {height}"), 0, false, 0)
}

/// A PDF of `pages` whose `MediaBox` is `media_box`, written out as it is.
pub(crate) fn boxed(pages: &[&str], media_box: &str) -> Vec<u8> {
    write(&lines(pages), media_box, 0, false, 0)
}

/// A PDF of `pages` whose rotation turns each a quarter clockwise as it displays.
pub(crate) fn turned(pages: &[&str]) -> Vec<u8> {
    write(&lines(pages), PAGE, 90, false, 0)
}

/// A PDF of `pages` that asks for a password no one knows.
pub(crate) fn encrypted(pages: &[&str]) -> Vec<u8> {
    write(&lines(pages), PAGE, 0, true, 0)
}

/// A PDF of one page for each content stream of `contents`, written out as it is.
pub(crate) fn drawn(contents: &[&str]) -> Vec<u8> {
    let pages: Vec<Vec<String>> = contents
        .iter()
        .map(|&content| vec![stream(Part::Drawn(content), "")])
        .collect();
    write(&pages, PAGE, 0, false, 0)
}

/// A PDF of one page for each of `pages`, each drawn by its content streams in order.
///
/// Only hayro's tests read it: pdfium reports no content it leaves out.
#[cfg(not(feature = "pdf"))]
pub(crate) fn in_parts(pages: &[&[Part<'_>]]) -> Vec<u8> {
    let pages: Vec<Vec<String>> = pages
        .iter()
        .map(|parts| parts.iter().map(|&part| stream(part, "")).collect())
        .collect();
    write(&pages, PAGE, 0, false, 0)
}

/// A PDF of one page that draws `/Fg`, then the first of a chain of `links` forms, each drawing
/// the next and the last drawing `/Fg` again, `links` forms deep.
///
/// Only hayro's tests read it: pdfium reports no content it leaves out.
#[cfg(not(feature = "pdf"))]
pub(crate) fn chained(links: usize) -> Vec<u8> {
    let page = vec![stream(Part::Drawn("/Fg Do /C Do"), "")];
    write(&[page], PAGE, 0, false, links)
}

/// An encrypted PDF of one page that shows `Secret`, whose user password is empty, so it opens
/// without one, as qpdf's AES-256 encryption writes it.
pub(crate) const OPENS_WITHOUT_PASSWORD: &[u8] =
    include_bytes!("fixtures/opens-without-password.pdf");

/// The `MediaBox` the other writers give a page: 200 × 280 points.
const PAGE: &str = "0 0 200 280";

/// The content stream of each of `pages`, which shows each line of its text on a line of its
/// own in 12-point Helvetica, 14 points apart.
fn lines(pages: &[&str]) -> Vec<Vec<String>> {
    pages
        .iter()
        .map(|text| {
            let mut content = "BT /F1 12 Tf 14 TL 20 260 Td".to_owned();
            for line in text.lines() {
                let escaped = line
                    .replace('\\', r"\\")
                    .replace('(', r"\(")
                    .replace(')', r"\)");
                write!(content, " ({escaped}) Tj T*").ok();
            }
            content.push_str(" ET");
            vec![stream(Part::Drawn(&content), "")]
        })
        .collect()
}

/// The object of a content stream that holds `part`, with the dictionary entries `entries`
/// beyond its length and filter.
fn stream(part: Part<'_>, entries: &str) -> String {
    let (data, filter) = match part {
        Part::Drawn(content) => (content, ""),
        // Hex digits are all its filter decodes, and it has none.
        Part::Corrupt => ("this is no hex", " /Filter /ASCIIHexDecode"),
    };
    let dictionary = format!("<< /Length {}{filter}{entries} >>", data.len());
    [dictionary.as_str(), "stream", data, "endstream"].join("\n")
}

/// A PDF of `pages`, each the objects of its content streams in order, whose resources name `/C`,
/// the first of a chain of `links` forms, when there are any.
fn write(
    pages: &[Vec<String>],
    media_box: &str,
    rotate: u16,
    encrypted: bool,
    links: usize,
) -> Vec<u8> {
    // Objects: 1 the catalog, 2 the page tree, 3 to 7 the fonts, 8 and 9 the forms, 10 on the
    // chain's forms, then each page and its content streams.
    let form = |part: Part<'_>, resources: &str| {
        stream(
            part,
            &format!(" /Type /XObject /Subtype /Form /BBox [0 0 200 280]{resources}"),
        )
    };
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        String::new(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        // `cr.unmapped` is in no list of glyph names, and the font has no ToUnicode map, so its
        // `A` maps to no text.
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica \
         /Encoding << /Type /Encoding /Differences [65 /cr.unmapped] >> >>"
            .to_owned(),
        // The code of `A` draws the glyph `B`, as wide, so it reads as `B`.
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica \
         /Encoding << /Type /Encoding /Differences [65 /B] >> >>"
            .to_owned(),
        "<< /Type /Font /Subtype /Bogus /BaseFont /Helvetica >>".to_owned(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica \
         /Encoding << /Type /Encoding /Differences [65 /uniFFFD] >> >>"
            .to_owned(),
        form(
            Part::Drawn("BT /F1 12 Tf 20 200 Td (Form) Tj ET"),
            " /Resources << /Font << /F1 3 0 R >> >>",
        ),
        form(Part::Corrupt, ""),
    ];
    for link in 0..links {
        let next = objects.len() + 2;
        let content = if link + 1 < links { "/C Do" } else { "/Fg Do" };
        objects.push(form(
            Part::Drawn(content),
            &format!(" /Resources << /XObject << /C {next} 0 R /Fg 8 0 R >> >>"),
        ));
    }
    let chain = if links > 0 { " /C 10 0 R" } else { "" };
    let resources = format!(
        "<< /Font << /F1 3 0 R /F2 4 0 R /F3 5 0 R /F4 6 0 R /F5 7 0 R >> \
         /XObject << /Fg 8 0 R /Fx 9 0 R{chain} >> >>"
    );
    let mut kids = Vec::new();
    for parts in pages {
        let page = objects.len() + 1;
        kids.push(format!("{page} 0 R"));
        let contents: Vec<String> = (0..parts.len())
            .map(|part| format!("{} 0 R", page + 1 + part))
            .collect();
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [{media_box}] /Rotate {rotate} \
             /Resources {resources} /Contents [{}] >>",
            contents.join(" ")
        ));
        objects.extend(parts.iter().cloned());
    }
    let tree = format!(
        "<< /Type /Pages /Kids [{}] /Count {} >>",
        kids.join(" "),
        pages.len()
    );
    if let Some(slot) = objects.get_mut(1) {
        *slot = tree;
    }
    // Encrypted with a password no one knows: the keys check no password.
    let mut encryption = String::new();
    if encrypted {
        let key = "ab".repeat(32);
        objects.push(format!(
            "<< /Filter /Standard /V 1 /R 2 /O <{key}> /U <{key}> /P -44 >>"
        ));
        let id = "01".repeat(16);
        encryption = format!(" /Encrypt {} 0 R /ID [<{id}> <{id}>]", objects.len());
    }
    let trailer = format!("/Size {} /Root 1 0 R{encryption}", objects.len() + 1);
    let mut pdf = "%PDF-1.4\n".to_owned();
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        writeln!(pdf, "{} 0 obj", index + 1).ok();
        writeln!(pdf, "{object}").ok();
        writeln!(pdf, "endobj").ok();
    }
    let xref = pdf.len();
    writeln!(pdf, "xref").ok();
    writeln!(pdf, "0 {}", objects.len() + 1).ok();
    writeln!(pdf, "0000000000 65535 f ").ok();
    for offset in offsets {
        writeln!(pdf, "{offset:010} 00000 n ").ok();
    }
    for line in [
        "trailer",
        &format!("<< {trailer} >>"),
        "startxref",
        &xref.to_string(),
        "%%EOF",
    ] {
        writeln!(pdf, "{line}").ok();
    }
    pdf.into_bytes()
}
