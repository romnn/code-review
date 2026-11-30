//! The clipboard in QA mode as gpui reads it, off Wayland and outside the QA runners' sway.

use std::future::{self, Future};

use gpui::AsyncWindowContext;

/// The clipboard's text as gpui reads it, or `None` when it holds none.
pub(super) fn read(
    cx: &mut AsyncWindowContext,
) -> impl Future<Output = Result<Option<String>, String>> {
    future::ready(
        cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()))
            .map_err(|err| err.to_string()),
    )
}
