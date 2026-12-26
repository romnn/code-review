//! Packing a private repository's objects.

use std::path::Path;

use super::Cli;
use super::read::object_lines;
use crate::error::Error;
use crate::ids::ObjectId;
use crate::store;

/// How many loose objects and packs a repository holds.
pub(in crate::git) struct ObjectCounts {
    pub loose: u64,
    pub packs: u64,
}

impl Cli {
    pub(in crate::git) fn object_counts(&self) -> Result<ObjectCounts, Error> {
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

    /// Writes every object `roots` reach, without a commit's parents, into one pack with deltas
    /// in the directory `staged`, which it creates, and returns the pack's name, `pack-<hash>`.
    pub(in crate::git) fn stage_pack(
        &self,
        roots: &[ObjectId],
        staged: &Path,
    ) -> Result<String, Error> {
        // With the path each object is at, by which git pairs the versions of a file to
        // delta one against the other.
        let listed = Self::run_command_with_input(
            self.command(),
            &["rev-list", "--objects", "--no-walk=unsorted", "--stdin"],
            object_lines(roots).as_bytes(),
            &[0],
        )?;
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
            &listed.stdout,
            &[0],
        )?;
        written_pack(&written.stdout, staged)
    }

    /// Checks that the object database `objects` alone holds every one of `roots` whole.
    pub(in crate::git) fn verify_alone(
        &self,
        objects: &Path,
        roots: &[ObjectId],
    ) -> Result<(), Error> {
        let mut alone = self.command();
        alone
            .env("GIT_OBJECT_DIRECTORY", objects)
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES");
        Self::run_command_with_input(
            alone,
            &["rev-list", "--objects", "--no-walk=unsorted", "--stdin"],
            object_lines(roots).as_bytes(),
            &[0],
        )?;
        Ok(())
    }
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
