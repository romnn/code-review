//! What git says of a repository: its refs, history, trees and configuration.
//!
//! What each answers is documented at [`Git`], or at [`Repo`] where that asks it by the same name.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::{Cli, diff_tree};
use crate::error::Error;
use crate::git::{DiffRenames, RawChange, RefEntry, TreeBlob, path_text};
#[cfg(doc)]
use crate::git::{Repo, operations::Git};
use crate::ids::ObjectId;

/// How many files rename detection compares at most, fixed rather than `diff.renameLimit`.
const RENAME_LIMIT: &str = "-l1000";

impl DiffRenames {
    fn options(self) -> &'static [&'static str] {
        match self {
            Self::Configured => &[],
            Self::Fixed => &[RENAME_LIMIT],
            Self::None => &["--no-renames"],
        }
    }
}

/// What some roots reach, by whether the repository has it.
pub(super) struct Reached {
    pub present: Vec<ObjectId>,
    pub lacking: Vec<ObjectId>,
}

impl Cli<'_> {
    pub(super) fn current_common_dir(&self) -> Result<PathBuf, Error> {
        self.run_text(["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .map(PathBuf::from)
    }

    pub(super) fn prefix(&self, directory: &Path) -> Result<Option<String>, Error> {
        let mut place = self.place.clone();
        place.paths.work_tree = Some(directory.to_path_buf());
        let probe = Cli {
            place: &place,
            ..*self
        };
        let args = [
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
            "--show-prefix",
        ];
        match probe.run_text(args) {
            Ok(text) => {
                let (common_dir, prefix) = text.split_once('\n').unwrap_or((&text, ""));
                let ours = Path::new(common_dir) == self.place.paths.common_dir;
                Ok(ours.then(|| prefix.to_owned()))
            }
            // No repository is there.
            Err(Error::CommandFailed { .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub(super) fn commit_at(&self, rev: &str) -> Result<Option<ObjectId>, Error> {
        self.object_at(&format!("{rev}^{{commit}}"))
    }

    pub(super) fn object_at(&self, rev: &str) -> Result<Option<ObjectId>, Error> {
        match self.run(["rev-parse", "--verify", "--quiet", "--end-of-options", rev]) {
            Ok(output) => Ok(parse_oid_lines(&output.stdout)?.into_iter().next()),
            Err(Error::CommandFailed { .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub(super) fn merge_bases(
        &self,
        target: &ObjectId,
        head: &ObjectId,
    ) -> Result<Vec<ObjectId>, Error> {
        match self.run(["merge-base", "--all", target.as_str(), head.as_str()]) {
            Ok(output) => parse_oid_lines(&output.stdout),
            // `git merge-base` exits with 1 when there is none.
            Err(Error::CommandFailed { .. }) => Ok(Vec::new()),
            Err(err) => Err(err),
        }
    }

    pub(super) fn is_shallow(&self) -> Result<bool, Error> {
        Ok(self.run_text(["rev-parse", "--is-shallow-repository"])? == "true")
    }

    #[tracing::instrument(name = "git_missing", skip_all, fields(oids = oids.len()))]
    pub(super) fn missing(&self, oids: &[ObjectId]) -> Result<Vec<ObjectId>, Error> {
        if oids.is_empty() {
            return Ok(Vec::new());
        }
        let input = object_lines(oids);
        let output = self.run_with_input(
            &["cat-file", "--batch-check", "--buffer"],
            input.as_bytes(),
            &[0],
        )?;
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.strip_suffix(" missing"))
            .map(|oid| ObjectId::parse(oid).map_err(Error::from))
            .collect()
    }

    /// Returns every object `roots` reach, themselves included, but a commit's parents: its
    /// tree, every tree below it and every blob, without the commits gitlinks name.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MissingObject`] when the repository lacks one of them, and an error when
    /// git fails.
    #[tracing::instrument(name = "git_closure", skip_all, fields(roots = roots.len()))]
    pub(super) fn closure(&self, roots: &[ObjectId]) -> Result<Vec<ObjectId>, Error> {
        let Reached { present, lacking } = self.reached(roots)?;
        match lacking.into_iter().next() {
            Some(missing) => Err(Error::MissingObject(missing)),
            None => Ok(present),
        }
    }

    /// Finds every object `roots` reach, themselves included, but a commit's parents; when it
    /// lacks any root, those are all it finds.
    pub(super) fn reached(&self, roots: &[ObjectId]) -> Result<Reached, Error> {
        let mut reached = Reached {
            present: Vec::new(),
            lacking: self.missing(roots)?,
        };
        if roots.is_empty() || !reached.lacking.is_empty() {
            return Ok(reached);
        }
        let input = object_lines(roots);
        let output = self.run_with_input(
            &[
                "rev-list",
                "--objects",
                "--no-walk=unsorted",
                "--missing=print",
                "--stdin",
            ],
            input.as_bytes(),
            &[0],
        )?;
        // `<object> [<path>]`, or `?<object>` for one the repository lacks.
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let first = line.split(' ').next().unwrap_or_default();
            match first.strip_prefix('?') {
                Some(missing) => reached.lacking.push(ObjectId::parse(missing)?),
                None => reached.present.push(ObjectId::parse(first)?),
            }
        }
        Ok(reached)
    }

    /// Returns the hash algorithm of the repository's objects, `sha1` or `sha256`.
    pub(super) fn object_format(&self) -> Result<String, Error> {
        match &self.place.clone {
            Some(clone) => Ok(clone.format.clone()),
            None => self.run_text(["rev-parse", "--show-object-format"]),
        }
    }

    pub(super) fn tree_of(&self, commit: &ObjectId) -> Result<ObjectId, Error> {
        let text = self.run_text([
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{commit}^{{tree}}"),
        ])?;
        Ok(ObjectId::parse(&text)?)
    }

    pub(super) fn parents(&self, commit: &ObjectId) -> Result<Vec<ObjectId>, Error> {
        // `rev-parse` prints an option it does not take, `--end-of-options` among them, as it
        // is, and an object ID never reads as an option.
        let output = self.run(["rev-parse", &format!("{commit}^@")])?;
        parse_oid_lines(&output.stdout)
    }

    pub(super) fn resolve_trees(&self, snapshots: &[&ObjectId]) -> HashMap<ObjectId, ObjectId> {
        if snapshots.is_empty() {
            return HashMap::new();
        }
        let mut input = String::with_capacity(snapshots.len() * 72);
        for snapshot in snapshots {
            input.push_str(snapshot.as_str());
            input.push_str("^{tree}\n");
        }
        let Ok(output) = self.run_with_input(
            &[
                "cat-file",
                "--batch-check=%(objecttype) %(objectname)",
                "--buffer",
            ],
            input.as_bytes(),
            &[0],
        ) else {
            return HashMap::new();
        };
        if !output.stderr.is_empty() {
            return HashMap::new();
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = stdout.lines().collect();
        if lines.len() != snapshots.len() {
            return HashMap::new();
        }
        let mut trees = HashMap::with_capacity(snapshots.len());
        for (&snapshot, line) in snapshots.iter().zip(lines) {
            if let Some(tree) = line
                .strip_prefix("tree ")
                .and_then(|resolved| ObjectId::parse(resolved).ok())
            {
                trees.insert(snapshot.clone(), tree);
            }
        }
        trees
    }

    pub(super) fn refs_under(&self, prefix: &str) -> Result<Vec<RefEntry>, Error> {
        let output = self.run(["for-each-ref", "--format=%(refname) %(objectname)", prefix])?;
        let text = String::from_utf8_lossy(&output.stdout);
        text.lines()
            .map(|line| {
                let (name, oid) = line
                    .rsplit_once(' ')
                    .ok_or_else(|| Error::UnexpectedOutput {
                        program: "git",
                        command: "for-each-ref".to_owned(),
                        detail: line.to_owned(),
                    })?;
                Ok(RefEntry {
                    name: name.to_owned(),
                    target: ObjectId::parse(oid)?,
                })
            })
            .collect()
    }

    pub(super) fn blob_size(&self, oid: &ObjectId) -> Result<u64, Error> {
        let text = self.run_text(["cat-file", "-s", oid.as_str()])?;
        text.parse().map_err(|_| Error::UnexpectedOutput {
            program: "git",
            command: "cat-file -s".to_owned(),
            detail: text,
        })
    }

    pub(super) fn fetch_url(&self, name: &str) -> Result<String, Error> {
        self.run_text(["ls-remote", "--get-url", "--", name])
    }

    pub(super) fn config_value(&self, key: &str) -> Result<Option<String>, Error> {
        match self.run_text(["config", "--get", key]) {
            Ok(value) => Ok(Some(value)),
            // `git config --get` fails for a key that is not set.
            Err(Error::CommandFailed { .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub(super) fn is_ancestor(&self, ancestor: &ObjectId, descendant: &str) -> Result<bool, Error> {
        match self.run(["merge-base", "--is-ancestor", ancestor.as_str(), descendant]) {
            Ok(_) => Ok(true),
            Err(Error::CommandFailed { .. }) => Ok(false),
            Err(err) => Err(err),
        }
    }

    pub(super) fn tree_file(
        &self,
        commit: &ObjectId,
        path: &str,
    ) -> Result<Option<ObjectId>, Error> {
        let output = self.run([
            "--literal-pathspecs",
            "ls-tree",
            "-z",
            "--full-tree",
            commit.as_str(),
            "--",
            path,
        ])?;
        // `<mode> <type> <object>\t<path>`, for the one entry at `path`, if any.
        let entry = output
            .stdout
            .split(|&byte| byte == 0)
            .next()
            .unwrap_or_default();
        let Some(tab) = entry.iter().position(|&byte| byte == b'\t') else {
            return Ok(None);
        };
        let (meta, named) = entry.split_at(tab);
        if named.get(1..) != Some(path.as_bytes()) {
            return Ok(None);
        }
        let meta = String::from_utf8_lossy(meta);
        match meta.split(' ').collect::<Vec<_>>().as_slice() {
            [_, "blob", oid] => Ok(Some(ObjectId::parse(oid)?)),
            _ => Ok(None),
        }
    }

    pub(super) fn list_tree(&self, commit: &ObjectId, sized: bool) -> Result<Vec<TreeBlob>, Error> {
        let mut args = vec!["ls-tree", "-r", "-z", "--full-tree"];
        if sized {
            args.push("-l");
        }
        args.push(commit.as_str());
        let output = self.run(args)?;
        let unexpected = |detail: &str| Error::UnexpectedOutput {
            program: "git",
            command: "ls-tree".to_owned(),
            detail: detail.to_owned(),
        };
        let mut files = Vec::new();
        for entry in output
            .stdout
            .split(|&byte| byte == 0)
            .filter(|entry| !entry.is_empty())
        {
            // `<mode> <type> <object>\t<path>`; only the path may be other than ASCII.
            let tab = entry
                .iter()
                .position(|&byte| byte == b'\t')
                .ok_or_else(|| unexpected(&String::from_utf8_lossy(entry)))?;
            let (meta, path) = entry.split_at(tab);
            let meta = std::str::from_utf8(meta).map_err(|err| unexpected(&err.to_string()))?;
            let path = path_text(path.get(1..).unwrap_or_default());
            // With `-l`, the size follows the object, padded with spaces.
            let mut fields = meta.split_whitespace();
            let (Some(_mode), Some(kind), Some(oid)) =
                (fields.next(), fields.next(), fields.next())
            else {
                return Err(unexpected(meta));
            };
            if kind != "blob" {
                continue;
            }
            let size = if sized {
                let size = fields.next().ok_or_else(|| unexpected(meta))?;
                size.parse().map_err(|_| unexpected(meta))?
            } else {
                0
            };
            files.push(TreeBlob {
                path,
                oid: ObjectId::parse(oid).map_err(|err| unexpected(&err.to_string()))?,
                size,
            });
        }
        Ok(files)
    }

    pub(super) fn diff_tree(
        &self,
        base: &ObjectId,
        head: &ObjectId,
        renames: DiffRenames,
    ) -> Result<Vec<RawChange>, Error> {
        let mut args = vec!["diff-tree", "-r", "-z", "--raw", "-M"];
        args.extend(renames.options());
        args.extend(["--no-abbrev", "--no-ext-diff", base.as_str(), head.as_str()]);
        let output = self.run(args)?;
        diff_tree::parse(&output.stdout)
    }

    pub(super) fn diff_tree_batch(
        &self,
        tree_pairs: &[(&ObjectId, &ObjectId)],
        renames: DiffRenames,
        max_stdout_bytes: usize,
    ) -> Option<Vec<Vec<RawChange>>> {
        if tree_pairs.is_empty() {
            return Some(Vec::new());
        }
        let mut args = vec!["diff-tree", "-r", "-z", "--raw", "-M"];
        args.extend(renames.options());
        args.extend(["--no-abbrev", "--no-ext-diff", "--stdin"]);
        let mut input = String::with_capacity(tree_pairs.len() * 130);
        for &(base_tree, head_tree) in tree_pairs {
            input.push_str(base_tree.as_str());
            input.push(' ');
            input.push_str(head_tree.as_str());
            input.push('\n');
        }
        let stdout = Self::run_command_with_input_bounded(
            self.command(),
            &args,
            input.as_bytes(),
            max_stdout_bytes,
            #[cfg(test)]
            self.child_counter(),
        )?;
        diff_tree::parse_tree_batch(&stdout, tree_pairs).ok()
    }

    pub(super) fn config_matching(&self, pattern: &str) -> Result<Vec<(String, String)>, Error> {
        // `git config --get-regexp` exits with 1 when nothing matches.
        let output = Self::run_command_with_paths(
            self.command(),
            &["config", "-z", "--get-regexp", pattern],
            [],
            &[0, 1],
        )?;
        // Records of `key NL value NUL`.
        Ok(output
            .stdout
            .split(|&byte| byte == 0)
            .filter_map(|record| std::str::from_utf8(record).ok()?.split_once('\n'))
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect())
    }

    pub(super) fn symbolic_ref(&self, name: &str) -> Result<Option<String>, Error> {
        // Exit status 1: it is not set, or no symbolic ref.
        let output = self.run_with_input(&["symbolic-ref", "--quiet", name], &[], &[0, 1])?;
        let target = String::from_utf8(output.stdout).map_err(|err| Error::UnexpectedOutput {
            program: "git",
            command: "symbolic-ref".to_owned(),
            detail: err.to_string(),
        })?;
        let target = target.trim_end();
        Ok((!target.is_empty()).then(|| target.to_owned()))
    }

    pub(super) fn upstream(&self, branch: &str) -> Result<Option<ObjectId>, Error> {
        // Git takes only a branch's short name there.
        self.object_at(&format!("{branch}@{{upstream}}"))
    }

    pub(super) fn advertised_refs(
        &self,
        remote: &str,
        refs: &[&str],
    ) -> Result<Vec<RefEntry>, Error> {
        let mut command = self.git();
        self.place.policy.prepare_remote(&mut command);
        let output = Self::run_command(
            command,
            ["ls-remote", "--refs", "--", remote]
                .into_iter()
                .chain(refs.iter().copied()),
        )?;
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .filter(|&(_, name)| refs.contains(&name))
            .map(|(target, name)| {
                Ok(RefEntry {
                    name: name.to_owned(),
                    target: ObjectId::parse(target)?,
                })
            })
            .collect()
    }
}

/// `oids` one per line, as git reads objects on its standard input.
pub(super) fn object_lines(oids: &[ObjectId]) -> String {
    let mut lines = String::with_capacity(oids.len() * 65);
    for oid in oids {
        lines.push_str(oid.as_str());
        lines.push('\n');
    }
    lines
}

fn parse_oid_lines(stdout: &[u8]) -> Result<Vec<ObjectId>, Error> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| ObjectId::parse(line.trim()).map_err(Error::from))
        .collect()
}
