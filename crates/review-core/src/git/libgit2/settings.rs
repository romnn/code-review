//! What the environment and the configuration say.

use std::path::{Path, PathBuf};
use std::process::Command;

use git2::Repository;

use super::objects::names_nothing;
use super::{failed, refused};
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

/// The value of the setting `key`, in lowercase, that git's commands at `place`, which `repo` is,
/// have: those of a private repository have the settings of the clone it serves.
pub(super) fn setting(
    place: &Place,
    repo: &Repository,
    key: &str,
) -> Result<Option<String>, Error> {
    if let Some(clone) = &place.clone {
        return Ok(clone.setting(key));
    }
    let what = "read the configuration";
    let config = repo.config().map_err(failed(what))?;
    match config.get_entry(key) {
        // A key alone stands for true.
        Ok(entry) if !entry.has_value() => Ok(Some("true".to_owned())),
        Ok(entry) => match entry.value() {
            Ok(value) => Ok(Some(value.to_owned())),
            Err(err) => Err(failed(what)(err)),
        },
        Err(err) if names_nothing(&err) => Ok(None),
        Err(err) => Err(failed(what)(err)),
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

/// The file with the user's own rules for every repository: the one that the setting `key` names, or
/// else `name` in the folder where git keeps the user's settings.
pub(super) fn users_file(
    place: &Place,
    repo: &Repository,
    key: &str,
    name: &str,
) -> Result<Option<PathBuf>, Error> {
    if let Some(file) = setting(place, repo, key)? {
        return match file.strip_prefix("~/") {
            Some(file) => Ok(std::env::home_dir().map(|home| home.join(file))),
            // Another user's home, git's own folder, and a file that need not be there.
            None if file.starts_with(['~', '%', ':']) => {
                let why = format!("libgit2 does not know the path {file} of `{key}`");
                Err(refused("read the configuration", why))
            }
            None => Ok(Some(directory(place).join(file))),
        };
    }
    let folder = std::env::var_os("XDG_CONFIG_HOME").filter(|folder| !folder.is_empty());
    let folder = folder.map(PathBuf::from);
    let folder = folder.or_else(|| Some(std::env::home_dir()?.join(".config")));
    Ok(folder.map(|folder| folder.join("git").join(name)))
}

/// Has `command`, a program that git would start to reach a remote, run as git would run it at
/// `place`.
pub(super) fn prepare(command: &mut Command, place: &Place) {
    command.current_dir(directory(place));
    place.policy.set_env(command, place.clone.is_some());
    place.policy.prepare_remote(command);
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
        let config = repo.config().map_err(failed(what))?;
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
