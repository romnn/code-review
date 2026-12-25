//! The commits of a range.

use super::Repo;
use crate::error::Error;
use crate::review::Commit;

/// The `git log --format` that [`parse_log`] reads: fields separated by `\x1f`, each commit ended
/// by `\x1e`.
const LOG_FORMAT: &str = "--format=%H%x1f%an%x1f%aI%x1f%s%x1f%b%x1e";

impl Repo {
    /// Lists the commits in `base..head`, or every commit of `head` without a base, newest
    /// first, at most 500.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails.
    pub fn commits(&self, base: Option<&str>, head: &str) -> Result<Vec<Commit>, Error> {
        let range = match base {
            Some(base) => format!("{base}..{head}"),
            None => head.to_owned(),
        };
        let output = self.run([
            "log",
            "--max-count=500",
            // The user's configuration may turn it on, and it prints above each commit.
            "--no-show-signature",
            LOG_FORMAT,
            &range,
            "--",
        ])?;
        Ok(parse_log(&String::from_utf8_lossy(&output.stdout)))
    }
}

/// Parses `git log` output written with [`LOG_FORMAT`].
fn parse_log(output: &str) -> Vec<Commit> {
    output
        .split('\u{1e}')
        .filter_map(|record| {
            let mut fields = record.trim_start_matches('\n').split('\u{1f}');
            let id = fields.next()?.trim();
            if id.is_empty() {
                return None;
            }
            Some(Commit {
                id: id.to_owned(),
                author: fields.next()?.to_owned(),
                date: fields.next()?.to_owned(),
                subject: fields.next()?.to_owned(),
                body: fields.next().unwrap_or_default().trim().to_owned(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::*;

    #[test]
    fn a_log_parses() {
        let log = indoc! {"
            abc\u{1f}Ana\u{1f}2026-01-01T00:00:00+00:00\u{1f}Fix it\u{1f}Because.
            \u{1e}
            def\u{1f}Bo\u{1f}2026-01-02T00:00:00+00:00\u{1f}Add\u{1f}\u{1e}
        "};
        let commits = parse_log(log);
        assert_eq!(commits.len(), 2);
        assert_eq!(
            (commits[0].subject.as_str(), commits[0].body.as_str()),
            ("Fix it", "Because.")
        );
        assert_eq!(commits[1].body, "");
    }
}
