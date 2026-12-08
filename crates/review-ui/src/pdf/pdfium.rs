//! Text extraction and rendering through the embedded pdfium WebAssembly module.

use std::sync::OnceLock;
use std::time::Duration;

use image::RgbaImage;
use pdfium_wasm::{CancelToken, Document, Error, Limits, Sandbox};

use super::{Fallback, PageRead};
use crate::cancel::Cancellation;
use crate::images::{DISPLAY_EDGE, Decoded, Extent};

/// The most characters one page may hold to be read.
const MAX_PAGE_CHARS: usize = 100_000;

/// The most characters a version's pages may hold together to be read.
const MAX_CHARS: usize = 1_000_000;

/// The resolution a page renders at, in dots per inch, within the comparison's display edge.
const DPI: u16 = 144;

/// The compiled module, initialized by the first PDF job. A setup failure stays final for this
/// process.
static SANDBOX: OnceLock<Result<Sandbox, Error>> = OnceLock::new();

fn sandbox() -> Result<&'static Sandbox, Fallback> {
    SANDBOX
        .get_or_init(|| Sandbox::builder().cache(None).build())
        .as_ref()
        .map_err(|err| Fallback::Unavailable(format!("PDF support failed to start: {err}")))
}

fn limits(cancel: CancelToken) -> Limits {
    Limits {
        memory_bytes: 256 * 1024 * 1024,
        timeout: Duration::from_secs(10),
        cancel,
    }
}

fn open(bytes: &[u8], limits: Limits) -> Result<Document, Fallback> {
    let mut document = sandbox()?.open(bytes, limits)?;
    if document.is_encrypted()? {
        return Err(Fallback::Encrypted);
    }
    Ok(document)
}

/// Each page's text and size within the read bounds, or a terminal error.
pub(crate) fn extract(
    bytes: &[u8],
    cancel: &Cancellation,
) -> Option<Result<Vec<PageRead>, Fallback>> {
    let result = read(bytes, limits(cancel.token()?));
    still_wanted(result, cancel)
}

fn read(bytes: &[u8], limits: Limits) -> Result<Vec<PageRead>, Fallback> {
    let mut document = open(bytes, limits)?;
    let pages = document.page_count()?;
    if pages > super::MAX_PAGES {
        return Err(Fallback::TooManyPages(pages));
    }

    let mut left = MAX_CHARS;
    let mut read = Vec::new();
    for page in 0..pages {
        let text = document.page_text(page, MAX_PAGE_CHARS.min(left))?;
        left = left.saturating_sub(text.chars().count());
        let size = document.page_size(page)?;
        read.push(PageRead {
            text,
            complete: true,
            size: Extent {
                width: size.width_pts,
                height: size.height_pts,
            },
        });
    }
    Ok(read)
}

/// The page's raster on white and its original size in points.
pub(crate) fn render(
    bytes: &[u8],
    page: u32,
    cancel: &Cancellation,
) -> Option<Result<Decoded, Fallback>> {
    let limits = limits(cancel.token()?);
    let result = (|| {
        let rendered = open(bytes, limits)?.render_page(page, DPI, DISPLAY_EDGE)?;
        let image = RgbaImage::from_raw(rendered.width, rendered.height, rendered.rgba)
            .ok_or(Fallback::Unreadable)?;
        Ok(Decoded::sized(
            format!("PDF page {}", page + 1),
            image,
            [rendered.size.width_pts, rendered.size.height_pts],
        ))
    })();
    still_wanted(result, cancel)
}

fn still_wanted<T>(
    result: Result<T, Fallback>,
    cancel: &Cancellation,
) -> Option<Result<T, Fallback>> {
    (cancel.wanted() && !matches!(result, Err(Fallback::Cancelled))).then_some(result)
}

impl From<Error> for Fallback {
    fn from(err: Error) -> Self {
        match err {
            Error::Password => Self::Encrypted,
            Error::TextTooLong { .. } => Self::TooMuchText,
            Error::MemoryLimit { .. } => Self::Sandbox("exceeded the PDF memory limit"),
            Error::Timeout => Self::Sandbox("exceeded the PDF time limit"),
            Error::Cancelled => Self::Cancelled,
            Error::Crashed { .. } | Error::Poisoned | Error::Runtime { .. } => {
                Self::Sandbox("PDF sandbox failed")
            }
            _ => Self::Unreadable,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A failed instance leaves the shared sandbox available to the next document.
    #[test]
    fn memory_limit_leaves_the_next_pdf_readable() {
        let pdf = super::super::testing::pdf(&["One"]);
        let tiny = Limits {
            memory_bytes: 1,
            ..limits(CancelToken::default())
        };
        assert_eq!(
            read(&pdf, tiny),
            Err(Fallback::Sandbox("exceeded the PDF memory limit"))
        );
        let other = super::super::testing::pdf(&["Two"]);
        let pages = extract(&other, &Cancellation::default()).unwrap().unwrap();
        assert_eq!(pages[0].text, "Two");
    }
}
