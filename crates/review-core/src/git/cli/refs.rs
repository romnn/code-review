//! What cr writes into a private repository by name: refs, and the commits it makes itself.

use super::Cli;
use crate::error::Error;
use crate::ids::ObjectId;

/// Who a commit is by, and when it was made, in UTC.
pub(in crate::git) struct Identity {
    pub name: &'static str,
    pub email: &'static str,
    pub unix_seconds: i64,
}

impl Cli {
    /// Points every ref of `updates`, each named once, at its object, creating or overwriting
    /// it, in one transaction: all of them move or none does.
    ///
    /// # Errors
    ///
    /// Returns an error when git refuses the transaction, as for an object that is not here.
    pub(in crate::git) fn update_refs(&self, updates: &[(String, ObjectId)]) -> Result<(), Error> {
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

    /// Deletes every ref of `names` that exists, in one transaction.
    ///
    /// # Errors
    ///
    /// Returns an error when git refuses the transaction.
    pub(in crate::git) fn delete_refs(&self, names: &[String]) -> Result<(), Error> {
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

    /// Writes the empty tree and returns it.
    pub(in crate::git) fn write_empty_tree(&self) -> Result<ObjectId, Error> {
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

    /// Writes a commit of `tree` by `identity`, whose parent is `parent` when there is one, and
    /// returns it.
    pub(in crate::git) fn write_commit(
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
