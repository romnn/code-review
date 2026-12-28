//! Packing a private repository's objects.

use std::path::Path;
use std::process::Command;

use super::Cli;
use super::read::object_lines;
use crate::error::Error;
use crate::git::operations::{ObjectCounts, Reached};
use crate::ids::ObjectId;
use crate::store;

impl Cli<'_> {
    pub(super) fn object_counts(&self) -> Result<ObjectCounts, Error> {
        let output = Self::run_command(self.command(), ["count-objects", "-v"])?;
        let count = |name: &str| {
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .find_map(|line| line.strip_prefix(name)?.trim().parse::<u64>().ok())
                .unwrap_or_default()
        };
        Ok(ObjectCounts {
            loose: count("count:"),
            packs: count("packs:"),
        })
    }

    pub(super) fn reach(&self, roots: &[ObjectId]) -> Result<Vec<Reached>, Error> {
        // Each object with the path it is at.
        let listed = Self::run_command_with_input(
            self.command(),
            &["rev-list", "--objects", "--no-walk=unsorted", "--stdin"],
            object_lines(roots).as_bytes(),
            &[0],
        )?;
        let described = Self::run_command_with_input(
            self.command(),
            &[
                "cat-file",
                "--buffer",
                "--batch-check=%(objectname) %(objecttype) %(objectsize) %(rest)",
            ],
            &listed.stdout,
            &[0],
        )?;
        let lines = described.stdout.split(|&byte| byte == b'\n');
        lines.filter(|line| !line.is_empty()).map(reached).collect()
    }

    pub(super) fn stage_pack(&self, objects: &[&Reached], staged: &Path) -> Result<String, Error> {
        let mut listed = Vec::new();
        for object in objects {
            listed.extend_from_slice(object.oid.as_str().as_bytes());
            listed.push(b' ');
            listed.extend_from_slice(&object.path);
            listed.push(b'\n');
        }
        store::create_dir(staged)?;
        let mut pack = self.command();
        self.durable(&mut pack);
        // Nothing of the clone's configuration, and one pack whatever its size.
        pack.env("GIT_CONFIG_COUNT", "0");
        let written = Self::run_command_with_input(
            pack,
            &[
                "-c",
                "pack.packSizeLimit=0",
                "pack-objects",
                "--quiet",
                "--delta-base-offset",
                &staged.join("pack").to_string_lossy(),
            ],
            &listed,
            &[0],
        )?;
        written_pack(&written.stdout, staged)
    }

    pub(super) fn verify_alone(&self, objects: &Path, roots: &[ObjectId]) -> Result<(), Error> {
        Self::run_command_with_input(
            self.alone(objects),
            &["rev-list", "--objects", "--no-walk=unsorted", "--stdin"],
            object_lines(roots).as_bytes(),
            &[0],
        )?;
        Ok(())
    }

    pub(super) fn blobs_alone(
        &self,
        objects: &Path,
    ) -> Result<Option<Vec<(ObjectId, u64)>>, Error> {
        let listed = Self::run_command(
            self.alone(objects),
            [
                "cat-file",
                "--buffer",
                "--batch-all-objects",
                "--batch-check=%(objectname) %(objecttype) %(objectsize)",
            ],
        )?;
        let lines = listed.stdout.split(|&byte| byte == b'\n');
        lines
            .filter(|line| !line.is_empty())
            .map(|line| {
                let Reached { oid, blob, .. } = reached(line)?;
                Ok(blob.map(|size| (oid, size)))
            })
            .collect()
    }

    pub(super) fn check_alone(&self, objects: &Path) -> Result<(), Error> {
        for file in store::entries(&objects.join("pack"))? {
            if file.extension().is_some_and(|extension| extension == "idx") {
                let mut verify = self.alone(objects);
                verify.arg("verify-pack").arg(file);
                Self::run_command(verify, [] as [&str; 0])?;
            }
        }
        Ok(())
    }

    /// Returns a git command that has the object database `objects` alone.
    fn alone(&self, objects: &Path) -> Command {
        let mut command = self.command();
        command
            .env("GIT_OBJECT_DIRECTORY", objects)
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES");
        command
    }
}

/// The object a `line` of `cat-file --batch-check` describes: its ID, type and size, and the path
/// it is at, if the line goes on.
fn reached(line: &[u8]) -> Result<Reached, Error> {
    let mut words = line.splitn(4, |&byte| byte == b' ');
    let mut word = || String::from_utf8_lossy(words.next().unwrap_or_default());
    let (oid, kind, size) = (word(), word(), word());
    let unexpected = || Error::UnexpectedOutput {
        program: "git",
        command: "cat-file".to_owned(),
        detail: String::from_utf8_lossy(line).into_owned(),
    };
    Ok(Reached {
        oid: ObjectId::parse(&oid)?,
        blob: match &*kind {
            "blob" => Some(size.parse().map_err(|_| unexpected())?),
            "tree" | "commit" | "tag" => None,
            _ => return Err(unexpected()),
        },
        path: words.next().unwrap_or_default().to_vec(),
    })
}

/// The name, `pack-<hash>`, of the one pack `pack-objects` wrote into `staged`, by what it
/// printed, `written`: exactly one hash, whose pack and index are both there.
fn written_pack(written: &[u8], staged: &Path) -> Result<String, Error> {
    let printed = String::from_utf8_lossy(written);
    let mut hashes = printed.split_whitespace();
    let name = match (hashes.next(), hashes.next()) {
        (Some(hash), None) if hash.bytes().all(|byte| byte.is_ascii_hexdigit()) => {
            format!("pack-{hash}")
        }
        _ => String::new(),
    };
    let whole = !name.is_empty()
        && ["pack", "idx"]
            .iter()
            .all(|extension| staged.join(format!("{name}.{extension}")).is_file());
    if whole {
        Ok(name)
    } else {
        Err(Error::CommandFailed {
            program: "git",
            args: "pack-objects".to_owned(),
            stderr: format!("wrote other than one whole pack: {}", printed.trim()),
        })
    }
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre;

    use super::*;

    /// Only output that names exactly one pack, whose pack and index are both there, counts:
    /// two hashes, as a split writes, or a pack without its index, is refused.
    #[test]
    fn only_one_whole_pack_counts() -> eyre::Result<()> {
        let staged = tempfile::tempdir()?;
        for name in ["pack-aa", "pack-bb"] {
            for extension in ["pack", "idx"] {
                std::fs::write(staged.path().join(format!("{name}.{extension}")), b"")?;
            }
        }
        assert_eq!(written_pack(b"aa\n", staged.path())?, "pack-aa");
        assert!(written_pack(b"aa\nbb\n", staged.path()).is_err());
        assert!(written_pack(b"", staged.path()).is_err());
        std::fs::remove_file(staged.path().join("pack-bb.idx"))?;
        assert!(written_pack(b"bb\n", staged.path()).is_err());
        Ok(())
    }
}
