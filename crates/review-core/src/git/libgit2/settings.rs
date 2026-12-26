//! What the environment and the configuration say.

use std::path::{Path, PathBuf};

use git2::Repository;

use super::{Libgit2, failed, refused};
use crate::error::Error;
use crate::git::operations::Place;
use crate::git::policy::CommandPolicy;

/// Variables that have git read other settings than those of its usual files, which libgit2
/// reads.
const OTHER_SETTINGS: [&str; 5] = [
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_NOSYSTEM",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_SYSTEM",
];

/// Refuses variables by which git would read other settings than libgit2 does.
pub(super) fn refuse_other_settings(policy: &CommandPolicy) -> Result<(), Error> {
    let mut set = OTHER_SETTINGS.iter();
    match set.find(|name| variable(policy, name).is_some()) {
        Some(name) => Err(refused(
            "read the configuration",
            format!("libgit2 does not know `{name}`"),
        )),
        None => Ok(()),
    }
}

/// The variable `name` as a command run for the repository would have it.
pub(super) fn variable(policy: &CommandPolicy, name: &str) -> Option<String> {
    let set = policy.env.iter().rev().find(|(key, _)| key == name);
    let value = set.map(|(_, value)| value.clone());
    let value = value.or_else(|| std::env::var_os(name))?;
    Some(value.to_string_lossy().into_owned())
}

/// The value of the setting `key`, in lowercase, that git's commands at `place` have: those of a
/// private repository have the settings of the clone it serves.
pub(super) fn setting(place: &Place, key: &str) -> Result<Option<String>, Error> {
    match &place.clone {
        Some(clone) => Ok(clone.setting(key)),
        None => Libgit2::config_value_at(place, key),
    }
}

/// The directory that git's commands at `place` run in, where a relative path in a setting starts.
pub(super) fn directory(place: &Place) -> &Path {
    match &place.clone {
        Some(clone) => &clone.dir,
        None => place
            .paths
            .work_tree
            .as_ref()
            .unwrap_or(&place.paths.git_dir),
    }
}

/// The user's own file `name` of rules for every repository, unless a setting names another.
pub(super) fn users_file(name: &str) -> Option<PathBuf> {
    let folder = std::env::var_os("XDG_CONFIG_HOME").filter(|folder| !folder.is_empty());
    let folder = folder.map(PathBuf::from);
    let folder = folder.or_else(|| Some(std::env::home_dir()?.join(".config")))?;
    Some(folder.join("git").join(name))
}

/// Refuses the transport `scheme`, such as `https`, where the user does not allow it, which
/// libgit2 does not ask.
pub(super) fn allow_transport(
    repo: &Repository,
    policy: &CommandPolicy,
    scheme: &str,
) -> Result<(), Error> {
    let what = "reach a remote";
    let allowed = if let Some(allowed) = variable(policy, "GIT_ALLOW_PROTOCOL") {
        allowed.split(':').any(|allowed| allowed == scheme)
    } else {
        let mut config = repo.config().map_err(failed(what))?;
        let config = config.snapshot().map_err(failed(what))?;
        let set = config
            .get_string(&format!("protocol.{scheme}.allow"))
            .or_else(|_| config.get_string("protocol.allow"));
        !set.is_ok_and(|set| set == "never")
    };
    if allowed {
        Ok(())
    } else {
        Err(refused(
            what,
            format!("the transport `{scheme}` is not allowed"),
        ))
    }
}
