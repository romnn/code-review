//! Fetching into a private repository.

use super::Cli;
use super::import::copy_pack;
use super::read::object_lines;
use crate::error::Error;
use crate::ids::ObjectId;

impl Cli {
    /// Fetches `refspecs` from `remote`; see [`FetchRepo::fetch`](crate::git::fetch::FetchRepo::fetch).
    pub(in crate::git) fn fetch(
        &self,
        remote: &str,
        refspecs: &[String],
        borrow: Option<&Self>,
        deepen: Option<u32>,
    ) -> Result<(), Error> {
        if let Some(source) = borrow {
            self.borrow(source)?;
        }
        let mut args: Vec<String> = [
            "-c",
            "fetch.unpackLimit=1",
            "-c",
            "transfer.unpackLimit=1",
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--no-write-commit-graph",
            "--no-filter",
            "--refmap=",
        ]
        .into_iter()
        .map(str::to_owned)
        .chain(deepen.map(|commits| format!("--deepen={commits}")))
        .collect();
        args.push(remote.to_owned());
        args.extend(refspecs.iter().cloned());
        let mut command = self.git();
        self.policy.prepare_remote(&mut command);
        Self::run_command(command, args)?;
        Ok(())
    }

    /// Makes what `source` has known here.
    ///
    /// Git dates an object of `source` anew when it writes one equal to it here, so a fetch
    /// keeps what it receives as a pack, and nothing else may be written here.
    fn borrow(&self, source: &Self) -> Result<(), Error> {
        let alternates = self.paths.git_dir.join("objects/info/alternates");
        let line = format!("{}\n", source.paths.common_dir.join("objects").display());
        std::fs::write(&alternates, line).map_err(|err| Error::io("write", &alternates, err))
    }

    /// Copies the history of `tips` that `source` holds, with where it stops.
    pub(in crate::git) fn seed(&self, source: &Self, tips: &[ObjectId]) -> Result<(), Error> {
        copy_pack(source, self, &["--revs"], object_lines(tips))?;
        let shallow = source.paths.common_dir.join("shallow");
        let target = self.paths.git_dir.join("shallow");
        std::fs::copy(&shallow, &target).map_err(|err| Error::io("copy", &shallow, err))?;
        // Refs make the tips known to the remote as commits this repository has.
        let refs: Vec<(String, ObjectId)> = tips
            .iter()
            .enumerate()
            .map(|(index, tip)| (format!("refs/code-review/tip-{index}"), tip.clone()))
            .collect();
        self.update_refs(&refs)
    }
}
