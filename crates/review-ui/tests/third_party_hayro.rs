//! `THIRD-PARTY-HAYRO`, which the static Linux release archives ship next to `cr`, holds the
//! notices of the hayro crates the locked graph builds for review-ui's `pdf-rust` feature and of
//! the fonts and character maps they embed, as each crate's published source has them.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use color_eyre::eyre::{self, OptionExt as _};
use indoc::{indoc, writedoc};
use serde_json::Value;

/// The repository's `THIRD-PARTY-HAYRO`.
const THIRD_PARTY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../THIRD-PARTY-HAYRO");

/// A locked package: its name, version and source directory.
struct Package {
    name: String,
    version: String,
    dir: PathBuf,
}

/// Every hayro crate in the workspace's locked graph, every feature of every member on, by name.
fn hayro_crates() -> eyre::Result<Vec<Package>> {
    let output = Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--locked",
            "--format-version",
            "1",
            "--all-features",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()?;
    if !output.status.success() {
        eyre::bail!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let metadata: Value = serde_json::from_slice(&output.stdout)?;
    let mut crates = Vec::new();
    for package in metadata
        .get("packages")
        .and_then(Value::as_array)
        .ok_or_eyre("cargo metadata lists no packages")?
    {
        let name = field(package, "name").unwrap_or_default();
        if name != "hayro" && !name.starts_with("hayro-") {
            continue;
        }
        let manifest =
            field(package, "manifest_path").ok_or_eyre("a package without a manifest")?;
        crates.push(Package {
            name: name.to_owned(),
            version: field(package, "version").unwrap_or_default().to_owned(),
            dir: Path::new(manifest)
                .parent()
                .ok_or_eyre("a manifest without a directory")?
                .to_owned(),
        });
    }
    crates.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(crates)
}

/// The string `key` of `package`'s metadata.
fn field<'p>(package: &'p Value, key: &str) -> Option<&'p str> {
    package.get(key).and_then(Value::as_str)
}

/// The text of `file` in `package`'s source, with its line endings made `\n` and no trailing
/// whitespace at its end.
fn notice(package: &Package, file: &str) -> eyre::Result<String> {
    let text = std::fs::read_to_string(package.dir.join(file))?;
    Ok(text.replace("\r\n", "\n").trim_end().to_owned())
}

/// `THIRD-PARTY-HAYRO` as the locked hayro crates make it: hayro's license, which every hayro
/// crate shares, then the notices of the Foxit fonts hayro-font embeds and of Adobe's character
/// maps hayro-cmap embeds.
fn third_party_hayro() -> eyre::Result<String> {
    let crates = hayro_crates()?;
    let named = |name: &str| {
        crates
            .iter()
            .find(|package| package.name == name)
            .ok_or_else(|| eyre::eyre!("the locked graph has no {name}"))
    };
    let (hayro, font, cmap) = (named("hayro")?, named("hayro-font")?, named("hayro-cmap")?);
    let license = notice(hayro, "LICENSE-MIT")?;
    for package in &crates {
        eyre::ensure!(
            notice(package, "LICENSE-MIT")? == license,
            "{} {} has a license of its own",
            package.name,
            package.version
        );
    }
    let versions = crates
        .iter()
        .map(|package| format!("{} {}", package.name, package.version))
        .collect::<Vec<_>>()
        .join(", ");
    let mut text = indoc! {"
        Third-party notices of hayro in cr

        The static Linux releases of cr read and render changed PDFs with hayro
        (https://github.com/LaurenzV/hayro), in pure Rust, in place of pdfium. hayro is
        MIT OR Apache-2.0, and cr uses it under the MIT license. hayro embeds the standard
        PDF fonts Foxit Software contributed to pdfium, and Adobe's predefined CMaps. These
        are their notices, as the published crates at the versions cr locks hold them, with
        only their line endings made those of this file.
    "}
    .to_owned();
    let mut section = |heading: String, paragraphs: &[String]| -> std::fmt::Result {
        let rule = "=".repeat(heading.chars().count());
        writedoc! {text, "


            {heading}
            {rule}
        "}?;
        for paragraph in paragraphs {
            writedoc! {text, "

                {paragraph}
            "}?;
        }
        Ok(())
    };
    section(
        "LICENSE-MIT of the hayro crates".to_owned(),
        &[format!("Each of {versions} holds this license."), license],
    )?;
    section(
        format!(
            "{} {}: assets/README.md and assets/LICENSE_FOXIT",
            font.name, font.version
        ),
        &[
            notice(font, "assets/README.md")?,
            notice(font, "assets/LICENSE_FOXIT")?,
        ],
    )?;
    section(
        format!("{} {}: assets/LICENSE.txt", cmap.name, cmap.version),
        &[notice(cmap, "assets/LICENSE.txt")?],
    )?;
    Ok(text)
}

/// The committed `THIRD-PARTY-HAYRO` matches the locked hayro crates' notices; run
/// `task third-party` to write it again after any of them changes.
#[test]
fn third_party_hayro_is_acknowledged() -> eyre::Result<()> {
    let expected = third_party_hayro()?;
    // Written only when asked, from the task.
    if std::env::var_os("REVIEW_WRITE_THIRD_PARTY").is_some() {
        std::fs::write(THIRD_PARTY, &expected)?;
    }
    let committed = std::fs::read_to_string(THIRD_PARTY).unwrap_or_default();
    assert!(
        committed == expected,
        "THIRD-PARTY-HAYRO is stale; run `task third-party`"
    );
    Ok(())
}
