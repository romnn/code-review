//! What cr writes into a private repository by name: refs, and the commits it makes itself.

use super::Cli;
use crate::error::Error;
use crate::git::operations::Identity;
use crate::ids::ObjectId;

impl Cli<'_> {
    pub(super) fn update_refs(&self, updates: &[(String, ObjectId)]) -> Result<(), Error> {
        if updates.is_empty() {
            return Ok(());
        }
        let mut input = Vec::new();
        for (name, oid) in updates {
            // `update SP <ref> NUL <new-oid> NUL <old-oid> NUL`, with no old value to verify.
            input.extend_from_slice(format!("update {name}\0{oid}\0\0").as_bytes());
        }
        self.ref_transaction(&input)
    }

    pub(super) fn delete_refs(&self, names: &[String]) -> Result<(), Error> {
        if names.is_empty() {
            return Ok(());
        }
        let mut input = Vec::new();
        for name in names {
            // `delete SP <ref> NUL <old-oid> NUL`, with no old value to verify.
            input.extend_from_slice(format!("delete {name}\0\0").as_bytes());
        }
        self.ref_transaction(&input)
    }

    /// Runs `git update-ref --stdin -z` on the NUL-separated commands of `input`.
    fn ref_transaction(&self, input: &[u8]) -> Result<(), Error> {
        let mut command = self.command();
        self.durable(&mut command);
        Cli::run_command_with_input(
            command,
            &["update-ref", "--no-deref", "--stdin", "-z"],
            input,
            &[0],
        )?;
        Ok(())
    }

    pub(super) fn write_empty_tree(&self) -> Result<ObjectId, Error> {
        let mut hash_object = self.command();
        self.durable(&mut hash_object);
        let tree = Self::run_command_with_input(
            hash_object,
            &["hash-object", "-w", "-t", "tree", "--stdin"],
            &[],
            &[0],
        )?;
        Ok(ObjectId::parse(
            String::from_utf8_lossy(&tree.stdout).trim(),
        )?)
    }

    pub(super) fn write_commit(
        &self,
        tree: &ObjectId,
        parent: Option<&ObjectId>,
        identity: &Identity,
        message: &str,
    ) -> Result<ObjectId, Error> {
        let mut commit_tree = self.command();
        self.durable(&mut commit_tree);
        let date = format!("@{} +0000", identity.unix_seconds);
        commit_tree.envs([
            ("GIT_AUTHOR_NAME", identity.name),
            ("GIT_AUTHOR_EMAIL", identity.email),
            ("GIT_AUTHOR_DATE", &date),
            ("GIT_COMMITTER_NAME", identity.name),
            ("GIT_COMMITTER_EMAIL", identity.email),
            ("GIT_COMMITTER_DATE", &date),
        ]);
        let mut args = vec![
            "-c",
            "commit.gpgSign=false",
            "commit-tree",
            tree.as_str(),
            "-m",
            message,
        ];
        if let Some(parent) = parent {
            args.extend(["-p", parent.as_str()]);
        }
        let commit = Self::run_command(commit_tree, args)?;
        Ok(ObjectId::parse(
            String::from_utf8_lossy(&commit.stdout).trim(),
        )?)
    }
}
