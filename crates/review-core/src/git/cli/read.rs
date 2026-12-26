//! What git says of a repository: its refs, history, trees and configuration.
//!
//! A question [`Repo`] asks under the same name is documented there.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::Cli;
use crate::error::Error;
#[cfg(doc)]
use crate::git::Repo;
use crate::git::{DiffRenames, RawChange, RefEntry, TreeBlob, diff_tree, path_text};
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

impl Cli {
    pub(in crate::git) fn current_common_dir(&self) -> Result<PathBuf, Error> {
        self.run_text(["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .map(PathBuf::from)
    }

    pub(in crate::git) fn prefix(&self, directory: &Path) -> Result<Option<String>, Error> {
        let mut probe = self.clone();
        probe.paths.work_tree = Some(directory.to_path_buf());
        let args = [
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
            "--show-prefix",
        ];
        match probe.run_text(args) {
            Ok(text) => {
                let (common_dir, prefix) = text.split_once('\n').unwrap_or((&text, ""));
                let ours = Path::new(common_dir) == self.paths.common_dir;
                Ok(ours.then(|| prefix.to_owned()))
            }
            // No repository is there.
            Err(Error::CommandFailed { .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub(in crate::git) fn commit_at(&self, rev: &str) -> Result<Option<ObjectId>, Error> {
        self.object_at(&format!("{rev}^{{commit}}"))
    }

    pub(in crate::git) fn object_at(&self, rev: &str) -> Result<Option<ObjectId>, Error> {
        match self.run(["rev-parse", "--verify", "--quiet", "--end-of-options", rev]) {
            Ok(output) => Ok(parse_oid_lines(&output.stdout)?.into_iter().next()),
            Err(Error::CommandFailed { .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Returns every merge base of `target` and `head`, best first, or none.
    pub(in crate::git) fn merge_bases(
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

    pub(in crate::git) fn is_shallow(&self) -> Result<bool, Error> {
        Ok(self.run_text(["rev-parse", "--is-shallow-repository"])? == "true")
    }

    #[tracing::instrument(name = "git_missing", skip_all, fields(oids = oids.len()))]
    pub(in crate::git) fn missing(&self, oids: &[ObjectId]) -> Result<Vec<ObjectId>, Error> {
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
    pub(in crate::git) fn closure(&self, roots: &[ObjectId]) -> Result<Vec<ObjectId>, Error> {
        if roots.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(missing) = self.missing(roots)?.into_iter().next() {
            return Err(Error::MissingObject(missing));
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
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| {
                let first = line.split(' ').next().unwrap_or_default();
                match first.strip_prefix('?') {
                    Some(missing) => Err(Error::MissingObject(ObjectId::parse(missing)?)),
                    None => Ok(ObjectId::parse(first)?),
                }
            })
            .collect()
    }

    /// Returns the hash algorithm of the repository's objects, `sha1` or `sha256`.
    pub(in crate::git) fn object_format(&self) -> Result<String, Error> {
        match &self.clone {
            Some(clone) => Ok(clone.format.clone()),
            None => self.run_text(["rev-parse", "--show-object-format"]),
        }
    }

    pub(in crate::git) fn tree_of(&self, commit: &ObjectId) -> Result<ObjectId, Error> {
        let text = self.run_text([
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{commit}^{{tree}}"),
        ])?;
        Ok(ObjectId::parse(&text)?)
    }

    pub(in crate::git) fn parents(&self, commit: &ObjectId) -> Result<Vec<ObjectId>, Error> {
        // `rev-parse` prints an option it does not take, `--end-of-options` among them, as it
        // is, and an object ID never reads as an option.
        let output = self.run(["rev-parse", &format!("{commit}^@")])?;
        parse_oid_lines(&output.stdout)
    }

    pub(in crate::git) fn resolve_trees(
        &self,
        snapshots: &[&ObjectId],
    ) -> HashMap<ObjectId, ObjectId> {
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

    pub(in crate::git) fn refs_under(&self, prefix: &str) -> Result<Vec<RefEntry>, Error> {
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

    pub(in crate::git) fn blob_size(&self, oid: &ObjectId) -> Result<u64, Error> {
        let text = self.run_text(["cat-file", "-s", oid.as_str()])?;
        text.parse().map_err(|_| Error::UnexpectedOutput {
            program: "git",
            command: "cat-file -s".to_owned(),
            detail: text,
        })
    }

    pub(in crate::git) fn fetch_url(&self, name: &str) -> Result<String, Error> {
        self.run_text(["ls-remote", "--get-url", "--", name])
    }

    pub(in crate::git) fn config_value(&self, key: &str) -> Result<Option<String>, Error> {
        match self.run_text(["config", "--get", key]) {
            Ok(value) => Ok(Some(value)),
            // `git config --get` fails for a key that is not set.
            Err(Error::CommandFailed { .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub(in crate::git) fn current_branch(&self) -> Result<Option<String>, Error> {
        let name = self.run_text(["branch", "--show-current"])?;
        Ok((!name.is_empty()).then_some(name))
    }

    pub(in crate::git) fn is_ancestor(
        &self,
        ancestor: &ObjectId,
        descendant: &str,
    ) -> Result<bool, Error> {
        match self.run(["merge-base", "--is-ancestor", ancestor.as_str(), descendant]) {
            Ok(_) => Ok(true),
            Err(Error::CommandFailed { .. }) => Ok(false),
            Err(err) => Err(err),
        }
    }

    pub(in crate::git) fn tree_file(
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

    pub(in crate::git) fn list_tree(
        &self,
        commit: &ObjectId,
        sized: bool,
    ) -> Result<Vec<TreeBlob>, Error> {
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

    /// Lists the changed entries between two commits, finding renames as `renames` says.
    pub(in crate::git) fn diff_tree(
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

    /// Compares many pairs of trees with one `git diff-tree --stdin`; see
    /// [`Repo::try_diff_tree_batch`].
    pub(in crate::git) fn diff_tree_batch(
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

    /// Returns the keys that match the regular expression `pattern`, the section and the
    /// variable in lowercase, each with its value, in the order git reads them.
    pub(in crate::git) fn config_matching(
        &self,
        pattern: &str,
    ) -> Result<Vec<(String, String)>, Error> {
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

    /// Returns the ref the symbolic ref `name` points to, or `None` when it is not set or no
    /// symbolic ref.
    pub(in crate::git) fn symbolic_ref(&self, name: &str) -> Result<Option<String>, Error> {
        match self.run_text(["symbolic-ref", "--quiet", name]) {
            Ok(target) => Ok(Some(target)),
            Err(Error::CommandFailed { .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Returns the commit of the branch `branch` follows, or `None` when it follows none.
    pub(in crate::git) fn upstream(&self, branch: &str) -> Result<Option<ObjectId>, Error> {
        self.object_at(&format!("refs/heads/{branch}@{{upstream}}"))
    }

    pub(in crate::git) fn advertised_refs(
        &self,
        remote: &str,
        refs: &[&str],
    ) -> Result<Vec<RefEntry>, Error> {
        let mut command = self.git();
        self.policy.prepare_remote(&mut command);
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
pub(in crate::git) fn object_lines(oids: &[ObjectId]) -> String {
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
