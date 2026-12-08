//! PDF previews in a build without the `pdf` feature.

use super::{Fallback, PageRead};
use crate::cancel::Cancellation;
use crate::images::Decoded;

/// The message shown for a PDF in this build.
const NO_ENGINE: &str = "PDF preview unavailable in this build";

/// A PDF's row explains that previews are unavailable.
pub(crate) fn extract(_: &[u8], cancel: &Cancellation) -> Option<Result<Vec<PageRead>, Fallback>> {
    cancel
        .wanted()
        .then(|| Err(Fallback::Unavailable(NO_ENGINE.to_owned())))
}

/// This build cannot render a page.
pub(crate) fn render(_: &[u8], _: u32, cancel: &Cancellation) -> Option<Result<Decoded, Fallback>> {
    cancel
        .wanted()
        .then(|| Err(Fallback::Unavailable(NO_ENGINE.to_owned())))
}
