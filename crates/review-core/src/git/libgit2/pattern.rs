//! The patterns by which git's files name paths: those of ignored files and of attributes.

use regex::bytes::{RegexSet, RegexSetBuilder};

use super::refused;
use crate::error::Error;

/// A regular expression that nothing matches, for a pattern that is not finished.
const NOTHING: &str = r"[^\x00-\xff]";

/// Translates `patterns` into one set, to match against paths below the folder of their file.
pub(super) fn matcher(patterns: &[Vec<u8>], ignore_case: bool) -> Result<RegexSet, Error> {
    let patterns = patterns
        .iter()
        .map(|pattern| expression(pattern, ignore_case));
    RegexSetBuilder::new(patterns)
        .unicode(false)
        .dot_matches_new_line(true)
        .case_insensitive(ignore_case)
        .build()
        .map_err(|err| refused("read a pattern", err.to_string()))
}

/// The regular expression for the paths below its file's folder that `pattern` matches.
///
/// A pattern without a slash is one for a name in any folder.
/// `*`, `?` and `[…]` match no slash, and `**` between slashes any number of folders.
///
/// To ignore case, git makes the letters of a path small, and those of a pattern but after a
/// backslash and in a class, so a capital one there matches nothing.
fn expression(pattern: &[u8], ignore_case: bool) -> String {
    let anywhere = !pattern.contains(&b'/');
    let pattern = pattern.strip_prefix(b"/").unwrap_or(pattern);
    let mut expression = if anywhere { "^(?:.*/)?" } else { "^" }.to_owned();
    let mut rest = pattern;
    let mut after_slash = !anywhere;
    while let Some((&byte, next)) = rest.split_first() {
        rest = next;
        match byte {
            b'*' => {
                let more = rest.iter().take_while(|&&byte| byte == b'*').count();
                rest = rest.get(more..).unwrap_or_default();
                let starts = more > 0 && after_slash;
                match rest.strip_prefix(b"/") {
                    Some(next) if starts => {
                        expression.push_str("(?:.*/)?");
                        rest = next;
                        continue;
                    }
                    // Before a slash with a backslash, it needs at least one folder.
                    _ if starts && (rest.is_empty() || rest.starts_with(br"\/")) => {
                        expression.push_str(".*");
                    }
                    _ => expression.push_str("[^/]*"),
                }
            }
            b'?' => {
                expression.push_str("[^/]");
            }
            b'[' => {
                let Some((class, next)) = class(rest, ignore_case) else {
                    return NOTHING.to_owned();
                };
                expression.push_str(&class);
                rest = next;
            }
            b'\\' => {
                let Some((&escaped, next)) = rest.split_first() else {
                    return NOTHING.to_owned();
                };
                if ignore_case && escaped.is_ascii_uppercase() {
                    return NOTHING.to_owned();
                }
                push_byte(&mut expression, escaped);
                rest = next;
            }
            _ => push_byte(&mut expression, byte),
        }
        after_slash = byte == b'/';
    }
    expression.push('$');
    expression
}

/// The class of characters that `rest`, what follows a `[`, begins with, and what follows it, or
/// `None` when it does not end.
fn class(rest: &[u8], ignore_case: bool) -> Option<(String, &[u8])> {
    let (mut rest, negated) = match rest.split_first()? {
        (b'!' | b'^', rest) => (rest, true),
        _ => (rest, false),
    };
    let mut members = String::new();
    // The start of a range, if a `-` follows.
    let mut start: Option<u8> = None;
    let mut first = true;
    loop {
        let (&byte, next) = rest.split_first()?;
        rest = next;
        if byte == b']' && !first {
            break;
        }
        first = false;
        if byte == b'['
            && let Some(name) = rest.strip_prefix(b":")
        {
            let end = name.iter().position(|&byte| byte == b']')?;
            let (name, after) = name.split_at(end);
            if let Some(name) = name.strip_suffix(b":") {
                let name = std::str::from_utf8(name).ok()?;
                if !POSIX_CLASSES.contains(&name) {
                    return None;
                }
                if name == "space" {
                    members.push_str(r"\t\n\r\x20");
                } else {
                    for part in ["[:", name, ":]"] {
                        members.push_str(part);
                    }
                }
                rest = after.get(1..)?;
                start = None;
                continue;
            }
        }
        let ends_range = rest.first().is_some_and(|&next| next != b']');
        if byte == b'-'
            && ends_range
            && let Some(from) = start.take()
        {
            let (&to, next) = rest.split_first()?;
            rest = next;
            let to = if to == b'\\' {
                let (&escaped, next) = rest.split_first()?;
                rest = next;
                escaped
            } else {
                to
            };
            if from <= to {
                push_byte(&mut members, from);
                members.push('-');
                push_byte(&mut members, to);
            }
            continue;
        }
        let member = if byte == b'\\' {
            let (&escaped, next) = rest.split_first()?;
            rest = next;
            escaped
        } else {
            byte
        };
        if !(ignore_case && member.is_ascii_uppercase()) {
            push_byte(&mut members, member);
        }
        start = Some(member);
    }
    let class = match (members.is_empty(), negated) {
        (true, true) => "[^/]".to_owned(),
        (true, false) => NOTHING.to_owned(),
        (false, true) => format!("[[^{members}]&&[^/]]"),
        (false, false) => format!("[[{members}]&&[^/]]"),
    };
    Some((class, rest))
}

/// The named classes git knows.
const POSIX_CLASSES: [&str; 12] = [
    "alnum", "alpha", "blank", "cntrl", "digit", "graph", "lower", "print", "punct", "space",
    "upper", "xdigit",
];

/// Adds `byte` to `expression` as itself.
fn push_byte(expression: &mut String, byte: u8) {
    let escaped = format!(r"\x{byte:02x}");
    expression.push_str(&escaped);
}
