//! Phase 0 spike: control channel, peer verification, paths, SQLite locking, plugin execution.
//!
//!   spike-platform control serve <name-or-path> [--open] [--no-peer-check] [--allow-remote] [--sd default|user|user-owner|everyone]
//!   spike-platform control call  <name-or-path> [<json> | <op>] [--no-peer-check]
//!   spike-platform start-detached [--marker FILE] <args for this binary...>
//!   spike-platform paths probe <path>
//!   spike-platform paths long <base dir>
//!   spike-platform sqlite lock <db path> | open <db path> | make-fts <db path>
//!   spike-platform run-plugin [--env K=V]... [--unset K]... [--cwd DIR] [--stdin TEXT | --stdin-file FILE] -- <command> [args...]
//!   spike-platform emit <byte count> | digest | linger <pid file> write|read|sleep
//!   spike-platform whoami

mod control;
mod paths;
mod plugin;
#[cfg(feature = "sqlite")]
mod sqlite;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest = |n: usize| args.get(n..).unwrap_or_default().to_vec();
    let result = match (
        args.first().map(String::as_str),
        args.get(1).map(String::as_str),
    ) {
        (Some("control"), Some("serve")) => control::serve(&rest(2)),
        (Some("control"), Some("call")) => control::call(&rest(2)),
        (Some("start-detached"), _) => plugin::start_detached(&rest(1)),
        (Some("whoami"), _) => control::whoami(),
        (Some("paths"), Some("probe")) => paths::probe(&rest(2)),
        (Some("paths"), Some("long")) => paths::long(&rest(2)),
        #[cfg(feature = "sqlite")]
        (Some("sqlite"), Some(op)) => sqlite::run(op, &rest(2)),
        (Some("run-plugin"), _) => plugin::run_plugin(&rest(1)),
        (Some("emit"), _) => plugin::emit(&rest(1)),
        (Some("digest"), _) => plugin::digest(),
        (Some("linger"), _) => plugin::linger(&rest(1)),
        _ => Err("unknown command; see the header of src/main.rs".into()),
    };
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
