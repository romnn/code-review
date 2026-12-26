//! How git changes the line endings of a file it takes in.
//!
//! libgit2 does so too, but by its own reading of the attributes and by other rules for which files
//! are text, and so can make a changed file look unchanged.

use crate::git::operations::AttributeValue;

/// Which line endings of a file become LF.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Endings {
    /// None.
    Keep,
    /// Every CRLF.
    Text,
    /// Every CRLF if the file looks like text, and is not staged with any.
    Guess,
}

impl Endings {
    /// Decides by the values of a file's attributes `text`, `crlf`, which is what `text` was called
    /// before, and `eol`, and by whether `core.autocrlf` is on.
    pub(super) fn of(
        text: &AttributeValue,
        crlf: &AttributeValue,
        eol: &AttributeValue,
        autocrlf: bool,
    ) -> Self {
        let decided = |value: &AttributeValue| match value {
            AttributeValue::Set => Some(Self::Text),
            AttributeValue::Unset => Some(Self::Keep),
            AttributeValue::Text(value) if value == "input" => Some(Self::Text),
            AttributeValue::Text(value) if value == "auto" => Some(Self::Guess),
            AttributeValue::Text(_) | AttributeValue::Unspecified => None,
        };
        let has_eol = matches!(eol, AttributeValue::Text(eol) if eol == "lf" || eol == "crlf");
        let otherwise = match (has_eol, autocrlf) {
            (true, _) => Self::Text,
            (false, true) => Self::Guess,
            (false, false) => Self::Keep,
        };
        decided(text).or_else(|| decided(crlf)).unwrap_or(otherwise)
    }

    /// The contents git takes in for a file that holds `bytes`, where `is_staged_with_crlf` says
    /// whether [`is_text_with_crlf`] holds for what it is staged with.
    pub(super) fn clean(
        self,
        bytes: Vec<u8>,
        is_staged_with_crlf: impl FnOnce() -> bool,
    ) -> Vec<u8> {
        let converts = match self {
            Self::Keep => false,
            Self::Text => true,
            Self::Guess => is_text_with_crlf(&bytes) && !is_staged_with_crlf(),
        };
        if !converts {
            return bytes;
        }
        let mut cleaned = Vec::with_capacity(bytes.len());
        let mut rest = bytes.iter().peekable();
        while let Some(&byte) = rest.next() {
            if byte != b'\r' || rest.peek() != Some(&&b'\n') {
                cleaned.push(byte);
            }
        }
        cleaned
    }
}

/// Whether git takes a file that holds `bytes` for text, with a CRLF in it.
pub(super) fn is_text_with_crlf(bytes: &[u8]) -> bool {
    let contents = Contents::of(bytes);
    contents.crlf && !contents.binary
}

/// What git looks for in a file to tell whether it is text.
struct Contents {
    crlf: bool,
    binary: bool,
}

impl Contents {
    fn of(bytes: &[u8]) -> Self {
        let (mut crlf, mut never_in_text) = (false, false);
        let (mut printable, mut control) = (0_usize, 0_usize);
        let mut rest = bytes.iter().peekable();
        while let Some(&byte) = rest.next() {
            match byte {
                b'\r' if rest.next_if_eq(&&b'\n').is_some() => crlf = true,
                b'\r' | 0 => never_in_text = true,
                b'\n' => {}
                // Backspace, tab, form feed and escape.
                0x08 | 0x09 | 0x0c | 0x1b => printable += 1,
                0x01..=0x1f | 0x7f => control += 1,
                _ => printable += 1,
            }
        }
        // DOS ends a text with Ctrl-Z.
        if bytes.last() == Some(&0x1a) {
            control -= 1;
        }
        Self {
            crlf,
            binary: never_in_text || control > printable / 128,
        }
    }
}
