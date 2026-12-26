//! What git ignores, through `git check-ignore` on a copy of the index.

use std::collections::HashSet;

use super::Cli;
use super::scratch::Scratch;
use crate::error::Error;
use crate::git::ignore::JudgeIgnored;
use crate::git::operations::Objects;

/// The rules of a checkout, with a copy of its index as it was when this was made.
#[derive(Debug)]
pub(super) struct IgnoreCheck {
    scratch: Scratch,
}

impl IgnoreCheck {
    pub(super) fn new(archive: Cli<'_>, source: Cli<'_>) -> Result<Self, Error> {
        let scratch = Scratch::new(archive, source, Objects::Disposable)?;
        Ok(Self { scratch })
    }
}

impl JudgeIgnored for IgnoreCheck {
    fn ignored(&self, paths: &mut dyn Iterator<Item = &str>) -> Result<HashSet<String>, Error> {
        // Exit status 1 means that none of the paths is ignored.
        let output = Cli::run_command_with_paths(
            self.scratch.command(),
            &["check-ignore", "-z", "--stdin"],
            paths.map(str::as_bytes),
            &[0, 1],
        )?;
        Ok(output
            .stdout
            .split(|&byte| byte == 0)
            .filter(|path| !path.is_empty())
            .map(|path| String::from_utf8_lossy(path).into_owned())
            .collect())
    }
}
