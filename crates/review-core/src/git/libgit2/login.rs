//! Logins from the credential helpers the configuration names.

use std::io::Write as _;
use std::process::{Command, Stdio};

use git2::{Config, Cred};

use crate::git::policy::CommandPolicy;

/// Asks the helpers for the login at `url`, of `user` if the URL or the configuration names one, in
/// the order git asks them, as the policy has commands run that reach a remote.
pub(super) fn ask(
    config: &Config,
    policy: &CommandPolicy,
    url: &str,
    user: Option<&str>,
) -> Result<Cred, git2::Error> {
    let settings = Settings::of(config, url, user)?;
    let (protocol, rest) = url.split_once("://").unwrap_or(("https", url));
    let host = rest.split('/').next().unwrap_or(rest);
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    let mut asked = indoc::formatdoc! {"
        protocol={protocol}
        host={host}
    "};
    if let Some(user) = &settings.user {
        for part in ["username=", user, "\n"] {
            asked.push_str(part);
        }
    }
    let (mut user, mut password) = (settings.user, None);
    for helper in &settings.helpers {
        let Some(said) = run(helper, policy, &asked) else {
            continue;
        };
        for (key, value) in said.lines().filter_map(|line| line.split_once('=')) {
            match key {
                "username" => user = Some(value.to_owned()),
                "password" => password = Some(value.to_owned()),
                _ => {}
            }
        }
        if let (Some(user), Some(password)) = (&user, &password) {
            return Cred::userpass_plaintext(user, password);
        }
    }
    Err(git2::Error::from_str("no credential helper knows a login"))
}

/// What the configuration has for logins at one URL.
struct Settings {
    helpers: Vec<String>,
    user: Option<String>,
}

impl Settings {
    /// Reads `credential.<setting>` and `credential.<url>.<setting>` for the part of a URL that
    /// `url` starts with.
    fn of(config: &Config, url: &str, user: Option<&str>) -> Result<Self, git2::Error> {
        let mut settings = Self {
            helpers: Vec::new(),
            user: user.map(str::to_owned),
        };
        let mut entries = config.entries(Some(r"^credential\."))?;
        while let Some(entry) = entries.next() {
            let entry = entry?;
            let (Ok(key), Ok(value)) = (entry.name(), entry.value()) else {
                continue;
            };
            let key = key.strip_prefix("credential.").unwrap_or(key);
            let (part, name) = key.rsplit_once('.').unwrap_or(("", key));
            let rest = url.strip_prefix(part.trim_end_matches('/'));
            if !part.is_empty()
                && !rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            {
                continue;
            }
            match name {
                // An empty one takes back those before it.
                "helper" if value.is_empty() => settings.helpers.clear(),
                "helper" => settings.helpers.push(value.to_owned()),
                "username" if user.is_none() => settings.user = Some(value.to_owned()),
                _ => {}
            }
        }
        Ok(settings)
    }
}

/// What `helper` answers to `asked`, or `None` when it fails.
fn run(helper: &str, policy: &CommandPolicy, asked: &str) -> Option<String> {
    let line = match helper.strip_prefix('!') {
        Some(line) => line.to_owned(),
        None if std::path::Path::new(helper).is_absolute() => helper.to_owned(),
        None => format!("git credential-{helper}"),
    };
    let mut command = Command::new("sh");
    command
        .args(["-c", &format!("{line} get")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    policy.apply_env(&mut command);
    policy.prepare_remote(&mut command);
    let mut child = command.spawn().ok()?;
    // One that reads nothing may have ended already, and still have answered.
    let told = child.stdin.take()?.write_all(asked.as_bytes());
    let output = child.wait_with_output().ok()?;
    if !output.status.success() {
        tracing::warn!(?told, status = %output.status, "a credential helper failed");
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre;

    use super::*;

    /// A URL has the helpers set for a part of it after those set for all, an empty one takes back
    /// those before it, and a helper gets the variables set for the repository's commands.
    #[cfg(unix)]
    #[test]
    fn helpers_are_those_set_for_the_url() -> eyre::Result<()> {
        let folder = tempfile::tempdir()?;
        let file = folder.path().join("config");
        std::fs::write(
            &file,
            indoc::indoc! {r#"
                [credential]
                    helper = store
                [credential "https://example.com"]
                    helper =
                    helper = "!f() { echo username=me; echo password=$SECRET; }; f"
                [credential "https://example.org"]
                    username = you
            "#},
        )?;
        let config = Config::open(&file)?;
        let at = |url: &str| Settings::of(&config, url, None);
        assert_eq!(at("https://example.net/a.git")?.helpers, ["store"]);
        assert_eq!(at("https://example.community/a.git")?.helpers, ["store"]);
        let other = at("https://example.org/a.git")?;
        assert_eq!(
            (other.helpers.len(), other.user.as_deref()),
            (1, Some("you"))
        );

        let helpers = at("https://example.com/a.git")?.helpers;
        let policy = CommandPolicy {
            env: vec![("SECRET".into(), "word".into())],
            no_prompts: true,
        };
        let said: Vec<_> = helpers
            .iter()
            .filter_map(|helper| run(helper, &policy, ""))
            .collect();
        let login = indoc::indoc! {"
            username=me
            password=word
        "};
        assert_eq!(said, [login]);
        Ok(())
    }
}
