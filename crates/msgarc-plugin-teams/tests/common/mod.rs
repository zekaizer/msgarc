//! The runner of the Teams plugin binary, the committed cache it reads, and copies of that cache
//! for a test to break.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

mod fixture;
pub use fixture::{copy, golden, noise};

pub const EXE: &str = env!("CARGO_BIN_EXE_msgarc-plugin-teams");

/// What the plugin wrote, and how it ended.
pub struct Run {
    pub records: Vec<Value>,
    pub stderr: String,
    pub success: bool,
}

impl Run {
    pub fn of_type(&self, kind: &str) -> Vec<&Value> {
        self.records.iter().filter(|r| r["type"] == kind).collect()
    }

    pub fn ids(&self) -> Vec<&str> {
        self.of_type("item")
            .iter()
            .map(|r| r["id"].as_str().unwrap())
            .collect()
    }

    pub fn item(&self, id: &str) -> &Value {
        self.of_type("item")
            .into_iter()
            .find(|item| item["id"] == id)
            .unwrap_or_else(|| panic!("no item {id}: {:?}", self.ids()))
    }
}

/// Runs the plugin once with `op` and `config`.
pub fn teams(op: &str, config: &Value) -> Run {
    spawn(op, config, &[])
}

/// Runs the plugin with the request `annotate` and `items` as the stored items that follow the
/// request line.
pub fn annotate(config: &Value, items: &[&Value]) -> Run {
    spawn("annotate", config, items)
}

fn spawn(op: &str, config: &Value, lines: &[&Value]) -> Run {
    let state = tempfile::tempdir().unwrap();
    let request = json!({"protocol": 2, "op": op, "source": "teams", "cursor": null, "state_dir": state.path(), "config": config});
    let mut child = Command::new(EXE)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{request}").unwrap();
    for line in lines {
        writeln!(stdin, "{line}").unwrap();
    }
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8(output.stdout).expect("stdout is UTF-8");
    Run {
        records: stdout
            .lines()
            .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}")))
            .collect(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        success: output.status.success(),
    }
}

/// Runs `msgarc-plugin-teams --stats PATH`: whether it succeeded, its stdout and its stderr.
pub fn stats(path: &Path) -> (bool, String, String) {
    let output = Command::new(EXE)
        .arg("--stats")
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (
        output.status.success(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// The lines of a `--stats` output that belong to `account`, counted from 1, or those before the
/// first account.
pub fn section(stats: &str, account: Option<usize>) -> String {
    let mut current = None;
    let mut lines = String::new();
    for line in stats.lines() {
        if let Some(number) = line
            .strip_prefix("account ")
            .and_then(|rest| rest.strip_suffix(':'))
        {
            current = Some(number.parse().unwrap());
        } else if current == account {
            lines += line;
            lines += "\n";
        }
    }
    lines
}

/// The value of the line `key: value` among the lines of `section`.
pub fn value<'a>(section: &'a str, key: &str) -> &'a str {
    section
        .lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(": "))
        .unwrap_or_else(|| panic!("no line {key:?} in:\n{section}"))
}
