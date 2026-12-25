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

    /// Writes each line of `text`, such as a document's, on one of the page's.
    pub fn lines(&mut self, text: &str) {
        for line in text.lines() {
            self.line(line);
        }
    }

    /// Prints the page.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`print`].
    pub fn print(&self) -> eyre::Result<()> {
        print(&self.text)
    }

    #[cfg(test)]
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

/// Writes `text` to standard output.
///
/// # Errors
///
/// Returns the [`io::Error`] itself, so that [`reader_left`] tells a closed pipe.
pub fn print(text: &str) -> eyre::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(text.as_bytes())?;
    stdout.flush()?;
    Ok(())
}

/// Whether a command failed only because the reader of its output stopped reading, as `head`
/// does once it has its lines.
pub fn reader_left(err: &eyre::Report) -> bool {
    err.downcast_ref::<io::Error>()
        .is_some_and(|err| err.kind() == io::ErrorKind::BrokenPipe)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nothing written to a page moves the cursor, hides text or starts a line, and only the
    /// page's own styles are escapes.
    #[test]
    fn everything_written_shows() {
        let mut page = Page::new(true);
        page.add("fn a() { steal(); }\x1b[1A\x1b[2K\x1b]52;c;aGk=\x07");
        page.end_line();
        page.styled(&[Style::Red], "a\u{202e}b\tc");
        page.line(" a\nb");
        assert_eq!(
            page.text(),
            "fn a() { steal(); }^[[1A^[[2K^[]52;c;aGk=^G\n\x1b[31ma<U+202E>b\tc\x1b[0m a^Jb\n"
        );
    }
}
