//! The rules by which git ignores files.
//!
//! libgit2 has them too, but drops a rule that takes back one of another file, such as `!x.log`
//! in a folder's `.gitignore` after `*.log` in the root's, and so hides files git shows.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use git2::Repository;
use ignore::gitignore::{Gitignore, GitignoreBuilder, gitconfig_excludes_path};

use super::scan::{Tracked, os_path};
use super::{failed, refused};
use crate::error::Error;
use crate::git::ignore::JudgeIgnored;

/// The rules of a working tree.
#[derive(Debug)]
pub(super) struct Excludes {
    work_tree: PathBuf,
    ignore_case: bool,
    /// The rules for the whole working tree, the stronger file last.
    everywhere: Vec<Gitignore>,
}

impl Excludes {
    pub(super) fn of(clone: &Repository, work_tree: &Path) -> Result<Self, Error> {
        let mut config = clone.config().map_err(failed("read the configuration"))?;
        let config = config
            .snapshot()
            .map_err(failed("read the configuration"))?;
        let mut excludes = Self {
            work_tree: work_tree.to_owned(),
            ignore_case: config.get_bool("core.ignorecase").unwrap_or(false),
            everywhere: Vec::new(),
        };
        let configured = config.get_path("core.excludesfile").ok();
        let files = [
            configured.or_else(gitconfig_excludes_path),
            Some(clone.commondir().join("info/exclude")),
        ];
        for file in files.into_iter().flatten().filter(|file| file.is_file()) {
            let rules = excludes.rules(work_tree, &file)?;
            excludes.everywhere.push(rules);
        }
        Ok(excludes)
    }

    /// The rules that hold in the working tree's root.
    pub(super) fn at_root(&self) -> Result<Vec<Gitignore>, Error> {
        let mut stack = self.everywhere.clone();
        self.enter(&self.work_tree, &mut stack)?;
        Ok(stack)
    }

    /// Adds the rules of the `.gitignore` in `folder` to the `stack` of those above it, and
    /// returns whether it has any.
    pub(super) fn enter(&self, folder: &Path, stack: &mut Vec<Gitignore>) -> Result<bool, Error> {
        let file = folder.join(".gitignore");
        // Git follows no symbolic link to one.
        if !file.symlink_metadata().is_ok_and(|file| file.is_file()) {
            return Ok(false);
        }
        stack.push(self.rules(folder, &file)?);
        Ok(true)
    }

    fn rules(&self, folder: &Path, file: &Path) -> Result<Gitignore, Error> {
        let unread = |err: ignore::Error| refused("read what is ignored", err.to_string());
        let mut builder = GitignoreBuilder::new(folder);
        builder.case_insensitive(self.ignore_case).map_err(unread)?;
        match builder.add(file) {
            None => builder.build().map_err(unread),
            Some(err) => Err(unread(err)),
        }
    }
}

/// Whether the rules of `stack` ignore `path`: the last that matches says.
pub(super) fn ignores(stack: &[Gitignore], path: &Path, is_folder: bool) -> bool {
    let mut matches = stack
        .iter()
        .rev()
        .map(|rules| rules.matched(path, is_folder));
    matches
        .find(|found| !found.is_none())
        .is_some_and(|found| found.is_ignore())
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
            if !self.tracked.holds(path.as_bytes()) && self.ignores_below(&root, path)? {
                ignored.insert(path.to_owned());
            }
        }
        Ok(ignored)
    }
}

impl Judge {
    /// Whether `path` or a folder it is in is ignored.
    fn ignores_below(&self, root: &[Gitignore], path: &str) -> Result<bool, Error> {
        let mut stack = root.to_vec();
        let mut at = self.excludes.work_tree.clone();
        let mut names = path.split('/').filter(|name| !name.is_empty()).peekable();
        while let Some(name) = names.next() {
            at.push(os_path(name.as_bytes()));
            let is_folder = names.peek().is_some()
                || path.ends_with('/')
                || at.symlink_metadata().is_ok_and(|at| at.is_dir());
            if ignores(&stack, &at, is_folder) {
                return Ok(true);
            }
            if is_folder {
                self.excludes.enter(&at, &mut stack)?;
            }
        }
        Ok(false)
    }
}
