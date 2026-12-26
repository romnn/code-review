//! Logins from the credential helpers the configuration names.

use std::io::Write as _;
use std::process::{Command, Stdio};

use git2::{Config, Cred};

use super::settings::prepare;
use crate::git::operations::Place;

/// Asks the helpers for the login at `url`, of `user` if the URL names one, in the order git asks
/// them, as git at `at` would run them.
pub(super) fn ask(
    config: &Config,
    at: &Place,
    url: &str,
    user: Option<&str>,
) -> Result<Cred, git2::Error> {
    let nobody = || git2::Error::from_str("no credential helper knows a login");
    let remote = Remote::of(url).ok_or_else(nobody)?;
    let settings = Settings::of(config, &remote)?;
    let mut login = Login {
        user: user.map(str::to_owned).or(settings.user),
        password: None,
    };
    for helper in &settings.helpers {
        let mut question = vec![("protocol", remote.protocol), ("host", remote.host)];
        if settings.with_path {
            question.push(("path", remote.path));
        }
        question.extend(login.user.as_deref().map(|user| ("username", user)));
        let question: String = question
            .into_iter()
            .flat_map(|(key, value)| [key, "=", value, "\n"])
            .collect();
        let answer = run(helper, at, &question).unwrap_or_default();
        let mut quit = false;
        for (key, value) in answer.lines().filter_map(|line| line.split_once('=')) {
            match key {
                "username" => login.user = Some(value.to_owned()),
                "password" => login.password = Some(value.to_owned()),
                "quit" => quit = Config::parse_bool(value).unwrap_or(false),
                _ => {}
            }
        }
        if let (Some(user), Some(password)) = (&login.user, &login.password) {
            return Cred::userpass_plaintext(user, password);
        }
        // The helper wants no other to be asked.
        if quit {
            return Err(nobody());
        }
    }
    Err(nobody())
}

/// What the helpers have answered so far.
struct Login {
    user: Option<String>,
    password: Option<String>,
}

/// The parts of a URL that a login is for.
struct Remote<'url> {
    protocol: &'url str,
    user: Option<&'url str>,
    host: &'url str,
    path: &'url str,
}

impl<'url> Remote<'url> {
    fn of(url: &'url str) -> Option<Self> {
        let (protocol, rest) = url.split_once("://")?;
        let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
        let (user, host) = match host.rsplit_once('@') {
            Some((user, host)) => (Some(user), host),
            None => (None, host),
        };
        let default_port = match protocol {
            "https" => ":443",
            "http" => ":80",
            _ => "",
        };
        let host = host.strip_suffix(default_port).unwrap_or(host);
        Some(Self {
            protocol,
            user,
            host,
            path: path.trim_matches('/'),
        })
    }

    /// Whether what is set for `other` holds here: its user and its folder only if it has one.
    fn is_in(&self, other: &Self) -> bool {
        let below = self.path.strip_prefix(other.path);
        self.protocol == other.protocol
            && self.host == other.host
            && (other.user.is_none() || other.user == self.user)
            && below.is_some_and(|rest| {
                other.path.is_empty() || rest.is_empty() || rest.starts_with('/')
            })
    }
}

/// What the configuration has for logins at one place.
#[derive(Default)]
struct Settings {
    helpers: Vec<String>,
    user: Option<String>,
    /// Whether the login is for one path of the host.
    with_path: bool,
}

impl Settings {
    /// Reads `credential.<setting>` and the `credential.<url>.<setting>` that hold for `remote`.
    fn of(config: &Config, remote: &Remote<'_>) -> Result<Self, git2::Error> {
        let mut settings = Self::default();
        let mut entries = config.entries(Some(r"^credential\."))?;
        while let Some(entry) = entries.next() {
            let entry = entry?;
            // A key alone stands for true.
            let value = if entry.has_value() {
                entry.value()
            } else {
                Ok("true")
            };
            let (Ok(key), Ok(value)) = (entry.name(), value) else {
                continue;
            };
            let key = key.strip_prefix("credential.").unwrap_or(key);
            let name = match key.rsplit_once('.') {
                Some((url, name)) if Remote::of(url).is_some_and(|url| remote.is_in(&url)) => name,
                Some(_) => continue,
                None => key,
            };
            match name {
                // An empty one takes back those before it.
                "helper" if value.is_empty() => settings.helpers.clear(),
                "helper" => settings.helpers.push(value.to_owned()),
                "username" => settings.user = Some(value.to_owned()),
                "usehttppath" => settings.with_path = Config::parse_bool(value)?,
                _ => {}
            }
        }
        Ok(settings)
    }
}

/// What `helper` answers to `question`, or `None` when it fails.
fn run(helper: &str, at: &Place, question: &str) -> Option<String> {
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
    prepare(&mut command, at);
    let mut child = command.spawn().ok()?;
    // One that reads nothing may have ended already, and still have answered.
    let told = child.stdin.take()?.write_all(question.as_bytes());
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
    use indoc::indoc;

    use super::*;

    /// A place has the helpers set for all, then those set for a part of its URL, whoever the user
    /// is; an empty one takes back those before it.
    #[test]
    fn a_place_has_the_helpers_set_for_it() -> eyre::Result<()> {
        let folder = tempfile::tempdir()?;
        let file = folder.path().join("config");
        std::fs::write(
            &file,
            indoc! {r#"
                [credential]
                    helper = store
                [credential "https://example.com"]
                    helper =
                    helper = one
                    useHttpPath
                [credential "https://example.com/team"]
                    helper = two
                [credential "https://you@example.org"]
                    username = you
            "#},
        )?;
        let config = Config::open(&file)?;
        for (url, helpers, user, with_path) in [
            ("https://example.net/a.git", vec!["store"], None, false),
            (
                "https://example.community/a.git",
                vec!["store"],
                None,
                false,
            ),
            ("http://example.com/a.git", vec!["store"], None, false),
            ("https://me@example.com/a.git", vec!["one"], None, true),
            ("https://example.com/teams/a.git", vec!["one"], None, true),
            (
                "https://example.com/team/a.git",
                vec!["one", "two"],
                None,
                true,
            ),
            ("https://example.com:443/a.git", vec!["one"], None, true),
            ("https://example.org/a.git", vec!["store"], None, false),
            (
                "https://you@example.org/a.git",
                vec!["store"],
                Some("you"),
                false,
            ),
        ] {
            let remote = Remote::of(url).ok_or_else(|| eyre::eyre!("{url} is no URL"))?;
            let settings = Settings::of(&config, &remote)?;
            assert_eq!(settings.helpers, helpers, "{url}");
            assert_eq!(settings.user.as_deref(), user, "{url}");
            assert_eq!(settings.with_path, with_path, "{url}");
        }
        Ok(())
    }

    /// Each helper gets what those before it answered, and the variables set for the repository's
    /// commands.
    #[cfg(unix)]
    #[test]
    fn a_helper_goes_on_from_the_answers_before_it() -> eyre::Result<()> {
        let folder = tempfile::tempdir()?;
        crate::testing::git(folder.path(), &["init", "-q"])?;
        let file = folder.path().join("settings");
        // A relative path starts in the checkout, wherever the engine runs.
        std::fs::write(
            &file,
            indoc! {r#"
                [credential]
                    useHttpPath = true
                    helper = "!f() { echo username=$WHO; }; f"
                    helper = "!f() { cat > ./asked; echo password=word; echo quit=1; }; f"
            "#},
        )?;
        let (_, mut place) = crate::git::libgit2::discover(folder.path())?;
        place.policy.env = vec![("WHO".into(), "me".into())];
        place.policy.no_prompts = true;
        let url = "https://example.com:8443/team/a.git/";
        ask(&Config::open(&file)?, &place, url, None)?;
        let question = indoc! {"
            protocol=https
            host=example.com:8443
            path=team/a.git
            username=me
        "};
        assert_eq!(
            std::fs::read_to_string(folder.path().join("asked"))?,
            question
        );
        Ok(())
    }
}
