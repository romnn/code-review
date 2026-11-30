//! The clipboard in QA mode on Wayland, where the compositor has to accept the copy.
//!
//! QA input goes straight to the window and never through the compositor, and a headless sway
//! has no input devices, so the window has neither pointer nor keyboard focus nor the serial of
//! a press, and gpui drops every copy without asking the compositor for the clipboard.
//! [`Pointer::press`] gives the window focus and a serial with a press through a virtual
//! pointer, and [`read`] pastes what the compositor then hands out as the clipboard, as any
//! other app would. Both act only in the sway a QA runner starts for the app, as
//! [`in_qa_sway`] tells, never on the reviewer's own display.

use std::process::Command;
use std::time::{Duration, Instant};

use gpui::AsyncWindowContext;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_pointer::ButtonState;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

use super::POLL;

/// `BTN_TASK` from `<linux/input-event-codes.h>`, a mouse button that gpui ignores but whose
/// press it keeps as the serial that owning the clipboard takes.
const BTN_TASK: u32 = 0x117;

/// How long the pointer may take to enter the window.
const ENTER_TIMEOUT: Duration = Duration::from_secs(10);

/// How long `wl-paste` may take to paste.
const PASTE_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether the app runs in the sway of its own that `scripts/qa/run.sh` or
/// `scripts/qa/session.sh` starts, which says so with `CODE_REVIEW_QA_SWAY=1`: only there are
/// the pointer and the clipboard QA mode's to use.
pub(super) fn in_qa_sway() -> bool {
    std::env::var_os("CODE_REVIEW_QA_SWAY").is_some_and(|value| value == "1")
}

/// A virtual pointer resting on the window's top left corner.
pub(super) struct Pointer {
    /// Keeps the pointer's device in the seat, and with it the window's pointer focus, which
    /// gpui needs to copy; the compositor removes the device when this connection closes.
    #[expect(
        dead_code,
        reason = "never read: it keeps the virtual pointer, and the window's pointer focus, alive"
    )]
    connection: Connection,
}

impl Pointer {
    /// Moves a new virtual pointer onto the window and, once the window has it, presses and
    /// releases a button that the app ignores.
    pub(super) async fn press(cx: &mut AsyncWindowContext) -> Result<Self, String> {
        let connection = Connection::connect_to_env()
            .map_err(|err| format!("cannot connect to the Wayland display: {err}"))?;
        let (globals, mut queue) = registry_queue_init::<Events>(&connection)
            .map_err(|err| format!("cannot list the Wayland globals: {err}"))?;
        let handle = queue.handle();
        let manager: ZwlrVirtualPointerManagerV1 = globals
            .bind(&handle, 1..=2, ())
            .map_err(|err| format!("the compositor has no virtual pointers: {err}"))?;
        let pointer = manager.create_virtual_pointer(None, &handle, ());
        // The window fills the output, so its corner is the output's.
        pointer.motion_absolute(0, 0, 0, 1, 1);
        pointer.frame();
        queue
            .roundtrip(&mut Events)
            .map_err(|err| format!("the virtual pointer failed: {err}"))?;
        // The seat gains its pointer only now, so the window asks for it only now, and a press
        // that comes before the pointer enters the window never reaches it.
        let deadline = Instant::now() + ENTER_TIMEOUT;
        while !cx
            .update(|window, _| window.is_window_hovered())
            .map_err(|err| err.to_string())?
        {
            if Instant::now() > deadline {
                return Err("the pointer never entered the window".to_owned());
            }
            cx.background_executor().timer(POLL).await;
        }
        pointer.button(0, BTN_TASK, ButtonState::Pressed);
        pointer.frame();
        pointer.button(0, BTN_TASK, ButtonState::Released);
        pointer.frame();
        queue
            .roundtrip(&mut Events)
            .map_err(|err| format!("the virtual pointer failed: {err}"))?;
        Ok(Self { connection })
    }
}

/// Pastes the clipboard's text with `wl-paste` in a QA runner's sway, or `None` when it
/// pastes nothing, as when nothing is copied, and why goes to the app's log; elsewhere reads
/// the clipboard as gpui does.
pub(super) async fn read(cx: &mut AsyncWindowContext) -> Result<Option<String>, String> {
    if !in_qa_sway() {
        return super::gpui_clipboard::read(cx).await;
    }
    // The app serves the paste on its own event loop, so the wait happens off it.
    let output = cx
        .background_executor()
        .spawn(async {
            Command::new("timeout")
                .arg(PASTE_TIMEOUT.as_secs().to_string())
                .args([
                    "wl-paste",
                    "--no-newline",
                    "--type",
                    "text/plain;charset=utf-8",
                ])
                .output()
        })
        .await
        .map_err(|err| format!("cannot run wl-paste: {err}"))?;
    // `timeout` exits with 124 when it stopped the command, and with 126 or 127 when it could
    // not run it.
    match output.status.code() {
        Some(124) => {
            return Err(format!(
                "wl-paste did not paste within {} s",
                PASTE_TIMEOUT.as_secs()
            ));
        }
        Some(126 | 127) => return Err("cannot run wl-paste: is wl-clipboard installed?".to_owned()),
        _ => {}
    }
    if !output.status.success() {
        let why = String::from_utf8_lossy(&output.stderr);
        eprintln!("review-gui: qa: wl-paste: {}", why.trim());
        return Ok(None);
    }
    String::from_utf8(output.stdout)
        .map(Some)
        .map_err(|err| format!("the clipboard is not UTF-8: {err}"))
}

/// The virtual pointer's events, of which there are none to handle.
struct Events;

impl Dispatch<WlRegistry, GlobalListContents> for Events {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Events: ZwlrVirtualPointerManagerV1);
delegate_noop!(Events: ZwlrVirtualPointerV1);
