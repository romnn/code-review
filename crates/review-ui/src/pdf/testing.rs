//! Tiny PDFs written out for tests.

use std::fmt::Write as _;

/// A PDF of one page for each of `pages`, each line of a page's text on a line of its own.
pub(crate) fn pdf(pages: &[&str]) -> Vec<u8> {
    write(&lines(pages), PAGE, 0, false)
}

/// A PDF of `pages`, each `width` × `height` points large.
pub(crate) fn sized(pages: &[&str], width: f32, height: f32) -> Vec<u8> {
    write(&lines(pages), &format!("0 0 {width} {height}"), 0, false)
}

/// A PDF of `pages` whose `MediaBox` is `media_box`, written out as it is.
pub(crate) fn boxed(pages: &[&str], media_box: &str) -> Vec<u8> {
    write(&lines(pages), media_box, 0, false)
}

/// A PDF of `pages` whose rotation turns each a quarter clockwise as it displays.
pub(crate) fn turned(pages: &[&str]) -> Vec<u8> {
    write(&lines(pages), PAGE, 90, false)
}

/// A PDF of `pages` that asks for a password no one knows.
pub(crate) fn encrypted(pages: &[&str]) -> Vec<u8> {
    write(&lines(pages), PAGE, 0, true)
}

/// A PDF of one page for each content stream of `contents`, written out as it is.
pub(crate) fn drawn(contents: &[&str]) -> Vec<u8> {
    let pages: Vec<String> = contents.iter().map(|&content| stream(content)).collect();
    write(&pages, PAGE, 0, false)
}

/// An encrypted PDF of one page that shows `Secret`, whose user password is empty, so it opens
/// without one, as qpdf's AES-256 encryption writes it.
pub(crate) const OPENS_WITHOUT_PASSWORD: &[u8] =
    include_bytes!("fixtures/opens-without-password.pdf");

/// The `MediaBox` the other writers give a page: 200 × 280 points.
const PAGE: &str = "0 0 200 280";

/// The content stream of each of `pages`, which shows each line of its text on a line of its
/// own in 12-point Helvetica, 14 points apart.
fn lines(pages: &[&str]) -> Vec<String> {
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
            stream(&content)
        })
        .collect()
}

/// A content stream object drawing `data`.
fn stream(data: &str) -> String {
    let dictionary = format!("<< /Length {} >>", data.len());
    [dictionary.as_str(), "stream", data, "endstream"].join("\n")
}

/// A PDF of `pages`, each the object of its content stream.
fn write(pages: &[String], media_box: &str, rotate: u16, encrypted: bool) -> Vec<u8> {
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        String::new(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
    ];
    let mut kids = Vec::new();
    for content in pages {
        let page = objects.len() + 1;
        kids.push(format!("{page} 0 R"));
        let stream = page + 1;
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [{media_box}] /Rotate {rotate} \
             /Resources << /Font << /F1 3 0 R >> >> /Contents {stream} 0 R >>"
        ));
        objects.push(content.clone());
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
