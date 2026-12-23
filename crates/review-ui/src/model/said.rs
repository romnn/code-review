//! What the status line says of what happened: the answers to the reviewer's input and the
//! news of the work they started.
//!
//! Something is said once and carries how long it lasts ([`Kind`]).
//! Nothing clears the status line or writes over what the reviewer has yet to see, so no code
//! that says something has to know what else shows:
//!
//! - A refusal or a failure stays until the first input after a frame showed it, whatever is
//!   said meanwhile, so the reviewer always gets to see it.
//! - Any other message shows only while it is the last thing said, and ends the same way, or
//!   as soon as what it describes may have changed.
//!
//! What lasts longer than that is a state, such as running work or what quitting waits for,
//! which the status line derives from the model each time it is drawn and which is never
//! stored here.

use std::time::Instant;

/// How long a message lasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// How the capture with this number stands, such as that all of it is reviewed.
    ///
    /// The reviewer's next input or another capture may change that, so it lasts until either.
    Stands(u64),
    /// News of something that happened, such as a copy.
    News,
    /// A review key that marked nothing.
    Refusal,
    /// A failure, such as a mark that could not be saved, and when it was reported.
    Failure(Instant),
}

impl Kind {
    /// Whether the reviewer must get to see it, so that nothing said later takes its place.
    fn owed(self) -> bool {
        matches!(self, Self::Refusal | Self::Failure(_))
    }
}

/// A message on the status line.
#[derive(Debug, Clone)]
pub struct Message {
    text: String,
    kind: Kind,
    /// How many messages were said before it, which tells whether a frame showed it.
    nth: u64,
}

impl Message {
    /// What it says.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// When it reported a failure, if it is one.
    #[must_use]
    pub fn failed_at(&self) -> Option<Instant> {
        match self.kind {
            Kind::Failure(at) => Some(at),
            Kind::Stands(_) | Kind::News | Kind::Refusal => None,
        }
    }

    /// Whether the reviewer must get to see it: a refusal or a failure.
    #[must_use]
    pub fn owed(&self) -> bool {
        self.kind.owed()
    }

    /// How many messages were said before it.
    pub(crate) fn nth(&self) -> u64 {
        self.nth
    }
}

/// The messages on the status line, in the order they were said; see the module documentation.
#[derive(Debug, Default)]
pub(super) struct Said {
    messages: Vec<Message>,
    /// How many messages were ever said.
    count: u64,
}

impl Said {
    /// Says `text`, which lasts as `kind` says.
    ///
    /// It takes the place of the last message unless the reviewer must get to see that one,
    /// and a refusal or a failure said again shows once, as said last.
    pub(super) fn say(&mut self, text: String, kind: Kind) {
        self.messages
            .retain(|said| said.kind.owed() && !(kind.owed() && said.text == text));
        self.messages.push(Message {
            text,
            kind,
            nth: self.count,
        });
        self.count += 1;
    }

    /// How many messages were ever said.
    pub(super) fn count(&self) -> u64 {
        self.count
    }

    /// Takes in the reviewer's input after a frame that showed the messages said before the one
    /// numbered `shown`: the input answers those, and may change how the capture stands.
    pub(super) fn answer(&mut self, shown: u64) {
        self.messages
            .retain(|said| !matches!(said.kind, Kind::Stands(_)) && said.nth >= shown);
    }

    /// What the status line says while the capture with the number `capture` shows.
    pub(super) fn of(&self, capture: u64) -> impl Iterator<Item = &Message> {
        self.messages.iter().filter(move |said| match said.kind {
            Kind::Stands(stood) => stood == capture,
            Kind::News | Kind::Refusal | Kind::Failure(_) => true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(said: &Said, capture: u64) -> Vec<&str> {
        said.of(capture).map(Message::text).collect()
    }

    /// A refusal and a failure stay through whatever is said after them and through input,
    /// until the first input after a frame showed them; any other message shows only while
    /// it is the last thing said.
    #[test]
    fn what_must_be_seen_stays_until_input_answers_a_frame_that_showed_it() {
        let mut said = Said::default();
        said.say("Copied 1 line".to_owned(), Kind::News);
        said.say("Not marked: syncing".to_owned(), Kind::Refusal);
        assert_eq!(texts(&said, 0), ["Not marked: syncing"]);
        said.say("Not saved".to_owned(), Kind::Failure(Instant::now()));
        said.say("Copied 2 lines".to_owned(), Kind::News);
        let all = ["Not marked: syncing", "Not saved", "Copied 2 lines"];
        assert_eq!(texts(&said, 0), all);

        // Input before any frame showed them ends none.
        said.answer(0);
        assert_eq!(texts(&said, 0), all);

        // A frame drawn before the last message was said showed the others.
        said.answer(3);
        assert_eq!(texts(&said, 0), ["Copied 2 lines"]);
        said.answer(said.count());
        assert_eq!(texts(&said, 0), Vec::<&str>::new());
    }

    /// A refusal said again shows once and counts as said last, so a frame that showed the
    /// first saying has not shown it.
    #[test]
    fn a_refusal_said_again_shows_once() {
        let mut said = Said::default();
        said.say("Not marked: syncing".to_owned(), Kind::Refusal);
        let shown = said.count();
        said.say("Not marked: syncing".to_owned(), Kind::Refusal);
        assert_eq!(texts(&said, 0), ["Not marked: syncing"]);
        said.answer(shown);
        assert_eq!(texts(&said, 0), ["Not marked: syncing"]);
        // Said as mere news, it takes nothing from the refusal.
        said.say("Not marked: syncing".to_owned(), Kind::News);
        said.say("Copied 1 line".to_owned(), Kind::News);
        assert_eq!(texts(&said, 0), ["Not marked: syncing", "Copied 1 line"]);
    }

    /// How a capture stands is said until another capture shows or the next input, whether
    /// or not a frame showed it, since either may change it.
    #[test]
    fn how_a_capture_stands_ends_with_the_capture_or_the_next_input() {
        let mut said = Said::default();
        said.say("All reviewed".to_owned(), Kind::Stands(4));
        assert_eq!(texts(&said, 4), ["All reviewed"]);
        assert_eq!(texts(&said, 5), Vec::<&str>::new());
        said.answer(0);
        assert_eq!(texts(&said, 4), Vec::<&str>::new());
    }
}
