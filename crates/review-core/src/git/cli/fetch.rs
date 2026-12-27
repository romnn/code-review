//! Fetching into a private repository.

use super::Cli;
use super::import::copy_pack;
use super::read::object_lines;
use crate::error::Error;
use crate::ids::ObjectId;

impl Cli<'_> {
    pub(super) fn fetch(
        &self,
        remote: &str,
        refspecs: &[String],
        borrow: Option<Cli<'_>>,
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
            // A partial clone can lack more objects than a command line has room for.
            "--stdin",
        ]
        .into_iter()
        .map(str::to_owned)
        .chain(deepen.map(|commits| format!("--deepen={commits}")))
        .collect();
        args.push(remote.to_owned());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut command = self.git();
        self.place.policy.prepare_remote(&mut command);
        Self::run_command_with_input(command, &args, refspecs.join("\n").as_bytes(), &[0])?;
        Ok(())
    }

    /// Makes what `source` has known here.
    ///
    /// Git dates an object of `source` anew when it writes one equal to it here, so a fetch
    /// keeps what it receives as a pack, and nothing else may be written here.
    fn borrow(&self, source: Cli<'_>) -> Result<(), Error> {
        let alternates = self.place.paths.git_dir.join("objects/info/alternates");
        let line = format!(
            "{}\n",
            source.place.paths.common_dir.join("objects").display()
        );
        std::fs::write(&alternates, line).map_err(|err| Error::io("write", &alternates, err))
    }

    pub(super) fn seed(&self, source: Cli<'_>, tips: &[ObjectId]) -> Result<(), Error> {
        copy_pack(source, *self, &["--revs"], object_lines(tips))?;
        let shallow = source.place.paths.common_dir.join("shallow");
        let target = self.place.paths.git_dir.join("shallow");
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
