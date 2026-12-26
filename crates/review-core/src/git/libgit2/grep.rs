//! Searching a tree, which libgit2 has no operation for.

use std::sync::atomic::{AtomicBool, Ordering};

use super::objects::{root_tree, walk};
use super::{Libgit2, object_id, open, present};
use crate::error::Error;
use crate::git::operations::Place;
use crate::git::{GrepLine, path_text};
use crate::ids::ObjectId;

/// How far into a file git looks for a NUL byte, which makes it binary.
const BINARY_PROBE: usize = 8000;

/// The mode of a symbolic link, which git does not search.
const SYMLINK: i32 = 0o120_000;

impl Libgit2 {
    pub(super) fn grep_at(
        place: &Place,
        commit: &ObjectId,
        needle: &str,
        ignore_case: bool,
        limit: usize,
        cancel: &AtomicBool,
    ) -> Result<Vec<GrepLine>, Error> {
        let repo = open(place)?;
        let mut found = Vec::new();
        let tree = root_tree(&repo, commit)?;
        walk(&repo, &tree, &mut Vec::new(), &mut |path, entry| {
            if cancel.load(Ordering::Relaxed) || found.len() >= limit {
                return Ok(false);
            }
            if entry.filemode() == SYMLINK {
                return Ok(true);
            }
            let id = object_id(entry.id())?;
            let blob = present(repo.find_blob(entry.id()), &id, "read a blob")?;
            let content = blob.content();
            let probe = content.get(..BINARY_PROBE).unwrap_or(content);
            if probe.contains(&0) {
                return Ok(true);
            }
            let lines = content.strip_suffix(b"\n").unwrap_or(content);
            for (line, text) in lines.split(|&byte| byte == b'\n').enumerate() {
                if found.len() >= limit {
                    return Ok(false);
                }
                if holds(text, needle.as_bytes(), ignore_case) {
                    found.push(GrepLine {
                        path: path_text(path),
                        line,
                        text: String::from_utf8_lossy(text)
                            .trim_end_matches('\r')
                            .to_owned(),
                    });
                }
            }
            Ok(true)
        })?;
        Ok(found)
    }
}

/// Whether `text` contains `needle`, in ASCII ignoring case if `ignore_case`, as git does where
/// the locale is `C`.
fn holds(text: &[u8], needle: &[u8], ignore_case: bool) -> bool {
    if needle.is_empty() {
        return true;
    }
    text.windows(needle.len()).any(|window| {
        if ignore_case {
            window.eq_ignore_ascii_case(needle)
        } else {
            window == needle
        }
    })
}
