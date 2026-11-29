//! Writes a synthetic PST file from folders of `.eml` files, for checks that run
//! `msgarc-plugin-pst` outside `cargo test` (the verification skill). Built on pstsmith, a
//! dev-dependency (ADR 0006), so it never reaches a release binary.
//!
//! ```text
//! cargo run -p msgarc-plugin-mail --example pst-seed -- OUT.pst FOLDER=DIR...
//! ```
//!
//! Each `FOLDER=DIR` puts the `*.eml` files of `DIR`, in name order, into the PST folder `FOLDER`.
//! `Inbox`, `Sent Items` and `Deleted Items` are the store's own folders of that name. `OUT.pst`
//! is replaced.

use std::path::{Path, PathBuf};

use pstsmith::convert::mail::Converter;
use pstsmith::convert::{ManifestOptions, Output};

fn main() {
    if let Err(message) = run() {
        eprintln!("pst-seed: {message}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let out = PathBuf::from(args.next().ok_or("usage: pst-seed OUT.pst FOLDER=DIR...")?);
    let folders: Vec<(String, PathBuf)> = args
        .map(|arg| {
            arg.split_once('=')
                .map(|(folder, dir)| (folder.to_string(), PathBuf::from(dir)))
                .ok_or_else(|| format!("{arg} is not FOLDER=DIR"))
        })
        .collect::<Result<_, _>>()?;
    if folders.is_empty() {
        return Err("usage: pst-seed OUT.pst FOLDER=DIR...".to_string());
    }
    let _ = std::fs::remove_file(&out);
    let mut converter = Converter::create(Output::File(out), &ManifestOptions::default())
        .map_err(|e| e.to_string())?;
    for (folder, dir) in &folders {
        for path in mails(dir)? {
            let raw = std::fs::read_to_string(&path)
                .map_err(|e| format!("reading {}: {e}", path.display()))?;
            converter
                .add_eml(
                    &[folder],
                    raw.replace("\r\n", "\n").replace('\n', "\r\n").as_bytes(),
                )
                .map_err(|e| e.to_string())?;
        }
    }
    converter.finish().map_err(|e| e.to_string())?;
    Ok(())
}

/// The `*.eml` files of `dir` in name order.
fn mails(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("reading {}: {e}", dir.display()))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "eml"))
        .collect();
    paths.sort();
    Ok(paths)
}
