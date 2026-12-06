//! The pdfium engine, behind the `pdf` feature: the pdfium library the build embeds, loaded the
//! first time a PDF is read.

use super::{DPI, Fallback, MAX_CHARS, MAX_PAGE_CHARS, MAX_PAGES, PageRead};
use crate::images::{Decoded, Extent, Version};

/// pdfium reads PDFs.
pub(super) const READS_PDFS: bool = true;

/// Each page of the PDF `bytes` as pdfium reads it, as [`super::extract`] says.
///
/// Stopping before a page lets go of pdfium for the next reader.
pub(super) fn extract(
    bytes: &[u8],
    wanted: &dyn Fn() -> bool,
) -> Option<Result<Vec<PageRead>, Fallback>> {
    let pdfium = match pdfium_embed::Pdfium::instance() {
        Ok(pdfium) => pdfium,
        Err(err) => {
            return Some(Err(Fallback::Unavailable(format!(
                "PDF support failed to start: {err}"
            ))));
        }
    };
    // The document's lock is held only while reading, never while diffing.
    pdfium
        .with_document(bytes, |document| {
            if document.is_encrypted() {
                return Err(Fallback::Encrypted);
            }
            let pages = document.num_pages();
            if pages > MAX_PAGES {
                return Err(Fallback::TooManyPages(pages));
            }
            let mut left = MAX_CHARS;
            let mut read = Vec::new();
            for page in 0..pages {
                if !wanted() {
                    return Ok(None);
                }
                let text = document.page_text_limited(page, MAX_PAGE_CHARS.min(left))?;
                left = left.saturating_sub(text.chars().count());
                let size = document.page_dimensions(page)?;
                read.push(PageRead {
                    text,
                    // pdfium's text API reports no glyph it could not map and no content it left
                    // out, so nothing marks a page incomplete.
                    complete: true,
                    size: Extent {
                        width: size.width_pts,
                        height: size.height_pts,
                    },
                });
            }
            Ok(Some(read))
        })
        .transpose()
}

impl From<pdfium_embed::DocumentError> for Fallback {
    fn from(err: pdfium_embed::DocumentError) -> Self {
        match err {
            pdfium_embed::DocumentError::Encrypted(_) => Self::Encrypted,
            pdfium_embed::DocumentError::PageTextTooLong { .. } => Self::TooMuchText,
            _ => Self::Unreadable,
        }
    }
}

/// Page `page` of the PDF `bytes` as pdfium renders it, as [`super::render`] says.
///
/// It stops once pdfium has the document open, before it renders.
pub(super) fn render(
    bytes: &[u8],
    page: u32,
    wanted: &dyn Fn() -> bool,
) -> Option<Result<Decoded, Version>> {
    let format = format!("PDF page {}", page + 1);
    let Ok(pdfium) = pdfium_embed::Pdfium::instance() else {
        return Some(Err(Version::Unreadable(Some(format))));
    };
    let rendered = pdfium.with_document(bytes, |document| {
        if document.is_encrypted() {
            return Err(pdfium_embed::DocumentError::InvalidRenderDimensions);
        }
        if !wanted() {
            return Ok(None);
        }
        document
            .render_page(page, DPI, crate::images::DISPLAY_EDGE)
            .map(Some)
    });
    match rendered {
        Ok(Some(rendered)) => Some(Ok(Decoded::sized(
            format,
            rendered.image,
            [rendered.width_pts, rendered.height_pts],
        ))),
        Ok(None) => None,
        Err(_) => Some(Err(Version::Unreadable(Some(format)))),
    }
}
