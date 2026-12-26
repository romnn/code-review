//! Settings the environment holds, which git reads besides its configuration files and libgit2
//! does not.

use std::path::PathBuf;

use git2::{Config, ConfigLevel, Repository};

use super::{failed, refused};
use crate::error::Error;
use crate::git::policy::CommandPolicy;

/// Variables that have git read other configuration files than it would, which libgit2 cannot.
const OTHER_FILES: [&str; 3] = [
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_NOSYSTEM",
    "GIT_CONFIG_SYSTEM",
];

/// Adds the settings of `GIT_CONFIG_COUNT` and its companions to what `repo` reads.
///
/// # Errors
///
/// Returns an error when a variable names other configuration files.
pub(super) fn from_environment(repo: &Repository, policy: &CommandPolicy) -> Result<(), Error> {
    let what = "read the configuration";
    let text = |name: &str| variable(policy, name);
    if let Some(name) = OTHER_FILES.iter().find(|name| text(name).is_some()) {
        return Err(refused(what, format!("libgit2 does not know `{name}`")));
    }
    let count = text("GIT_CONFIG_COUNT").and_then(|count| count.parse::<usize>().ok());
    let Some(count) = count.filter(|&count| count > 0) else {
        return Ok(());
    };
    // libgit2 reads settings from files only, so they go through one that is gone right after.
    let file = SettingsFile::new()?;
    let mut settings = Config::open(&file.path).map_err(failed(what))?;
    for index in 0..count {
        let (Some(key), Some(value)) = (
            text(&format!("GIT_CONFIG_KEY_{index}")),
            text(&format!("GIT_CONFIG_VALUE_{index}")),
        ) else {
            return Err(refused(what, format!("GIT_CONFIG_KEY_{index} is missing")));
        };
        settings
            .set_multivar(&key, "^$", &value)
            .map_err(failed(what))?;
    }
    let mut config = repo.config().map_err(failed(what))?;
    config
        .add_file(&file.path, ConfigLevel::App, true)
        .map_err(failed(what))?;
    let config = config.snapshot().map_err(failed(what))?;
    repo.set_config(&config).map_err(failed(what))
}

/// The variable `name` as a command run for the repository would have it.
pub(super) fn variable(policy: &CommandPolicy, name: &str) -> Option<String> {
    let set = policy.env.iter().rev().find(|(key, _)| key == name);
    let value = set.map(|(_, value)| value.clone());
    let value = value.or_else(|| std::env::var_os(name))?;
    Some(value.to_string_lossy().into_owned())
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

/// A temporary configuration file, removed when dropped.
struct SettingsFile {
    path: PathBuf,
}

impl SettingsFile {
    fn new() -> Result<Self, Error> {
        let name = format!("cr-settings-{}", crate::random::hex(12));
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, "").map_err(|err| Error::io("write", &path, err))?;
        Ok(Self { path })
    }
}

impl Drop for SettingsFile {
    fn drop(&mut self) {
        // A file left behind only takes space.
        if let Err(err) = std::fs::remove_file(&self.path) {
            tracing::warn!(path = %self.path.display(), %err, "could not remove settings");
        }
    }
}
