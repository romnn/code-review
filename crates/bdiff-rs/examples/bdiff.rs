//! Prints how one file changed into another as BDiff explains it.
//!
//! ```text
//! cargo run -p bdiff-rs --example bdiff -- old.py new.py
//! ```

use color_eyre::eyre::{self, WrapErr as _};

fn main() -> eyre::Result<()> {
    color_eyre::install()?;
    let mut paths = std::env::args().skip(1);
    let (Some(left), Some(right), None) = (paths.next(), paths.next(), paths.next()) else {
        eyre::bail!("usage: bdiff <old file> <new file>");
    };
    let read =
        |path: &str| std::fs::read_to_string(path).wrap_err_with(|| format!("reading {path}"));
    let script = bdiff_rs::diff(&read(&left)?, &read(&right)?, &bdiff_rs::Config::default());
    print!("{script}");
    Ok(())
}
