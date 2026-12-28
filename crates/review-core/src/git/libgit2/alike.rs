//! That libgit2 answers as the installed git does, question by question.

use std::cell::RefCell;
use std::collections::BTreeMap;
#[cfg(unix)]
use std::collections::BTreeSet;
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use color_eyre::eyre::{self, OptionExt as _};
use indoc::{formatdoc, indoc};
use strum::IntoEnumIterator as _;

use crate::error::Error;
#[cfg(unix)]
use crate::git::operations::CapturedTree;
use crate::git::operations::{Git, Objects, Place};
use crate::git::{DiffRenames, PrivateRepo, Repo, cli};
use crate::ids::ObjectId;
use crate::testing::git;

/// One repository, for each of the two.
struct Both {
    git: (Arc<dyn Git>, Place),
    libgit2: (Arc<dyn Git>, Place),
    /// The questions they answered differently, with both answers.
    differences: RefCell<Vec<String>>,
}

impl Both {
    /// Has `ask` ask both about the repository at `path`.
    fn asked(path: &Path, ask: impl FnOnce(&Self) -> eyre::Result<()>) -> eyre::Result<()> {
        let both = Self {
            git: cli::discover(path)?,
            libgit2: super::discover(path)?,
            differences: RefCell::default(),
        };
        ask(&both)?;
        let differences = both.differences.take();
        assert!(differences.is_empty(), "{}", differences.join("\n"));
        Ok(())
    }

    /// Asks both the same and compares their answers; an error only has to be one for both.
    fn alike<T: Debug>(&self, question: &str, ask: impl Fn(&dyn Git, &Place) -> Result<T, Error>) {
        let git = ask(&*self.git.0, &self.git.1);
        let libgit2 = ask(&*self.libgit2.0, &self.libgit2.1);
        let (one, other) = (format!("{git:?}"), format!("{libgit2:?}"));
        if one != other && (git.is_ok() || libgit2.is_ok()) {
            let difference = formatdoc! {"
                {question}
                  git:     {one}
                  libgit2: {other}
            "};
            self.differences.borrow_mut().push(difference);
        }
    }
}

fn id(path: &Path, rev: &str) -> eyre::Result<ObjectId> {
    Ok(ObjectId::parse(&git(path, &["rev-parse", rev])?)?)
}

/// The ID of no object.
fn unknown() -> eyre::Result<ObjectId> {
    Ok(ObjectId::parse(&"2".repeat(40))?)
}

/// A repository with merges, tags, branches that follow others, refs that lead nowhere, renames,
/// changes of kind, a submodule, attributes in several folders and names in need of quoting.
fn awkward(path: &Path) -> eyre::Result<()> {
    let run = |args: &[&str]| git(path, args);
    let write = |name: &str, text: &str| -> eyre::Result<()> {
        let file = path.join(name);
        std::fs::create_dir_all(file.parent().unwrap_or(path))?;
        Ok(std::fs::write(file, text)?)
    };
    let code = |name: &str| -> String {
        let functions = (0..12).map(|index| format!("fn {name}_{index}() {{ call({index}); }}\n"));
        functions.collect()
    };
    run(&["init", "-q", "-b", "main"])?;
    write("src/one.rs", &code("one"))?;
    write("src/two.rs", &code("two"))?;
    write("src/deep/three.rs", &code("three"))?;
    write("kind", "a file\n")?;
    write("empty", "")?;
    write(
        "naïve name.txt",
        indoc! {"
            Straße
            STRASSE
            strasse
        "},
    )?;
    write("binary", "a\0needle\n")?;
    write("no newline", &["needle\r\n", "needle at the end"].concat())?;
    write(
        ".gitattributes",
        indoc! {"
            [attr]made linguist-generated -diff
            *.lock made
            *.rs diff=rust
            src/** linguist-generated=false
        "},
    )?;
    write("src/deep/.gitattributes", "*.rs !diff linguist-generated\n")?;
    write("sparse/.gitignore", "!kept.log\n")?;
    write("linked/.gitignore", "*.dat\n")?;
    write("Cargo.lock", "needle\n")?;
    run(&["add", "-A"])?;
    run(&[
        "commit",
        "-q",
        "--date",
        "2026-01-02T03:04:05-0330",
        "-m",
        indoc! {"
            first
            line

            body

            more
        "},
    ])?;
    run(&["tag", "-a", "-m", "a tag", "v1"])?;
    run(&["branch", "side"])?;

    write("src/moved.rs", &code("one").replace("call(3)", "other(3)"))?;
    std::fs::remove_file(path.join("src/one.rs"))?;
    std::fs::rename(path.join("src/two.rs"), path.join("same.rs"))?;
    std::fs::remove_file(path.join("kind"))?;
    write("kind/inside", "now a folder\n")?;
    let submodule = "160000,1111111111111111111111111111111111111111,module";
    run(&["add", "-A"])?;
    run(&["update-index", "--add", "--cacheinfo", submodule])?;
    run(&["update-index", "--chmod=+x", "empty"])?;
    run(&[
        "commit",
        "-q",
        "--date",
        "2026-07-08T09:10:11+0200",
        "-m",
        "  second  ",
    ])?;
    run(&["checkout", "-q", "--force", "side"])?;
    write("side.txt", "side\n")?;
    run(&["add", "-A"])?;
    run(&["commit", "-q", "-m", "on the side"])?;
    run(&["checkout", "-q", "--force", "main"])?;
    run(&["merge", "-q", "--no-ff", "-m", "merged", "side"])?;

    run(&["remote", "add", "origin", "https://example.com/first.git"])?;
    run(&[
        "config",
        "--add",
        "remote.origin.url",
        "https://example.com/second.git",
    ])?;
    run(&[
        "config",
        "remote.backup.pushurl",
        "https://example.com/backup.git",
    ])?;
    run(&["config", "url.https://example.org/.insteadOf", "short:"])?;
    run(&["config", "remote.short.url", "short:owner/repo"])?;
    run(&["config", "test.Case.Key", r#"a "quoted"; value"#])?;
    run(&["config", "test.empty", ""])?;
    run(&["config", "--add", "test.many", "1"])?;
    run(&["config", "--add", "test.many", "2"])?;
    run(&["update-ref", "refs/remotes/origin/main", "side"])?;
    run(&[
        "symbolic-ref",
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/gone",
    ])?;
    run(&["symbolic-ref", "refs/heads/other-name", "refs/heads/side"])?;
    run(&["config", "branch.main.remote", "origin"])?;
    run(&["config", "branch.main.merge", "refs/heads/main"])?;
    run(&["config", "branch.side.remote", "origin"])?;
    run(&["config", "branch.side.merge", "refs/heads/gone"])?;
    Ok(())
}

/// An [`awkward`] repository in `folder` without a checkout, as the archive of a review is.
fn bare(folder: &Path) -> eyre::Result<PathBuf> {
    let checkout = folder.join("checkout");
    std::fs::create_dir(&checkout)?;
    awkward(&checkout)?;
    git(folder, &["clone", "-q", "--bare", "checkout", "bare"])?;
    Ok(folder.join("bare"))
}

/// Where a repository is and how it is set up.
#[test]
fn places_and_settings() -> eyre::Result<()> {
    let folder = tempfile::tempdir()?;
    let path = folder.path();
    awkward(path)?;
    Both::asked(path, |both| {
        both.alike("paths", |_, place| {
            let paths = &place.paths;
            Ok((
                paths.work_tree.clone(),
                paths.git_dir.clone(),
                paths.common_dir.clone(),
            ))
        });
        both.alike("common dir", |git, place| git.current_common_dir(place));
        both.alike("object format", |git, place| git.object_format(place));
        both.alike("shallow", |git, place| git.is_shallow(place));
        both.alike("advertised", |git, place| {
            git.advertised_refs(place, ".", &["refs/heads/side", "refs/none"])
        });
        for below in ["", "src", "src/deep", "..", "missing"] {
            both.alike(below, |git, place| git.prefix(place, &path.join(below)));
        }
        // The first settings are the user's own.
        both.alike("settings", |git, place| {
            let mut set = git.shared_config(place)?;
            set.retain(|entry| entry.key.starts_with(b"test."));
            Ok(set)
        });
        for key in [
            "test.Case.key",
            "test.case.key",
            "test.many",
            "test.empty",
            "test.none",
        ] {
            both.alike(key, |git, place| git.config_value(place, key));
        }
        for pattern in [r"^remote\..*\.url$", r"^branch\.", "^test"] {
            both.alike(pattern, |git, place| git.config_matching(place, pattern));
        }
        for remote in ["origin", "short", "short:a/b", "git@example.com:a/b.git"] {
            both.alike(remote, |git, place| git.fetch_url(place, remote));
        }
        Ok(())
    })
}

/// What names stand for, and the commits they lead to, with a file for each ref and with all of
/// them in tables.
#[test]
fn names_and_history() -> eyre::Result<()> {
    let folder = tempfile::tempdir()?;
    let path = folder.path();
    awkward(path)?;
    names_alike(path)?;
    git(path, &["refs", "migrate", "--ref-format=reftable"])?;
    names_alike(path)
}

/// Asks both what names in the repository at `path`, one that [`awkward`] made, stand for.
fn names_alike(path: &Path) -> eyre::Result<()> {
    let (head, first, side) = (
        id(path, "HEAD")?,
        id(path, "v1^{commit}")?,
        id(path, "side")?,
    );
    let (second, unknown) = (id(path, "HEAD~1")?, unknown()?);
    Both::asked(path, |both| {
        for rev in [
            "HEAD",
            "@",
            "HEAD~1",
            "main^2",
            "side",
            "v1",
            "origin/main",
            "refs/heads/side",
            "other-name",
            "v1^{}",
            head.as_str(),
            "origin/HEAD",
            "origin",
            "none",
            "HEAD~99",
            "HEAD@{1}",
            "HEAD@{1}~1",
            "@{1}",
            "main@{1}",
            "main@{99}",
            "@{-1}",
            "main@{u}",
            "main@{upstream}@{0}",
            "v1@{1}",
            "none@{1}",
            "zzz..",
            "",
        ] {
            both.alike(&format!("commit {rev}"), |git, place| {
                git.commit_at(place, rev)
            });
            both.alike(&format!("object {rev}"), |git, place| {
                git.object_at(place, rev)
            });
            both.alike(rev, |git, place| git.is_ancestor(place, &first, rev));
        }
        for tree in ["v1^{tree}", "HEAD:src", "HEAD:empty"] {
            both.alike(tree, |git, place| git.commit_at(place, tree));
            both.alike(tree, |git, place| git.object_at(place, tree));
        }
        for rev in ["HEAD", "HEAD~1", "side", "v1", "none"] {
            both.alike(rev, |git, place| git.commits(place, None, rev, 10));
            both.alike(rev, |git, place| git.commits(place, None, rev, 2));
            both.alike(rev, |git, place| git.commits(place, Some("side"), rev, 10));
        }
        for name in [
            "HEAD",
            "refs/remotes/origin/HEAD",
            "refs/heads/other-name",
            "refs/heads/main",
            "refs/none",
        ] {
            both.alike(name, |git, place| git.symbolic_ref(place, name));
        }
        for branch in ["main", "side", "none"] {
            both.alike(branch, |git, place| git.upstream(place, branch));
        }
        for prefix in [
            "refs/",
            "refs/heads",
            "refs/heads/",
            "refs/heads/ma",
            "refs/remotes/origin",
            "refs/tags",
            "none",
        ] {
            both.alike(prefix, |git, place| git.refs_under(place, prefix));
        }
        for (one, other) in [
            (&head, &first),
            (&second, &side),
            (&head, &unknown),
            (&side, &side),
        ] {
            both.alike("merge bases", |git, place| {
                git.merge_bases(place, one, other)
            });
            both.alike("ancestor", |git, place| {
                git.is_ancestor(place, one, other.as_str())
            });
            both.alike("ancestor", |git, place| {
                git.is_ancestor(place, other, one.as_str())
            });
        }
        Ok(())
    })
}

/// What objects hold, and how trees differ.
#[test]
fn objects_and_changes() -> eyre::Result<()> {
    let folder = tempfile::tempdir()?;
    let path = &bare(folder.path())?;
    let (head, first) = (id(path, "HEAD")?, id(path, "v1^{commit}")?);
    let (tag, blob, tree) = (
        id(path, "v1")?,
        id(path, "HEAD:Cargo.lock")?,
        id(path, "HEAD^{tree}")?,
    );
    let (first_tree, side_tree, unknown) =
        (id(path, "v1^{tree}")?, id(path, "side^{tree}")?, unknown()?);
    Both::asked(path, |both| {
        for object in [&head, &first, &tag, &blob, &tree, &unknown] {
            both.alike(&format!("parents {object}"), |git, place| {
                git.parents(place, object)
            });
            both.alike(&format!("size {object}"), |git, place| {
                git.blob_size(place, object)
            });
            both.alike(&format!("tree {object}"), |git, place| {
                git.tree_of(place, object)
            });
            both.alike(&format!("missing {object}"), |git, place| {
                git.missing(place, &[object.clone(), unknown.clone()])
            });
            for sized in [false, true] {
                both.alike(&format!("list {object}"), |git, place| {
                    git.list_tree(place, object, sized)
                });
            }
            for file in [
                "src/moved.rs",
                "src",
                "module",
                "kind/inside",
                "none",
                "src/none",
                "naïve name.txt",
                "empty/x",
            ] {
                both.alike(file, |git, place| git.tree_file(place, object, file));
            }
        }
        both.alike("trees", |git, place| {
            let trees = git.resolve_trees(place, &[&head, &tree, &unknown]);
            let mut trees: Vec<_> = trees.into_iter().collect();
            trees.sort_by(|(one, _), (other, _)| one.as_str().cmp(other.as_str()));
            Ok(trees)
        });
        for renames in DiffRenames::iter() {
            for (base, head) in [
                (&first, &head),
                (&head, &first),
                (&head, &head),
                (&first, &unknown),
            ] {
                both.alike("changes", |git, place| {
                    git.diff_tree(place, base, head, renames)
                });
            }
            both.alike("changes of several", |git, place| {
                let pairs = [(&first_tree, &tree), (&side_tree, &tree)];
                Ok(git.diff_tree_batch(place, &pairs, renames, 1 << 20))
            });
        }
        Ok(())
    })
}

/// The attributes the files of a commit have, and what is found in them.
#[test]
fn attributes_and_search() -> eyre::Result<()> {
    let folder = tempfile::tempdir()?;
    let path = bare(folder.path())?;
    let (head, first) = (id(&path, "HEAD")?, id(&path, "v1^{commit}")?);
    Both::asked(&path, |both| {
        let paths = [
            "src/moved.rs",
            "src/deep/three.rs",
            "Cargo.lock",
            "same.rs",
            "none.rs",
        ];
        let names = ["linguist-generated", "diff", "made", "filter"];
        for commit in [&first, &head] {
            both.alike("few attributes", |git, place| {
                let found = git.attributes_bounded(place, commit, &paths, &names, 10);
                Ok(found.is_none())
            });
            both.alike("attributes", |git, place| {
                let found = git.attributes(place, commit, &paths, &names)?.into_iter();
                let mut found: Vec<_> = found
                    .map(|found| (found.path, found.name, found.value))
                    .collect();
                found.sort_by(|one, other| (&one.0, &one.1).cmp(&(&other.0, &other.1)));
                Ok(found)
            });
            for (needle, ignore_case) in [
                ("needle", false),
                ("CALL(", true),
                ("strasse", true),
                ("none", false),
                ("Straße", false),
            ] {
                for limit in [2, 100] {
                    both.alike(needle, |git, place| {
                        git.grep(
                            place,
                            commit,
                            needle,
                            ignore_case,
                            limit,
                            &AtomicBool::new(false),
                        )
                    });
                }
            }
        }
        Ok(())
    })
}

/// The repository at `path` for each of the two, with its name.
fn sources(path: &Path) -> eyre::Result<[(&'static str, Repo); 2]> {
    let source = |(git, place): (Arc<dyn Git>, Place)| Repo {
        git,
        place: Arc::new(place),
        lease: None,
    };
    Ok([
        ("git", source(cli::discover(path)?)),
        ("libgit2", source(super::discover(path)?)),
    ])
}

/// Files of the [`edited`] checkout that no index tracks.
#[cfg(unix)]
const UNTRACKED: [&str; 21] = [
    "a.log",
    "new.rs",
    "new.{rs,go}",
    "build/out",
    "src/build/out",
    "deep/a.log",
    "deep/x/y/none",
    "deep/none",
    "deep/any",
    "x/any/inside",
    "Upper",
    "trailing ",
    "#hash",
    "#comment",
    "lines.txt",
    "stored.big",
    "announced.big",
    "-dash",
    "sparse/kept.log",
    "src/around.rs",
    "linked/new.dat",
];

/// Edits the [`awkward`] repository at `path`: files that rules ignore or take back, and changes of
/// contents, mode and kind.
#[cfg(unix)]
fn edited(path: &Path) -> eyre::Result<()> {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let write = |name: &str, text: &str| -> eyre::Result<()> {
        let file = path.join(name);
        std::fs::create_dir_all(file.parent().unwrap_or(path))?;
        Ok(std::fs::write(file, text)?)
    };
    write(
        ".gitattributes",
        indoc! {"
            *.big filter=lfs
            *.txt text eol=crlf
        "},
    )?;
    write(
        ".gitignore",
        indoc! {r"
            *.log
            *.{rs,go}
            /build/
            deep/**/none
            [[:upper:]]*
            trailing\ 
            #comment
            \#hash
            **/any
        "},
    )?;
    write(
        "deep/.gitignore",
        indoc! {"
            !*.log
            !any
        "},
    )?;
    for file in UNTRACKED {
        write(file, &["one\r\n", "two\n"].concat())?;
    }
    // By force, since a rule for upper case letters takes any where case is ignored.
    git(
        path,
        &["add", "--force", "--intent-to-add", "announced.big"],
    )?;
    // What is tracked changes its contents, its mode and its kind.
    write("same.rs", "edited\n")?;
    std::fs::set_permissions(path.join("binary"), std::fs::Permissions::from_mode(0o755))?;
    std::fs::remove_dir_all(path.join("kind"))?;
    write("kind", "a file again\n")?;
    std::fs::remove_file(path.join("empty"))?;
    symlink("nowhere", path.join("empty"))?;
    std::fs::remove_dir_all(path.join("src/deep"))?;
    symlink("/etc", path.join("src/deep"))?;
    git(path, &["init", "-q", "nested"])?;
    git(
        &path.join("nested"),
        &["commit", "-q", "--allow-empty", "-m", "one"],
    )?;
    // Git refuses to take one with other object IDs.
    git(path, &["init", "-q", "--object-format=sha256", "sha256"])?;
    git(
        &path.join("sha256"),
        &["commit", "-q", "--allow-empty", "-m", "one"],
    )?;
    // A repository made around files that this one tracks is a folder like any other.
    git(path, &["init", "-q", "src"])?;
    git(
        &path.join("src"),
        &["commit", "-q", "--allow-empty", "-m", "one"],
    )?;
    // The rules of a file that a sparse checkout leaves out hold all the same, but not where a link
    // is in its place, which git does not follow.
    git(path, &["config", "core.sparseCheckout", "true"])?;
    for file in ["sparse/.gitignore", "linked/.gitignore"] {
        git(path, &["update-index", "--skip-worktree", file])?;
        std::fs::remove_file(path.join(file))?;
    }
    symlink("nowhere", path.join("linked/.gitignore"))?;
    Ok(())
}

/// A capture takes the same files either way, whether it keeps the objects or not, and the same
/// files count as ignored, with the case of names ignored, as on macOS and Windows, and without.
#[cfg(unix)]
#[test]
fn what_a_capture_takes() -> eyre::Result<()> {
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("checkout");
    std::fs::create_dir(&path)?;
    awkward(&path)?;
    edited(&path)?;
    for ignore_case in ["false", "true"] {
        git(&path, &["config", "core.ignoreCase", ignore_case])?;
        let archives = folder.path().join(ignore_case);
        let [git, libgit2] =
            sources(&path)?.map(|(name, source)| taken(&archives.join(name), &source));
        assert_eq!(git?, libgit2?, "core.ignoreCase={ignore_case}");
    }
    Ok(())
}

/// What a capture of `source` records, once with the objects kept and once without, each with a
/// new archive in `folder`, and which untracked files are ignored.
#[cfg(unix)]
fn taken(folder: &Path, source: &Repo) -> eyre::Result<(Vec<CapturedTree>, BTreeSet<String>)> {
    let mut trees = Vec::new();
    for (name, objects) in [
        ("kept", Objects::Private),
        ("not kept", Objects::Disposable),
    ] {
        let private = PrivateRepo::open(&folder.join(name), source)?;
        let place = private.place();
        trees.push(source.git.capture(place, &source.place, objects, &[])?);
    }
    let private = PrivateRepo::open(&folder.join("rules"), source)?;
    let rules = source.git.judge_ignored(private.place(), &source.place)?;
    let folders = ["build/", "deep/", "x/any/", "x/", "src/"];
    let ignored = rules.ignored(&mut UNTRACKED.into_iter().chain(folders))?;
    Ok((trees, ignored.into_iter().collect()))
}

/// A `.gitattributes` with rules that are easy to misread.
const ATTRIBUTES: &str = indoc! {r#"
    [attr]mine text -diff other
    [attr]other eol=lf mine
    [attr]binary merge=union
    *.txt text
    "a b.txt" -text
    "\303\274.txt" diff=quoted
    "open.txt text=no
    \#h.txt diff
    #h.txt -diff
    !b.txt -text
    *.md text #note
    *.rs mine -text
    *.go -text mine
    *.png binary
    *.jpg binary text
    sub/ -text
    sub/** eol=crlf
    **/c.txt !text
    x.txt builtin_a text=no
    y.txt --text
    z.txt -text=auto =
    *.LOCK [a]=b
    [C-D].txt merge
    \C.txt merge=no
"#};

/// Attributes are read as git reads them: quotes, macros, mistakes and which file outranks which.
#[test]
fn what_attributes_say() -> eyre::Result<()> {
    let folder = tempfile::tempdir()?;
    let path = folder.path();
    git(path, &["init", "-q"])?;
    std::fs::create_dir_all(path.join("sub/deep"))?;
    std::fs::write(path.join(".gitattributes"), ATTRIBUTES)?;
    let nested = [
        "\u{feff}*.txt -diff\n",
        "[attr]nested text\n",
        "*.rs nested !text\n",
    ];
    std::fs::write(path.join("sub/.gitattributes"), nested.concat())?;
    std::fs::write(
        path.join("sub/deep/.gitattributes"),
        "a.txt eol=x\n\0\na.txt eol=y\n",
    )?;
    git(path, &["add", "-A"])?;
    git(path, &["commit", "-q", "-m", "attributes"])?;
    // The files on disk say nothing of a commit's attributes.
    std::fs::write(path.join(".gitattributes"), "* -text -diff -merge -eol\n")?;
    std::fs::create_dir_all(path.join(".git/info"))?;
    std::fs::write(
        path.join(".git/info/attributes"),
        indoc! {"
            /d.txt mine
            [attr]mine eol=own
        "},
    )?;
    std::fs::write(
        path.join("users"),
        indoc! {"
            *.none text
            *.txt text=weak merge=weak
        "},
    )?;
    git(path, &["config", "core.attributesFile", "users"])?;
    let commit = id(path, "HEAD")?;

    let names = [
        "a.txt",
        "a b.txt",
        "b.txt",
        "c.txt",
        "C.txt",
        "d.txt",
        "x.txt",
        "y.txt",
        "z.txt",
        "ü.txt",
        "#h.txt",
        "open.txt",
        r#""open.txt"#,
        "!b.txt",
        "a.md",
        "a.rs",
        "a.go",
        "a.png",
        "a.jpg",
        "a.none",
        "a.LOCK",
    ];
    let folders = ["", "sub/", "sub/deep/"];
    let paths: Vec<String> = folders
        .iter()
        .flat_map(|folder| names.iter().map(move |name| format!("{folder}{name}")))
        .collect();
    let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
    let attributes = [
        "text", "eol", "crlf", "diff", "merge", "binary", "mine", "other", "nested",
    ];
    for ignore_case in ["false", "true"] {
        git(path, &["config", "core.ignoreCase", ignore_case])?;
        Both::asked(path, |both| {
            both.alike(ignore_case, |git, place| {
                let found = git.attributes(place, &commit, &paths, &attributes)?;
                let by_name = found
                    .into_iter()
                    .map(|found| ((found.path, found.name), found.value));
                Ok(by_name.collect::<BTreeMap<_, _>>())
            });
            Ok(())
        })?;
    }
    Ok(())
}

/// A capture changes the line endings of a file as git does, whatever is staged, on disk, set as an
/// attribute and set in the configuration.
#[test]
fn how_line_endings_change() -> eyre::Result<()> {
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("checkout");
    std::fs::create_dir(&path)?;
    git(&path, &["init", "-q"])?;
    let contents = [
        vec![""],
        vec!["one\n", "two\n"],
        vec!["one\r\n", "two\r\n"],
        vec!["one\r\n", "two\n"],
        vec!["one\r", "two\r\n"],
        vec!["one\r", "\r\n"],
        vec!["a\0b\r\n"],
        vec!["\u{b}\r\n"],
        vec!["\u{b}\n"],
        vec!["\u{8}\t\u{c}\u{1b}\r\n"],
        vec!["one\r\n", "\u{1a}"],
        vec!["\u{1a}\r\n", "\u{1a}"],
        vec!["ü\u{7f}\r\n"],
        [vec!["x"; 128], vec!["\u{1}\r\n"]].concat(),
        [vec!["x"; 127], vec!["\u{1}\r\n"]].concat(),
    ];
    let contents = contents.map(|parts| parts.concat());
    let attributes = [
        "text",
        "-text",
        "text=auto",
        "text=input",
        "text=other",
        "eol=lf",
        "eol=crlf",
        "eol=other",
        "text=auto eol=crlf",
        "-text eol=lf",
        "crlf",
        "-crlf",
        "crlf=input",
        "crlf=auto",
        "text=other crlf",
        "binary",
        "binary text",
        "diff",
    ];
    // A folder for each attribute has a file for each two contents, the staged and the new.
    let mut rules = String::new();
    let mut files = Vec::new();
    for (folder, attribute) in attributes.iter().enumerate() {
        rules.push_str(&["/", &folder.to_string(), "/* ", attribute, "\n"].concat());
        std::fs::create_dir(path.join(folder.to_string()))?;
        for (from, staged) in contents.iter().enumerate() {
            for (to, new) in contents.iter().enumerate().filter(|&(to, _)| to != from) {
                let file = path.join(format!("{folder}/{from}-{to}"));
                std::fs::write(&file, staged)?;
                files.push((file, new));
            }
        }
    }
    git(&path, &["-c", "core.autocrlf=false", "add", "-A"])?;
    git(&path, &["commit", "-q", "-m", "one"])?;
    std::fs::create_dir_all(path.join(".git/info"))?;
    std::fs::write(path.join(".git/info/attributes"), rules)?;
    for (file, new) in files {
        std::fs::write(file, new)?;
    }
    for autocrlf in ["false", "true", "input"] {
        git(&path, &["config", "core.autocrlf", autocrlf])?;
        let [git, libgit2] = sources(&path)?.map(|(name, source)| {
            let private =
                PrivateRepo::open(&folder.path().join([name, autocrlf].concat()), &source)?;
            let place = private.place();
            let captured = source
                .git
                .capture(place, &source.place, Objects::Private, &[])?;
            Ok::<_, eyre::Report>(captured.tree)
        });
        assert_eq!(git?, libgit2?, "core.autocrlf={autocrlf}");
    }
    Ok(())
}

/// Which files count as changed follows git's rule for their dates, owners and places on the disk,
/// whatever is set for it: here, one staged with a CRLF that today's rules would convert, whose
/// permissions change, one with new contents and its old date, and one emptied that the index has
/// no size of.
#[cfg(unix)]
#[test]
fn which_signs_count() -> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let folder = tempfile::tempdir()?;
    let path = folder.path().join("checkout");
    std::fs::create_dir(&path)?;
    git(&path, &["init", "-q"])?;
    // Older than the index, so git does not look into them.
    let date = std::time::SystemTime::now() - std::time::Duration::from_secs(100);
    let write = |name: &str, text: &str| -> eyre::Result<()> {
        std::fs::write(path.join(name), text)?;
        let file = std::fs::File::options().write(true).open(path.join(name))?;
        Ok(file.set_modified(date)?)
    };
    write("staged", "one\n")?;
    write("edited", "abc\n")?;
    write("emptied", "one\n")?;
    git(&path, &["add", "-A"])?;
    git(&path, &["commit", "-q", "-m", "one"])?;
    write("staged", "one\r\n")?;
    git(&path, &["add", "staged"])?;
    let entry = format!("100644,{},emptied", id(&path, "HEAD:emptied")?);
    git(&path, &["update-index", "--cacheinfo", &entry])?;
    let emptied = std::fs::File::create(path.join("emptied"))?;
    emptied.set_modified(std::time::UNIX_EPOCH)?;
    std::fs::create_dir_all(path.join(".git/info"))?;
    std::fs::write(path.join(".git/info/attributes"), "staged text\n")?;
    // A second later, a change has another date.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let private = std::fs::Permissions::from_mode(0o600);
    std::fs::set_permissions(path.join("staged"), private)?;
    write("edited", "xyz\n")?;
    let mut trees = BTreeSet::new();
    for (key, value) in [
        ("core.trustctime", "true"),
        ("core.trustctime", "false"),
        ("core.checkStat", "Minimal"),
    ] {
        git(&path, &["config", key, value])?;
        let archives = folder.path().join([key, value].concat());
        let [git, libgit2] =
            sources(&path)?.map(|(name, source)| taken(&archives.join(name), &source));
        let (git, _) = git?;
        let (libgit2, _) = libgit2?;
        assert_eq!(git, libgit2, "{key}={value}");
        trees.extend(git.into_iter().map(|captured| captured.tree));
    }
    assert_eq!(trees.len(), 2, "the setting makes a difference");
    Ok(())
}

/// A private repository made by either holds the same objects, lists them alike, and packs them
/// into a pack that is whole by itself, without the parents of its commits and the commits of its
/// submodules; a pack of its files alone is told from one with anything else, and a damaged one
/// from a sound one.
#[test]
fn what_is_kept() -> eyre::Result<()> {
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("checkout");
    std::fs::create_dir(&path)?;
    awkward(&path)?;
    let (head, side) = (id(&path, "HEAD")?, id(&path, "side")?);
    let mut kept = Vec::new();
    for (name, source) in sources(&path)? {
        let private = PrivateRepo::open(&folder.path().join(name), &source)?;
        let roots = [head.clone(), side.clone()];
        private.import(&source, &roots)?;
        let pin = |name: &str| (format!("refs/code-review/{name}"), head.clone());
        private.update_refs(&[pin("one"), pin("two")])?;
        private.delete_refs(&["refs/code-review/two".to_owned(), "refs/none".to_owned()])?;
        let staged = folder.path().join(format!("{name}-staged"));
        let (git_impl, at) = (&private.repo().git, private.place());
        let mut reached = git_impl.reach(at, &roots)?;
        let pack = git_impl.stage_pack(
            at,
            &reached.iter().collect::<Vec<_>>(),
            &staged.join("pack"),
        )?;
        reached.sort_by(|one, other| one.oid.cmp(&other.oid));
        assert!(staged.join(format!("pack/{pack}.idx")).is_file(), "{name}");
        git_impl.verify_alone(at, &staged, &roots)?;
        let index = staged.join(format!("pack/{pack}.idx"));
        let index = index.to_str().ok_or_eyre("a path that is UTF-8")?;
        // Each line has an object, its kind and where it is in the pack.
        let listed = git(private.path(), &["verify-pack", "-v", index])?;
        let words = listed
            .lines()
            .map(|line| line.split_whitespace().take(2).collect::<Vec<_>>());
        let mut objects: Vec<String> = words
            .filter(|words| matches!(words[..], [_, "commit" | "tree" | "blob"]))
            .map(|words| words.join(" "))
            .collect();
        objects.sort();
        let commits = objects.iter().filter(|object| object.ends_with("commit"));
        assert_eq!(commits.count(), roots.len(), "{name} packs no parents");
        assert_eq!(git_impl.blobs_alone(at, &staged)?, None, "{name}");
        let files: Vec<_> = reached
            .iter()
            .filter(|object| object.blob.is_some())
            .collect();
        let apart = folder.path().join(format!("{name}-files"));
        let pack = git_impl.stage_pack(at, &files, &apart.join("pack"))?;
        let mut blobs = git_impl.blobs_alone(at, &apart)?.ok_or_eyre("only files")?;
        blobs.sort();
        git_impl.check_alone(at, &apart)?;
        let pack = apart.join(format!("pack/{pack}.pack"));
        let mut damaged = std::fs::read(&pack)?;
        let middle = damaged.len() / 2;
        for byte in damaged.iter_mut().skip(middle).take(4) {
            *byte = !*byte;
        }
        crate::store::make_writable(&pack)?;
        std::fs::write(&pack, damaged)?;
        assert!(git_impl.check_alone(at, &apart).is_err(), "{name}");
        kept.push((
            objects,
            reached,
            blobs,
            git(private.path(), &["for-each-ref"])?,
        ));
    }
    assert_eq!(kept.first(), kept.last());
    Ok(())
}
