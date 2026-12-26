//! The attributes that git's files set for a path.
//!
//! libgit2 reads them too, but not as git does: it knows no pattern in quotes, has the rules of a
//! `.gitattributes` on disk and of the staged one hold at once, and takes some lines that git
//! passes over.
//! An attribute can make a change disappear, so the engine reads them itself.

use std::collections::HashMap;
use std::path::Path;

use git2::{Config, Index, ObjectType, Repository, Tree};
use regex::bytes::RegexSet;

use super::endings::Endings;
use super::files::{Files, os_path, read_rules};
use super::objects::root_tree;
use super::pattern::matcher;
use super::settings::{setting, users_file};
use super::{Libgit2, failed, found, object_id, open, present, refused};
use crate::error::Error;
use crate::git::operations::{AttributeValue, PathAttribute, Place};
use crate::ids::ObjectId;

const WHAT: &str = "look up attributes";

/// The file with the rules for all users.
///
/// Git has it below where it is installed, which only git itself knows.
const FOR_ALL_USERS: &str = "/etc/gitattributes";

/// What git has set before it reads any file.
const BUILT_IN: &[u8] = b"[attr]binary -diff -merge -text";

/// From about this length on, a line is none to git, and more than one to an older git.
const TOO_LONG: usize = 2000;

/// What stands between the words of a line.
const BLANKS: [u8; 4] = *b" \t\r\n";

impl Libgit2 {
    /// Returns the attributes `names` of each of `paths` in `commit`, or `None` once they hold more
    /// than `max_bytes`.
    pub(super) fn attributes_at(
        place: &Place,
        commit: &ObjectId,
        paths: &[&str],
        names: &[&str],
        max_bytes: usize,
    ) -> Result<Option<Vec<PathAttribute>>, Error> {
        let repo = open(place)?;
        let tree = root_tree(&repo, commit)?;
        let mut attributes = Attributes::open(place, &repo, Source::Commit(&tree))?;
        let mut values = Vec::new();
        let mut bytes = 0;
        for &path in paths {
            let found = attributes.of(path.as_bytes())?;
            for &name in names {
                let value = found.get(name);
                bytes += path.len() + name.len();
                if let AttributeValue::Text(text) = value {
                    bytes += text.len();
                }
                if bytes > max_bytes {
                    return Ok(None);
                }
                values.push(PathAttribute {
                    path: path.to_owned(),
                    name: name.to_owned(),
                    value: value.clone(),
                });
            }
        }
        Ok(Some(values))
    }
}

/// Where the `.gitattributes` of each folder is read.
#[derive(Clone, Copy)]
pub(super) enum Source<'a> {
    Commit(&'a Tree<'a>),
    Index(&'a Index),
    /// On disk, and in the index where there is none.
    WorkTree(&'a Files<'a>, &'a Index),
}

/// An attribute with its value, as one word of a line sets it.
struct Setting {
    name: String,
    value: AttributeValue,
}

/// The rules of one file, which hold below a folder.
struct Rules {
    /// The length of the folder's path, with the `/` at its end.
    below: usize,
    patterns: RegexSet,
    /// What each pattern sets, in the order of the file.
    settings: Vec<Vec<Setting>>,
}

/// The attributes of the files of one source, read once.
pub(super) struct Attributes<'a> {
    repo: &'a Repository,
    source: Source<'a>,
    ignore_case: bool,
    /// Whether `core.autocrlf` is on.
    autocrlf: bool,
    /// The rules for all users, then the user's own, the weakest of all.
    global: Vec<Rules>,
    /// The rules of the folders asked for so far, by their paths, which end in `/`.
    folders: HashMap<Vec<u8>, Option<Rules>>,
    /// The rules in the clone's `info/attributes`, the strongest of all.
    info: Option<Rules>,
    /// What else an attribute sets when it is set, by its name.
    macros: HashMap<String, Vec<Setting>>,
}

impl<'a> Attributes<'a> {
    /// Reads the attributes of `source` in `repo`, the repository at `place`.
    pub(super) fn open(
        place: &Place,
        repo: &'a Repository,
        source: Source<'a>,
    ) -> Result<Self, Error> {
        if setting(place, repo, "attr.tree")?.is_some() {
            return Err(refused(
                WHAT,
                "libgit2 does not know `attr.tree`".to_owned(),
            ));
        }
        let is_on = |value: Option<String>| match value {
            Some(value) => Config::parse_bool(value).map_err(failed(WHAT)),
            None => Ok(false),
        };
        let autocrlf = setting(place, repo, "core.autocrlf")?;
        let is_input = |value: &String| value.eq_ignore_ascii_case("input");
        let mut attributes = Self {
            repo,
            source,
            ignore_case: is_on(setting(place, repo, "core.ignorecase")?)?,
            autocrlf: autocrlf.as_ref().is_some_and(is_input) || is_on(autocrlf)?,
            global: Vec::new(),
            folders: HashMap::new(),
            info: None,
            macros: HashMap::new(),
        };
        // From the weakest to the strongest, since the last definition of a macro is the one.
        attributes.rules(BUILT_IN, 0)?;
        let users = users_file(place, repo, "core.attributesfile", "attributes")?;
        for file in [Some(Path::new(FOR_ALL_USERS)), users.as_deref()] {
            if let Some(text) = file.map(read_rules).transpose()?.flatten() {
                let rules = attributes.rules(&text, 0)?;
                attributes.global.push(rules);
            }
        }
        attributes.enter(b"")?;
        if let Some(text) = read_rules(&repo.commondir().join("info/attributes"))? {
            attributes.info = Some(attributes.rules(&text, 0)?);
        }
        Ok(attributes)
    }

    /// The attributes of the file at `path`.
    pub(super) fn of(&mut self, path: &[u8]) -> Result<Found<'_>, Error> {
        let slashes = path.iter().enumerate().filter(|&(_, &byte)| byte == b'/');
        let mut folders = vec![&b""[..]];
        folders.extend(slashes.filter_map(|(at, _)| path.get(..=at)));
        for folder in &folders {
            self.enter(folder)?;
        }
        let folders = folders.iter().rev();
        let folders = folders.filter_map(|&folder| self.folders.get(folder)?.as_ref());
        let mut found = Found(HashMap::new());
        for rules in self
            .info
            .iter()
            .chain(folders)
            .chain(self.global.iter().rev())
        {
            let matches = rules
                .patterns
                .matches(path.get(rules.below..).unwrap_or_default());
            for settings in matches.iter().rev().filter_map(|at| rules.settings.get(at)) {
                found.add(settings, &self.macros);
            }
        }
        Ok(found)
    }

    /// Which line endings of the file at `path` become LF.
    ///
    /// # Errors
    ///
    /// Returns an error for a file that git would convert in another way as well.
    pub(super) fn endings(&mut self, path: &[u8]) -> Result<Endings, Error> {
        let autocrlf = self.autocrlf;
        let found = self.of(path)?;
        for name in ["working-tree-encoding", "ident"] {
            if found.has(name) {
                let path = String::from_utf8_lossy(path);
                let why = format!("libgit2 does not know the `{name}` attribute of {path}");
                return Err(refused("read a file", why));
            }
        }
        let [text, crlf, eol] = ["text", "crlf", "eol"].map(|name| found.get(name));
        Ok(Endings::of(text, crlf, eol, autocrlf))
    }

    /// Reads the rules of `folder` once, also when it has none.
    fn enter(&mut self, folder: &[u8]) -> Result<(), Error> {
        if !self.folders.contains_key(folder) {
            let rules = match self.text_in(folder)? {
                Some(text) => Some(self.rules(&text, folder.len())?),
                None => None,
            };
            self.folders.insert(folder.to_vec(), rules);
        }
        Ok(())
    }

    /// The text of the `.gitattributes` in `folder`, if it has one.
    fn text_in(&self, folder: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        let file = [folder, b".gitattributes"].concat();
        let id = match self.source {
            Source::Commit(tree) => {
                let entry = found(tree.get_path(&os_path(&file)), WHAT)?;
                let blob = entry.filter(|entry| entry.kind() == Some(ObjectType::Blob));
                blob.map(|entry| entry.id())
            }
            Source::Index(index) => index.get_path(&os_path(&file), 0).map(|entry| entry.id),
            Source::WorkTree(files, index) => {
                if let Some(text) = files.rules(&file)? {
                    return Ok(Some(text));
                }
                index.get_path(&os_path(&file), 0).map(|entry| entry.id)
            }
        };
        let Some(id) = id else {
            return Ok(None);
        };
        let blob = present(self.repo.find_blob(id), &object_id(id)?, WHAT)?;
        // Git reads a blob up to a NUL.
        let text = blob.content().split(|&byte| byte == 0).next();
        Ok(text.map(<[u8]>::to_vec))
    }

    /// Reads the rules in `text`, which hold below a folder whose name has `below` bytes, and takes
    /// in the macros it defines, which only files that hold everywhere can.
    fn rules(&mut self, text: &[u8], below: usize) -> Result<Rules, Error> {
        let (mut patterns, mut settings) = (Vec::new(), Vec::new());
        for line in text.split(|&byte| byte == b'\n') {
            if line.len() >= TOO_LONG {
                let length = line.len();
                let why = format!("libgit2 does not know a line of attributes with {length} bytes");
                return Err(refused(WHAT, why));
            }
            let Some(line) = Line::of(line) else {
                continue;
            };
            match line.pattern.strip_prefix(b"[attr]") {
                Some(name) if !name.is_empty() => {
                    let mut words = name.split(|byte| BLANKS.contains(byte));
                    let name = words.find(|word| !word.is_empty());
                    if below == 0
                        && let Some(name) = name.and_then(attribute_name)
                    {
                        self.macros.insert(name, line.settings);
                    }
                }
                _ => {
                    patterns.push(line.pattern);
                    settings.push(line.settings);
                }
            }
        }
        Ok(Rules {
            below,
            patterns: matcher(&patterns, self.ignore_case)?,
            settings,
        })
    }
}

/// The attributes of one path, by name, that a rule decides.
pub(super) struct Found<'a>(HashMap<&'a str, &'a AttributeValue>);

impl<'a> Found<'a> {
    pub(super) fn get(&self, name: &str) -> &'a AttributeValue {
        self.0
            .get(name)
            .copied()
            .unwrap_or(&AttributeValue::Unspecified)
    }

    /// Whether the attribute `name` is set, to whatever value.
    pub(super) fn has(&self, name: &str) -> bool {
        !matches!(
            self.get(name),
            AttributeValue::Unspecified | AttributeValue::Unset
        )
    }

    /// Adds the `settings` of a rule to those of stronger ones: the last counts first, and the first
    /// value an attribute gets stays.
    ///
    /// A macro is there before what else it sets, so one that sets itself comes to an end.
    fn add(&mut self, settings: &'a [Setting], macros: &'a HashMap<String, Vec<Setting>>) {
        for Setting { name, value } in settings.iter().rev() {
            if self.0.contains_key(name.as_str()) {
                continue;
            }
            self.0.insert(name, value);
            if *value == AttributeValue::Set
                && let Some(settings) = macros.get(name)
            {
                self.add(settings, macros);
            }
        }
    }
}

/// A line that sets attributes.
struct Line {
    /// The pattern of the paths it is for, or `[attr]` and the name of the macro it defines.
    pattern: Vec<u8>,
    settings: Vec<Setting>,
}

impl Line {
    /// Reads `line`, or `None` when it sets nothing: for a comment, for a pattern that no file can
    /// match, and for a line with a mistake, which git passes over as a whole.
    fn of(line: &[u8]) -> Option<Self> {
        // Git reads a line up to a NUL.
        let line = line.split(|&byte| byte == 0).next()?;
        let start = line.iter().position(|byte| !BLANKS.contains(byte))?;
        let text = line.get(start..)?;
        if text.starts_with(b"#") {
            return None;
        }
        let (pattern, rest) = quoted(text).unwrap_or_else(|| {
            let end = text.iter().position(|byte| BLANKS.contains(byte));
            let (pattern, rest) = text.split_at(end.unwrap_or(text.len()));
            (pattern.to_vec(), rest)
        });
        // Quotes can hold a NUL, too.
        let pattern = pattern.split(|&byte| byte == 0).next()?.to_vec();
        if pattern.starts_with(b"!") || pattern.ends_with(b"/") {
            return None;
        }
        let words = rest.split(|byte| BLANKS.contains(byte));
        let settings = words.filter(|word| !word.is_empty()).map(Setting::of);
        Some(Self {
            pattern,
            settings: settings.collect::<Option<_>>()?,
        })
    }
}

impl Setting {
    /// Reads one word of a line, such as `text`, `-text`, `!text` or `eol=lf`, or `None` for a
    /// mistake.
    fn of(word: &[u8]) -> Option<Self> {
        let mut parts = word.splitn(2, |&byte| byte == b'=');
        let (name, value) = (parts.next()?, parts.next());
        let (name, value) = match (name.split_first()?, value) {
            ((b'-', name), _) => (name, AttributeValue::Unset),
            ((b'!', name), _) => (name, AttributeValue::Unspecified),
            (_, None) => (name, AttributeValue::Set),
            (_, Some(value)) => {
                let value = String::from_utf8_lossy(value).into_owned();
                (name, AttributeValue::Text(value))
            }
        };
        Some(Self {
            name: attribute_name(name)?,
            value,
        })
    }
}

/// `name` if an attribute can have it.
fn attribute_name(name: &[u8]) -> Option<String> {
    let is_known = |byte: &u8| byte.is_ascii_alphanumeric() || b"-._".contains(byte);
    let is_name = !name.is_empty() && name.iter().all(is_known);
    let is_reserved = name.starts_with(b"-") || name.starts_with(b"builtin_");
    (is_name && !is_reserved).then(|| String::from_utf8_lossy(name).into_owned())
}

/// The text in the quotes that `line` starts with, written as in C, and what follows them, or
/// `None` when it starts with none that git knows.
fn quoted(line: &[u8]) -> Option<(Vec<u8>, &[u8])> {
    let mut rest = line.strip_prefix(b"\"")?;
    let mut text = Vec::new();
    loop {
        let (&byte, next) = rest.split_first()?;
        rest = next;
        if byte == b'"' {
            return Some((text, rest));
        }
        if byte != b'\\' {
            text.push(byte);
            continue;
        }
        let (&escape, next) = rest.split_first()?;
        rest = next;
        text.push(match escape {
            b'a' => 0x07,
            b'b' => 0x08,
            b't' => b'\t',
            b'n' => b'\n',
            b'v' => 0x0b,
            b'f' => 0x0c,
            b'r' => b'\r',
            b'"' | b'\\' => escape,
            b'0'..=b'3' => {
                let (digits, next) = rest.split_at_checked(2)?;
                rest = next;
                digits.iter().try_fold(escape - b'0', |number, digit| {
                    matches!(digit, b'0'..=b'7').then(|| number * 8 + (digit - b'0'))
                })?
            }
            _ => return None,
        });
    }
}
