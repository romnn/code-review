//! The rules by which git ignores files.
//!
//! libgit2 has them too, but drops a rule that takes back one of another file, such as `!x.log`
//! in a folder's `.gitignore` after `*.log` in the root's, and so hides files git shows.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use git2::Repository;
use regex::bytes::{RegexSet, RegexSetBuilder};

use super::files::os_path;
use super::scan::Tracked;
use super::{failed, refused};
use crate::error::Error;
use crate::git::ignore::JudgeIgnored;

/// A regular expression that nothing matches, for a pattern that is not finished.
const NOTHING: &str = r"[^\x00-\xff]";

/// The rules of one file, which hold below a folder.
#[derive(Debug, Clone)]
pub(super) struct Rules {
    /// How many bytes of a path name the folder.
    below: usize,
    patterns: RegexSet,
    /// What each pattern does, in the order of the file.
    effects: Vec<Effect>,
}

/// What a rule does with a path its pattern matches.
#[derive(Debug, Clone, Copy)]
struct Effect {
    takes_back: bool,
    only_folders: bool,
}

/// Where the rules of a working tree are.
#[derive(Debug)]
pub(super) struct Excludes {
    work_tree: PathBuf,
    ignore_case: bool,
    /// The rules for the whole working tree, the stronger file last.
    everywhere: Vec<Rules>,
}

impl Excludes {
    pub(super) fn of(clone: &Repository, work_tree: &Path) -> Result<Self, Error> {
        let what = "read the configuration";
        let mut config = clone.config().map_err(failed(what))?;
        let config = config.snapshot().map_err(failed(what))?;
        let mut excludes = Self {
            work_tree: work_tree.to_owned(),
            ignore_case: config.get_bool("core.ignorecase").unwrap_or(false),
            everywhere: Vec::new(),
        };
        let configured = config.get_path("core.excludesfile").ok();
        let files = [
            configured
                .map(|file| work_tree.join(file))
                .or_else(users_file),
            Some(clone.commondir().join("info/exclude")),
        ];
        for file in files.into_iter().flatten() {
            let rules = excludes.rules(&file, 0)?;
            excludes.everywhere.extend(rules);
        }
        Ok(excludes)
    }

    /// The rules that hold in the working tree's root, the stronger last.
    pub(super) fn at_root(&self) -> Result<Vec<Rules>, Error> {
        let mut stack = self.everywhere.clone();
        self.enter(b"", &mut stack)?;
        Ok(stack)
    }

    /// Adds the rules of the `.gitignore` in `folder`, which ends in `/`, to the `stack` of those
    /// above it, and returns whether it has any.
    pub(super) fn enter(&self, folder: &[u8], stack: &mut Vec<Rules>) -> Result<bool, Error> {
        let file = self.work_tree.join(os_path(folder)).join(".gitignore");
        // Git follows no symbolic link to one.
        if file.symlink_metadata().is_ok_and(|file| file.is_symlink()) {
            return Ok(false);
        }
        let rules = self.rules(&file, folder.len())?;
        let some = rules.is_some();
        stack.extend(rules);
        Ok(some)
    }

    /// Reads the rules of `file`, or `None` when it is not there.
    fn rules(&self, file: &Path, below: usize) -> Result<Option<Rules>, Error> {
        let text = match std::fs::read(file) {
            Ok(text) => text,
            // One the user may not read hides nothing, as with git.
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::PermissionDenied
                        | std::io::ErrorKind::NotFound
                        | std::io::ErrorKind::NotADirectory
                        | std::io::ErrorKind::IsADirectory
                ) =>
            {
                return Ok(None);
            }
            Err(err) => return Err(Error::io("read", file, err)),
        };
        let text = text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&text);
        let (mut patterns, mut effects) = (Vec::new(), Vec::new());
        for line in text.split(|&byte| byte == b'\n') {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.is_empty() || line.starts_with(b"#") {
                continue;
            }
            let line = without_trailing_spaces(line);
            let (line, takes_back) = match line.strip_prefix(b"!") {
                Some(line) => (line, true),
                None => (line, false),
            };
            let (pattern, only_folders) = match line.strip_suffix(b"/") {
                Some(pattern) => (pattern, true),
                None => (line, false),
            };
            patterns.push(expression(pattern, self.ignore_case));
            effects.push(Effect {
                takes_back,
                only_folders,
            });
        }
        let patterns = RegexSetBuilder::new(patterns)
            .unicode(false)
            .dot_matches_new_line(true)
            .case_insensitive(self.ignore_case)
            .build()
            .map_err(|err| refused("read what is ignored", err.to_string()))?;
        Ok(Some(Rules {
            below,
            patterns,
            effects,
        }))
    }
}

/// Whether the rules of `stack` ignore `path`: the last that matches says.
pub(super) fn ignores(stack: &[Rules], path: &[u8], is_folder: bool) -> bool {
    stack
        .iter()
        .rev()
        .find_map(|rules| {
            let matches = rules.patterns.matches(path.get(rules.below..)?);
            let effects = matches.iter().rev().filter_map(|at| rules.effects.get(at));
            effects
                .filter(|effect| is_folder || !effect.only_folders)
                .map(|effect| !effect.takes_back)
                .next()
        })
        .unwrap_or(false)
}

/// The file with the user's own rules, unless the configuration names one.
fn users_file() -> Option<PathBuf> {
    let folder = std::env::var_os("XDG_CONFIG_HOME").filter(|folder| !folder.is_empty());
    let folder = folder.map(PathBuf::from);
    let folder = folder.or_else(|| Some(std::env::home_dir()?.join(".config")))?;
    Some(folder.join("git/ignore"))
}

/// `line` without the spaces at its end, but one after a backslash.
fn without_trailing_spaces(line: &[u8]) -> &[u8] {
    let spaces = line.iter().rev().take_while(|&&byte| byte == b' ').count();
    let end = line.len() - spaces;
    let text = line.get(..end).unwrap_or(line);
    let backslashes = text.iter().rev().take_while(|&&byte| byte == b'\\').count();
    let escaped = spaces > 0 && backslashes % 2 == 1;
    line.get(..end + usize::from(escaped)).unwrap_or(line)
}

/// The regular expression for the paths below its file's folder that `pattern` matches.
///
/// A pattern without a slash is one for a name in any folder.
/// `*`, `?` and `[…]` match no slash, and `**` between slashes any number of folders.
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
                    None if starts && rest.is_empty() => expression.push_str(".*"),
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
                for part in ["[:", name, ":]"] {
                    members.push_str(part);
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
        // Git makes the letters of a path small to ignore their case, but not those in a class, so a
        // capital one matches nothing.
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

/// What is ignored in a working tree whose index was read once.
#[derive(Debug)]
pub(super) struct Judge {
    pub excludes: Excludes,
    pub tracked: Tracked,
}

impl JudgeIgnored for Judge {
    fn ignored(&self, paths: &mut dyn Iterator<Item = &str>) -> Result<HashSet<String>, Error> {
        let root = self.excludes.at_root()?;
        let mut ignored = HashSet::new();
        for path in paths {
            if self.tracked.in_submodule(path.as_bytes()) {
                let why = format!("{path} is in a submodule");
                return Err(refused("ask what is ignored", why));
            }
            if !self.tracked.holds(path.as_bytes()) && self.ignores(&root, path.as_bytes())? {
                ignored.insert(path.to_owned());
            }
        }
        Ok(ignored)
    }
}

impl Judge {
    /// Whether `path` or a folder it is in is ignored.
    fn ignores(&self, root: &[Rules], path: &[u8]) -> Result<bool, Error> {
        let mut stack = root.to_vec();
        for (at, _) in path.iter().enumerate().filter(|&(_, &byte)| byte == b'/') {
            let (folder, _) = path.split_at(at);
            if ignores(&stack, folder, true) {
                return Ok(true);
            }
            self.excludes.enter(path.split_at(at + 1).0, &mut stack)?;
        }
        if path.ends_with(b"/") {
            return Ok(false);
        }
        let on_disk = self.excludes.work_tree.join(os_path(path));
        let is_folder = on_disk.symlink_metadata().is_ok_and(|path| path.is_dir());
        Ok(ignores(&stack, path, is_folder))
    }
}
