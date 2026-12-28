//! The keys a front end delivers, and which of them a review key may act on.
//!
//! A held key repeats, and a review key marks once per press: a repeat would take back what the
//! press marked, or mark what the selection moved to since.
//! A front end that can tell a repeat from a press says so, as review-gui does from gpui.
//! Where nothing tells, as in a terminal, every key is a press and acts, as in lazygit: quick
//! taps are never mistaken for a held key.

use super::{Action, Model};

/// A key the front end delivered.
#[derive(Debug, Clone, Copy)]
pub(super) struct KeyInput {
    /// The action it is bound to.
    pub(super) action: Action,
    /// Whether the front end reports it as a repeat of a key held down.
    pub(super) held: bool,
}

impl KeyInput {
    /// A press of `action` now, as an explicit action is.
    pub(super) fn pressed(action: Action) -> Self {
        Self {
            action,
            held: false,
        }
    }
}

impl Model {
    /// Does what `action` does, as a key the front end delivered: `held` says whether the front
    /// end reports it as a repeat of a key held down, which a terminal never does.
    pub fn key(&mut self, action: Action, held: bool) {
        self.act(KeyInput { action, held });
    }

    /// Does what the key `input` does; a key other than a grant of trust ends the wait of a
    /// definition for that grant, before or while its trust question shows, and every key what the
    /// last frame showed of the input before.
    pub(super) fn act(&mut self, input: KeyInput) {
        // A definition waiting for trust asks for it and goes on only if no other key came.
        if input.action != Action::TrustCheckout {
            self.trust_resumes = None;
        }
        self.answer_frame();
        self.input = Some(input);
        self.perform(input.action);
    }

    /// Whether the key in hand repeats one held down, on which no review key acts.
    pub(super) fn key_repeats(&self) -> bool {
        self.input.is_some_and(|input| input.held)
    }
}
