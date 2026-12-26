//! What the environment and the configuration say about reaching a remote.

use git2::Repository;

use super::{failed, refused};
use crate::error::Error;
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
