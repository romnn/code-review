//! The stand-in for a build with no PDF engine: a PDF still wanted says the build has no
//! preview, and no page renders.

use super::{Fallback, PageRead};
use crate::images::{Decoded, Version};

/// No engine reads PDFs.
pub(super) const READS_PDFS: bool = false;

/// What a PDF's row says in place of its pages.
const NO_ENGINE: &str = "PDF preview unavailable in this build";

/// No page of a PDF, only that this build has no preview of it.
pub(super) fn extract(
    _: &[u8],
    wanted: &dyn Fn() -> bool,
) -> Option<Result<Vec<PageRead>, Fallback>> {
    wanted().then(|| Err(Fallback::Unavailable(NO_ENGINE.to_owned())))
}

/// No page renders: a page still wanted shows as unreadable.
pub(super) fn render(
    _: &[u8],
    page: u32,
    wanted: &dyn Fn() -> bool,
) -> Option<Result<Decoded, Version>> {
    wanted().then(|| Err(Version::Unreadable(Some(format!("PDF page {}", page + 1)))))
}
