//! The rules by which git ignores files.
//!
//! libgit2 has them too, but drops a rule that takes back one of another file, such as `!x.log`
//! in a folder's `.gitignore` after `*.log` in the root's, and so hides files git shows.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use git2::Repository;
use regex::bytes::RegexSet;

use super::files::{os_path, read_rules};
use super::pattern::matcher;
use super::scan::Tracked;
use super::settings::users_file;
use super::{failed, refused};
use crate::error::Error;
use crate::git::ignore::JudgeIgnored;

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
                .or_else(|| users_file("ignore")),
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
        let Some(text) = read_rules(file)? else {
            return Ok(None);
        };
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
            patterns.push(pattern.to_vec());
            effects.push(Effect {
                takes_back,
                only_folders,
            });
        }
        let patterns = matcher(&patterns, self.ignore_case)?;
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

/// `line` without the spaces at its end, but one after a backslash.
fn without_trailing_spaces(line: &[u8]) -> &[u8] {
    let spaces = line.iter().rev().take_while(|&&byte| byte == b' ').count();
    let end = line.len() - spaces;
    let text = line.get(..end).unwrap_or(line);
    let backslashes = text.iter().rev().take_while(|&&byte| byte == b'\\').count();
    let escaped = spaces > 0 && backslashes % 2 == 1;
    line.get(..end + usize::from(escaped)).unwrap_or(line)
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
