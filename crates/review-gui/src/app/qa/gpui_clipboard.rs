//! The clipboard in QA mode where gpui owns it without the compositor's say, as off Wayland.

use std::future::{self, Future};

use gpui::AsyncWindowContext;

/// Nothing: the window copies without a pointer's press.
pub(super) struct Pointer;

impl Pointer {
    /// Does nothing.
    pub(super) fn press(_: &mut AsyncWindowContext) -> impl Future<Output = Result<Self, String>> {
        future::ready(Ok(Self))
    }
}

/// The clipboard's text as gpui reads it, or `None` when it holds none.
pub(super) fn read(
    cx: &mut AsyncWindowContext,
) -> impl Future<Output = Result<Option<String>, String>> {
    future::ready(
        cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()))
            .map_err(|err| err.to_string()),
    )
}
