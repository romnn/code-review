//! Shared setup of the unit tests.

use std::path::Path;

use indoc::indoc;
use review_core::Review;

/// Isolates the tests' git commands from the user's and the system's configuration, with the
/// workspace's `tests/gitconfig` in place of the user's, and pins the commit identity.
pub(crate) const GIT_ENV: [(&str, &str); 6] = [
    (
        "GIT_CONFIG_GLOBAL",
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/gitconfig"),
    ),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_AUTHOR_NAME", "Test"),
    ("GIT_AUTHOR_EMAIL", "test@example.com"),
    ("GIT_COMMITTER_NAME", "Test"),
    ("GIT_COMMITTER_EMAIL", "test@example.com"),
];

/// A review of `main..feature` in a new repository under `dir`: `main` holds `base`, and
/// `feature` changes it to `head`, each a list of paths and contents, a path renamed in `head`
/// under the same content as git sees it.
pub(crate) fn review_of<C: AsRef<[u8]>>(
    dir: &Path,
    base: &[(&str, C)],
    head: &[(&str, C)],
) -> Review {
    review_with_executables(dir, base, head, &[])
}

/// [`review_of`], the paths `executable` of `head` executable there.
pub(crate) fn review_with_executables<C: AsRef<[u8]>>(
    dir: &Path,
    base: &[(&str, C)],
    head: &[(&str, C)],
    executable: &[&str],
) -> Review {
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .envs(GIT_ENV)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    };
    let write = |files: &[(&str, C)]| {
        for (path, content) in files {
            let full = repo.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, content).unwrap();
        }
    };
    git(&["init", "--quiet", "--initial-branch=main"]);
    write(base);
    git(&["add", "--all"]);
    git(&["commit", "--quiet", "--allow-empty", "-m", "base"]);
    git(&["checkout", "--quiet", "-b", "feature"]);
    for entry in std::fs::read_dir(&repo).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name() != ".git" {
            let path = entry.path();
            if path.is_dir() {
                std::fs::remove_dir_all(path).unwrap();
            } else {
                std::fs::remove_file(path).unwrap();
            }
        }
    }
    write(head);
    git(&["add", "--all"]);
    for path in executable {
        git(&["update-index", "--chmod=+x", path]);
    }
    git(&["commit", "--quiet", "--allow-empty", "-m", "head"]);
    let review = Review::open(
        &dir.join("data"),
        review_core::Repo::discover(&repo).unwrap(),
        review_core::ReviewTarget::Range {
            base: "main".to_owned(),
            head: "feature".to_owned(),
        },
    )
    .unwrap();
    review.refresh().unwrap();
    review
}

/// A statement rewritten in place, whose lines the engine cuts into units that alternate
/// between edits and lines only re-indented, those proven formatting-only, all in one display
/// hunk.
pub(crate) const REWRITTEN_BEFORE: &str = indoc! {"
    pub async fn reserve(pool: &Pool, query: Query) -> Result<Option<Booking>, Status> {
        let mut session = open_session(pool).await?;
        select(query, free_seats(venue, today))
            .returning(seats::count)
            .fetch_one(&mut session)
            .await
            .optional()
            .map(|count| {
                count.map(|count| Booking {
                    guest_id,
                    show_id,
                    count,
                })
            })
            .map_err(status)
    }
"};

/// [`REWRITTEN_BEFORE`] after the rewrite.
pub(crate) const REWRITTEN_AFTER: &str = indoc! {"
    pub async fn reserve(pool: &Pool, query: Query) -> Result<Option<Booking>, Status> {
        let count =
            select(query, free_seats(venue, today))
                .returning(seats::count)
                .fetch_one(tx)
                .await
                .optional()?;
        Ok(count.map(|count| Booking {
            guest_id,
            show_id,
            count,
        }))
    }
"};
