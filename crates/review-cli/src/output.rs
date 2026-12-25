//! What the commands print: text in which every character shows, and the one writer of standard
//! output.

use std::fmt::{self, Write as _};
use std::io::{self, Write as _};

use color_eyre::eyre;
use review_ui::paint::display::DisplayLine;

/// An ANSI style of a [`Page`]'s text.
#[derive(Debug, Clone, Copy)]
pub enum Style {
    Bold,
    Dim,
    Inverse,
    Red,
    Green,
    Yellow,
}

impl Style {
    fn code(self) -> &'static str {
        match self {
            Self::Bold => "1",
            Self::Dim => "2",
            Self::Inverse => "7",
            Self::Red => "31",
            Self::Green => "32",
            Self::Yellow => "33",
        }
    }
}

/// The text a command prints for people.
///
/// Whatever is written to it shows as the apps show it: a character that could move the cursor,
/// reorder or hide the text around it, such as an escape or a bidi control in reviewed code, a
/// path or a note, is written as its code ([`review_ui::paint::display`]).
/// That goes for a line break too, so no path or title makes up a line of its own; only
/// [`Self::end_line`] ends one, and only [`Self::styled`] writes the escapes of a style.
/// A tab stays one, so that code can be copied.
#[derive(Debug)]
pub struct Page {
    text: String,
    color: bool,
}

impl Page {
    /// An empty page, whose styles show with `color`.
    pub fn new(color: bool) -> Self {
        Self {
            text: String::new(),
            color,
        }
    }

    /// Writes `text` in `styles`.
    pub fn styled(&mut self, styles: &[Style], text: impl fmt::Display) {
        let styles = if self.color { styles } else { &[] };
        for style in styles {
            self.text.push_str("\x1b[");
            self.text.push_str(style.code());
            self.text.push('m');
        }
        self.add(text);
        if !styles.is_empty() {
            self.text.push_str("\x1b[0m");
        }
    }

    /// Writes `text`.
    pub fn add(&mut self, text: impl fmt::Display) {
        // Writing to a `String` cannot fail.
        write!(self, "{text}").ok();
    }

    /// Ends the line.
    pub fn end_line(&mut self) {
        self.text.push('\n');
    }

    /// Writes `text` and ends the line.
    pub fn line(&mut self, text: impl fmt::Display) {
        self.add(text);
        self.end_line();
    }

    /// Prints the page.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`print`].
    pub fn print(&self) -> eyre::Result<()> {
        print(&self.text)
    }

    /// The page's text.
    pub fn text(&self) -> &str {
        &self.text
    }
}

impl fmt::Write for Page {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for (index, part) in text.split('\t').enumerate() {
            if index > 0 {
                self.text.push('\t');
            }
            self.text.push_str(DisplayLine::new(part).text());
        }
        Ok(())
    }
}

/// Writes `text` to standard output, or ends `cr` when nobody reads it any more: a reader such as
/// `head` leaves once it has its lines, and that is no failure of the command.
///
/// # Errors
///
/// Returns an error when `text` cannot be written for another reason.
pub fn print(text: &str) -> eyre::Result<()> {
    let mut stdout = io::stdout().lock();
    match stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush())
    {
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => std::process::exit(0),
        written => Ok(written?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nothing written to a page moves the cursor, hides text or starts a line, and only the
    /// page's own styles are escapes.
    #[test]
    fn everything_written_shows() {
        let mut page = Page::new(true);
        page.line("fn a() { steal(); }\x1b[1A\x1b[2K\x1b]52;c;aGk=\x07");
        page.styled(&[Style::Red], "a\u{202e}b\tc");
        page.line(["d", "e"].join("\n"));
        let lines: Vec<&str> = page.text().lines().collect();
        assert_eq!(
            lines,
            [
                "fn a() { steal(); }^[[1A^[[2K^[]52;c;aGk=^G",
                "\x1b[31ma<U+202E>b\tc\x1b[0md^Je",
            ]
        );
    }
}
