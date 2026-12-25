//! The committed cache and the text of its dataset, for the process-level tests and, through a
//! `#[path]` module of `src/lib.rs`, for the unit tests: nothing here may name the plugin binary,
//! which the unit tests do not have.

use std::fs;
use std::path::{Path, PathBuf};

/// The LevelDB folder of the committed cache, which Edge wrote from `tests/golden/dataset.js`.
pub fn golden() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/cache/file__0.indexeddb.leveldb")
}

/// A copy of the committed cache for a test to break: the LevelDB folder, with the blob folder
/// beside it. The first value keeps the copy on disk.
pub fn copy() -> (tempfile::TempDir, PathBuf) {
    fn copy_folder(from: &Path, to: &Path) {
        fs::create_dir_all(to).unwrap();
        for entry in fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let to = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_folder(&entry.path(), &to);
            } else {
                fs::copy(entry.path(), to).unwrap();
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    copy_folder(golden().parent().unwrap(), dir.path());
    let leveldb = dir.path().join("file__0.indexeddb.leveldb");
    (dir, leveldb)
}

/// `noise` of the dataset: text that Snappy cannot shrink.
pub fn noise(length: usize, seed: u32) -> String {
    let mut state = seed;
    let mut out = String::new();
    while out.len() < length {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let mut digits = Vec::new();
        let mut number = state;
        while number > 0 {
            digits.push(char::from_digit(number % 36, 36).unwrap());
            number /= 36;
        }
        out.extend(digits.iter().rev());
    }
    out.truncate(length);
    out
}
