//! Phase 2 end to end: the daemon, its control channel and its scheduler.
//!
//! Test names start with the requirement they cover.

mod common;

use std::time::{Duration, Instant};

use common::*;

#[test]
fn ic3_without_a_daemon_the_commands_that_need_one_exit_with_3() {
    let world = World::new();
    for args in [
        &["status"][..],
        &["run"],
        &["run", "index", "--wait"],
        &["stop"],
        &["search", "회의"],
    ] {
        let output = world.command(args).output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(3), "{args:?}: {stderr}");
        assert!(stderr.contains("not running"), "{args:?}: {stderr}");
    }
    // Commands that work without the daemon.
    world.msgarc(&["plugin", "list"]).ok();
}

#[test]
fn r12_start_returns_and_the_daemon_outlives_its_starter() {
    let world = World::new();
    world.write("a.jsonl", &[item("1", "주간회의 자료")]);
    let started = Instant::now();
    // `output` waits until every copy of the pipe ends is closed: a daemon that inherited them would hold it.
    let start = world.msgarc(&["start"]).ok();
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "start did not return"
    );
    assert!(start.stdout.contains("daemon started"), "{}", start.stdout);

    let pid = status_pid(&world.msgarc(&["status"]).ok().stdout);
    assert!(process_alive(pid), "the daemon outlives the start command");
    #[cfg(target_os = "linux")]
    {
        // A session of its own: closing the terminal of the starter sends it no SIGHUP.
        let session = |pid: &str| -> String {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
            let after_name = &stat[stat.rfind(')').unwrap() + 2..];
            after_name.split(' ').nth(3).unwrap().to_string()
        };
        assert_ne!(session(&pid.to_string()), session("self"));
        assert_eq!(
            session(&pid.to_string()),
            pid.to_string(),
            "it leads its session"
        );
    }
    assert!(
        world
            .msgarc(&["start"])
            .ok()
            .stdout
            .contains("already running")
    );
    world.msgarc(&["run"]).ok();
    assert_eq!(world.items(), 1, "the daemon started by start serves run");
    world.msgarc(&["stop"]).ok();
    let deadline = Instant::now() + Duration::from_secs(10);
    while process_alive(pid) {
        assert!(
            Instant::now() < deadline,
            "the daemon did not exit after stop"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn r13_status_shows_the_running_job_the_last_runs_and_the_next_time() {
    let world = World::new();
    let hold = format!("cursor_every = 1\n{}", world.hold_after(4));
    let sources = world.source("chat-main", "", &hold);
    world.configure_raw(&format!(
        "[[schedule]]\nname = 'nightly'\nat = ['02:30']\n\n{sources}"
    ));
    world.write("a.jsonl", &numbered(0..3));
    world.msgarc(&["run", "index"]).ok();
    world.run_queued(&["ingest"]).ok();
    world.wait_for("SELECT count(*) FROM items", |items| items == 2);

    let status = world.msgarc(&["status"]).ok().stdout;
    assert!(status.contains("running: ingest chat-main, "), "{status}");
    assert!(status.contains("last: index ok (cli) at "), "{status}");
    assert!(
        status.contains("next: nightly at ") && status.contains("T02:30:00"),
        "{status}"
    );
    assert!(
        !status.contains("last: ingest"),
        "the ingest has not finished: {status}"
    );

    world.release();
    world.wait_for(
        "SELECT count(*) FROM job_runs WHERE stage = 'ingest' AND status = 'ok'",
        |done| done == 1,
    );
    let status = world.msgarc(&["status"]).ok().stdout;
    assert!(status.contains("running: nothing"), "{status}");
    assert!(
        status.contains("last: ingest chat-main ok (cli) at ") && status.contains(", 3 items"),
        "{status}"
    );
}

#[test]
fn r49_status_warns_for_a_self_name_that_no_item_of_its_source_has_as_sender() {
    let world = World::new();
    world.configure_raw(&format!(
        "{}{}",
        world.source(
            "chat-main",
            "self_names = ['길동', '홍반장', 'Gildong']",
            ""
        ),
        world.source("idle", "enabled = false\nself_names = ['홍길동']", "")
    ));
    world.write("a.jsonl", &[item("1", "회의 자료")]);
    world.msgarc(&["run"]).ok();
    let status = world.msgarc(&["status"]).ok().stdout;
    let warnings: Vec<&str> = status
        .lines()
        .filter(|line| line.contains("self_names"))
        .collect();
    assert_eq!(
        warnings,
        [
            r#"warning: self_names of source "chat-main": no item has a sender whose name holds "홍반장""#,
            r#"warning: self_names of source "chat-main": no item has a sender whose name holds "Gildong""#,
            r#"warning: self_names of source "idle": no item has a sender whose name holds "홍길동""#,
        ],
        "길동 is part of the sender name 홍길동, and the disabled source has no item: {status}"
    );
}

#[test]
fn r14_run_returns_at_once_and_the_job_is_recorded() {
    let world = World::new();
    // An item and its cursor are two records; the plugin waits before the second item.
    world.configure("", &format!("cursor_every = 1\n{}", world.hold_after(2)));
    world.write("a.jsonl", &numbered(0..2));
    world.ensure_daemon();
    // The plugin cannot finish before `release`, so a run that returns has not waited for the job.
    let run = world.run_queued(&[]).ok();
    assert_eq!(run.stdout.trim(), "queued");
    world.wait_for(
        "SELECT count(*) FROM job_runs WHERE stage = 'ingest' AND trigger = 'cli' AND status = 'running'",
        |runs| runs == 1,
    );
    // The record is there while the plugin still waits for `release`.
    world.release();
    world.wait_for(
        "SELECT count(*) FROM job_runs WHERE stage = 'index' AND status = 'ok'",
        |runs| runs == 1,
    );
    assert_eq!(world.items(), 2);
}

/// The line of `status` for the last run of `what`, a stage with its source.
#[track_caller]
fn last_line<'a>(status: &'a str, what: &str) -> &'a str {
    let start = format!("last: {what} ");
    status
        .lines()
        .find(|line| line.starts_with(&start))
        .unwrap_or_else(|| panic!("no line of the last {what}: {status}"))
}

const WARNED: &str = "(see plugin-chat-main.log in logs in the data folder)";

#[test]
fn r13_r14_a_run_whose_plugin_warned_shows_the_count_and_a_clean_run_shows_none() {
    let world = World::new();
    world.write(
        "a.jsonl",
        &[
            item("1", "하나"),
            log("warn", "첨부 하나를 건너뜀"),
            item("2", "둘"),
            log("info", "읽는 중"),
            log("warn", "줄 하나를 건너뜀"),
        ],
    );
    let run = world.msgarc(&["run"]).ok();
    let line = format!("ingest chat-main: 2 items, 2 warnings {WARNED}");
    assert!(run.stdout.lines().any(|l| l == line), "{}", run.stdout);
    let status = world.msgarc(&["status"]).ok().stdout;
    assert!(
        last_line(&status, "ingest chat-main").ends_with(", 2 items, 2 warnings"),
        "{status}"
    );
    assert!(
        !last_line(&status, "index").contains("warnings"),
        "{status}"
    );
    for shown in [&run.stdout, &run.stderr, &status] {
        assert!(!shown.contains("건너뜀"), "the text of a warning: {shown}");
    }
    let json: serde_json::Value =
        serde_json::from_str(&world.msgarc(&["status", "--json"]).ok().stdout).unwrap();
    let counts: Vec<_> = json["last"]
        .as_array()
        .unwrap_or_else(|| panic!("no last runs: {json}"))
        .iter()
        .map(|last| (last["stage"].as_str(), last["warnings"].as_i64()))
        .collect();
    assert_eq!(
        counts,
        [(Some("index"), Some(0)), (Some("ingest"), Some(2))],
        "{json}"
    );

    world.append("a.jsonl", &[item("3", "셋")]);
    let clean = world.msgarc(&["run"]).ok();
    assert!(
        clean
            .stdout
            .lines()
            .any(|l| l == "ingest chat-main: 1 items"),
        "{}",
        clean.stdout
    );
    let status = world.msgarc(&["status"]).ok().stdout;
    assert!(
        last_line(&status, "ingest chat-main").ends_with(", 1 items"),
        "{status}"
    );
}

#[test]
fn r13_r14_a_run_that_fails_after_its_plugin_warned_shows_the_count_with_the_failure() {
    let world = World::new();
    world.configure("", "fail_after_records = 2");
    world.write(
        "a.jsonl",
        &[
            item("1", "하나"),
            log("warn", "첨부 하나를 건너뜀"),
            item("2", "둘"),
        ],
    );
    let run = world.msgarc(&["run", "ingest"]).failed();
    let start = format!("ingest chat-main: failed, 0 items kept, 1 warnings {WARNED}: ");
    assert!(
        run.stdout.lines().any(|l| l.starts_with(&start)),
        "{}",
        run.stdout
    );
    let status = world.msgarc(&["status"]).ok().stdout;
    assert!(
        last_line(&status, "ingest chat-main").contains(", 0 items, 1 warnings: "),
        "{status}"
    );
}

#[test]
fn r15_stop_ends_the_job_at_its_last_commit_and_a_rerun_completes_it() {
    let world = World::new();
    let flag = world.dir.path().join("stall");
    let pid_file = world.dir.path().join("plugin.pid");
    std::fs::write(&flag, "").unwrap();
    let body = format!(
        "{DESCRIBE}{}{}print(json.dumps({{\"type\": \"cursor\", \"value\": 2}}), flush=True)\nif os.path.exists({flag:?}):\n    open({pid:?} + \".tmp\", \"w\").write(str(os.getpid()))\n    os.replace({pid:?} + \".tmp\", {pid:?})\n    time.sleep(120)\n{}{}print(json.dumps({{\"type\": \"done\"}}))\n",
        python_item("1"),
        python_item("2"),
        python_item("3"),
        python_item("4"),
        flag = flag.to_str().unwrap(),
        pid = pid_file.to_str().unwrap(),
    );
    let Some(source) = python_source(&world, "stalls", &body, "") else {
        eprintln!("skipped: no Python interpreter in PATH");
        return;
    };
    world.configure_raw(&source);
    world.run_queued(&[]).ok();
    world.wait_for("SELECT count(*) FROM items", |items| items == 2);
    // The plugin renames a complete file into place, so the file is whole once it exists.
    let deadline = Instant::now() + Duration::from_secs(60);
    while !pid_file.exists() {
        assert!(
            Instant::now() < deadline,
            "the plugin did not write its pid"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let plugin: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    let asked = Instant::now();
    assert!(
        world
            .msgarc(&["stop"])
            .ok()
            .stdout
            .contains("daemon stopped")
    );
    // The plugin sleeps for two minutes; a stop that waited for it would take that long.
    assert!(
        asked.elapsed() < Duration::from_secs(60),
        "stop waited for the plugin"
    );
    assert_eq!(
        world.command(&["status"]).output().unwrap().status.code(),
        Some(3),
        "the daemon is gone"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while process_alive(plugin) {
        assert!(Instant::now() < deadline, "the plugin was left running");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(world.last_ingest().0, "cancelled");
    assert_eq!(world.items(), 2, "what was committed stays");
    assert_eq!(
        world.count("SELECT count(*) FROM job_runs WHERE stage = 'index'"),
        0,
        "the index stage was skipped"
    );

    std::fs::remove_file(&flag).unwrap();
    world.msgarc(&["run"]).ok();
    assert_eq!(world.items(), 4);
    assert_eq!(
        world
            .msgarc(&["search", "주간회의"])
            .ok()
            .stdout
            .lines()
            .count(),
        4
    );
}

/// Waits for the pid that a plugin script renamed into place at `pid_file`.
fn plugin_pid(pid_file: &std::path::Path) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !pid_file.exists() {
        assert!(
            Instant::now() < deadline,
            "the plugin did not write its pid"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    std::fs::read_to_string(pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// Sends `msgarc stop` and fails unless it returns within a minute. On failure the daemon is killed and
/// `release` is created, which ends the processes of the plugin script.
fn stop_within_a_minute(world: &World, release: &std::path::Path) {
    let mut stop = world.spawn(&["stop"]);
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        if let Some(status) = stop.try_wait().unwrap() {
            assert!(status.success(), "stop failed with {status}");
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = stop.kill();
    let _ = stop.wait();
    world.kill_daemon();
    std::fs::write(release, "").unwrap();
    panic!("stop waited for the plugin");
}

#[test]
fn r15_stop_ends_a_plugin_that_closed_its_output_and_does_not_exit() {
    let world = World::new();
    let pid_file = world.dir.path().join("plugin.pid");
    let release = world.dir.path().join("release");
    let body = format!(
        "{DESCRIBE}{}{}print(json.dumps({{\"type\": \"cursor\", \"value\": 2}}))\n{}print(json.dumps({{\"type\": \"done\"}}), flush=True)\nos.close(1)\nopen({pid:?} + \".tmp\", \"w\").write(str(os.getpid()))\nos.replace({pid:?} + \".tmp\", {pid:?})\nwhile not os.path.exists({release:?}):\n    time.sleep(0.01)\n",
        python_item("1"),
        python_item("2"),
        python_item("3"),
        pid = pid_file.to_str().unwrap(),
        release = release.to_str().unwrap(),
    );
    // The idle timeout is an hour, far beyond the minute that stop is given.
    let Some(source) = python_source(&world, "lingers", &body, "idle_timeout_minutes = 60") else {
        eprintln!("skipped: no Python interpreter in PATH");
        return;
    };
    world.configure_raw(&source);
    world.run_queued(&[]).ok();
    let plugin = plugin_pid(&pid_file);

    stop_within_a_minute(&world, &release);
    let deadline = Instant::now() + Duration::from_secs(10);
    while process_alive(plugin) {
        assert!(Instant::now() < deadline, "the plugin was left running");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(world.last_ingest().0, "cancelled");
    assert_eq!(
        world.items(),
        2,
        "the items after the last cursor wait for a successful exit and are discarded"
    );
}

/// The job runner goes on after a job that panicked, so the plugin of that job must not outlive it
/// beside the plugin of the next run.
#[test]
fn a_panic_of_the_host_while_a_plugin_runs_ends_the_plugin() {
    let world = World::new();
    let pid_file = world.dir.path().join("plugin.pid");
    let release = world.dir.path().join("release");
    // The pid is in place before the item is written, so it is there when the host takes the item.
    let body = format!(
        "{DESCRIBE}open({pid:?} + \".tmp\", \"w\").write(str(os.getpid()))\nos.replace({pid:?} + \".tmp\", {pid:?})\n{}while not os.path.exists({release:?}):\n    time.sleep(0.01)\n",
        python_item("1"),
        pid = pid_file.to_str().unwrap(),
        release = release.to_str().unwrap(),
    );
    let Some(source) = python_source(&world, "outlives", &body, "idle_timeout_minutes = 60") else {
        eprintln!("skipped: no Python interpreter in PATH");
        return;
    };
    world.configure_raw(&source);
    let config =
        msgarc_core::config::Config::load(&world.dir.path().join("config/msgarc/config.toml"))
            .unwrap();
    let plugin =
        msgarc_core::plugin::ProcessPlugin::for_source(&config, &config.sources[0]).unwrap();

    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        msgarc_core::plugin::Plugin::fetch(&plugin, None, &mut |_| panic!("the host broke"))
    }));
    assert!(panicked.is_err());
    let pid = plugin_pid(&pid_file);
    let deadline = Instant::now() + Duration::from_secs(60);
    while process_alive(pid) {
        if Instant::now() >= deadline {
            std::fs::write(&release, "").unwrap();
            panic!("the plugin was left running");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn r15_stop_does_not_wait_for_a_descendant_that_left_the_process_group_of_the_plugin() {
    let world = World::new();
    let pid_file = world.dir.path().join("plugin.pid");
    let release = world.dir.path().join("release");
    // The descendant keeps the output pipe open until the test creates `release`. A session of its
    // own takes it out of the process group on Unix; on Windows the Job Object still ends it.
    let body = format!(
        "{DESCRIBE}{}{}print(json.dumps({{\"type\": \"cursor\", \"value\": 2}}), flush=True)\nimport subprocess\nrelease = {release:?}\nsubprocess.Popen([sys.executable, \"-c\", \"import os, time\\nwhile not os.path.exists(%r):\\n    time.sleep(0.01)\\n\" % release], stdin=subprocess.DEVNULL, start_new_session=True)\nopen({pid:?} + \".tmp\", \"w\").write(str(os.getpid()))\nos.replace({pid:?} + \".tmp\", {pid:?})\nwhile not os.path.exists(release):\n    time.sleep(0.01)\n",
        python_item("1"),
        python_item("2"),
        pid = pid_file.to_str().unwrap(),
        release = release.to_str().unwrap(),
    );
    let Some(source) = python_source(&world, "escapes", &body, "idle_timeout_minutes = 60") else {
        eprintln!("skipped: no Python interpreter in PATH");
        return;
    };
    world.configure_raw(&source);
    world.run_queued(&[]).ok();
    plugin_pid(&pid_file);

    stop_within_a_minute(&world, &release);
    std::fs::write(&release, "").unwrap();
    assert_eq!(world.last_ingest().0, "cancelled");
    assert_eq!(world.items(), 2, "what was committed stays");
}

#[test]
fn r15_stop_ends_the_processes_that_the_plugin_started() {
    let world = World::new();
    let pid_file = world.dir.path().join("descendant.pid");
    let release = world.dir.path().join("release");
    let body = python_wrapper(&pid_file, &release);
    let Some(source) = python_source(&world, "wrapper", &body, "idle_timeout_minutes = 60") else {
        eprintln!("skipped: no Python interpreter in PATH");
        return;
    };
    world.configure_raw(&source);
    world.run_queued(&[]).ok();
    let descendant = plugin_pid(&pid_file);

    stop_within_a_minute(&world, &release);
    let deadline = Instant::now() + Duration::from_secs(60);
    while process_alive(descendant) {
        if Instant::now() >= deadline {
            std::fs::write(&release, "").unwrap();
            panic!("the process that the plugin started was left running");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(world.last_ingest().0, "cancelled");
}

#[test]
fn a_client_that_sends_nothing_is_disconnected_and_others_are_served() {
    use msgarc_core::platform::control;

    let world = World::new();
    world.ensure_daemon();
    let address = control::address_from(&world.control());
    let mut silent = control::connect(&address).expect("the daemon answers");
    world.msgarc(&["status"]).ok();
    let asked = Instant::now();
    assert_eq!(
        silent.read_line().unwrap_or(None),
        None,
        "the daemon closes a connection without a request"
    );
    assert!(asked.elapsed() < Duration::from_secs(15));
}

#[cfg(unix)]
#[test]
fn a_control_path_that_is_too_long_is_reported_as_such() {
    let world = World::new();
    let long = world.dir.path().join("x".repeat(120)).join("control.sock");
    for args in [&["status"][..], &["start"]] {
        let output = world
            .command(args)
            .env("MSGARC_CONTROL", &long)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(
            stderr.contains("longer than 107 bytes"),
            "{args:?}: {stderr}"
        );
    }
}

/// Sends one raw line to the daemon of `world` and returns the first answer line, if any.
fn raw_request(world: &World, line: &[u8]) -> Option<String> {
    use msgarc_core::platform::control;
    let mut client =
        control::connect(&control::address_from(&world.control())).expect("the daemon answers");
    client.send(line).unwrap();
    client.read_line().unwrap()
}

#[test]
fn a_request_the_daemon_cannot_read_gets_an_error_answer() {
    let world = World::new();
    world.ensure_daemon();
    for line in [
        &b""[..],
        b"not json",
        br#"{"op": "delete_everything"}"#,
        br#"{"op": "run", "stages": ["vectors"]}"#,
        b"[1, 2]",
        b"\xff\xfe",
        b"{\"op\": \"status\", \"pad\": \"\xed\xa0\x80\"}",
    ] {
        let shown = String::from_utf8_lossy(line);
        let answer = raw_request(&world, line);
        let answer: serde_json::Value =
            serde_json::from_str(answer.as_deref().unwrap_or("null")).unwrap();
        assert_eq!(answer["ok"], false, "{shown:?}: {answer}");
        assert_eq!(
            answer["error"]["code"], "bad_request",
            "{shown:?}: {answer}"
        );
    }
    world.msgarc(&["status"]).ok();
}

#[test]
fn a_client_that_leaves_while_it_waits_does_not_stop_the_job() {
    let world = World::new();
    world.configure("", &format!("cursor_every = 1\n{}", world.hold_after(2)));
    world.write("a.jsonl", &numbered(0..4));
    world.ensure_daemon();
    let mut waiting = world
        .command(&["run", "--wait"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    world.wait_for("SELECT count(*) FROM items", |items| items >= 1);
    waiting.kill().unwrap();
    waiting.wait().unwrap();
    world.release();
    world.wait_for(
        "SELECT count(*) FROM job_runs WHERE stage = 'index' AND status = 'ok'",
        |runs| runs == 1,
    );
    assert_eq!(world.items(), 4);
    world.msgarc(&["status"]).ok();
}

#[test]
fn stop_drops_the_queued_jobs_and_tells_their_waiters() {
    let world = World::new();
    world.configure("", "cursor_every = 1\nhold_after_records = 2");
    world.write("a.jsonl", &numbered(0..4));
    world.ensure_daemon();
    let running = world
        .command(&["run", "ingest", "--wait"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    world.wait_for("SELECT count(*) FROM items", |items| items == 1);
    let queued = world
        .command(&["run", "index", "--wait"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !world
        .msgarc(&["status"])
        .ok()
        .stdout
        .contains("queued: 1 jobs")
    {
        assert!(Instant::now() < deadline, "the second job was not queued");
        std::thread::sleep(Duration::from_millis(20));
    }
    world.msgarc(&["stop"]).ok();
    let output = queued.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("stopped before the job started"),
        "{stderr}"
    );
    assert_eq!(
        world.count("SELECT count(*) FROM job_runs WHERE stage = 'index'"),
        0
    );
    assert_eq!(world.last_ingest().0, "cancelled");
    let output = running.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        output.status.code(),
        Some(1),
        "a cancelled job is not a success: {stdout}"
    );
    assert!(
        stdout.contains("cancelled"),
        "the waiter of the running job learns that it was stopped: {stdout}"
    );
}

#[cfg(unix)]
#[test]
fn sigterm_stops_the_daemon_like_stop_and_a_killed_daemon_leaves_nothing_in_the_way() {
    let world = World::new();
    world.ensure_daemon();
    let socket = std::path::PathBuf::from(world.control());
    let pid = world.daemon_pid().unwrap();
    assert!(
        std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(
        world.wait_daemon_exit(Duration::from_secs(10)),
        Some(0),
        "SIGTERM is a clean stop"
    );
    assert!(!socket.exists(), "a clean stop removes the socket");
    assert!(world.daemon_log().contains("stop signal received"));

    world.ensure_daemon();
    world.kill_daemon();
    assert!(socket.exists(), "a killed daemon leaves its socket file");
    assert_eq!(
        world.command(&["status"]).output().unwrap().status.code(),
        Some(3),
        "nobody listens on it"
    );
    world.ensure_daemon();
    world.msgarc(&["status"]).ok();
}

#[test]
fn many_clients_at_once_are_all_answered_while_a_job_runs() {
    let world = World::new();
    world.configure("", &format!("cursor_every = 1\n{}", world.hold_after(2)));
    world.write("a.jsonl", &numbered(0..2));
    world.run_queued(&[]).ok();
    world.wait_for("SELECT count(*) FROM items", |items| items == 1);
    let commands: Vec<_> = (0..16).map(|_| world.command(&["status"])).collect();
    let handles: Vec<_> = commands
        .into_iter()
        .map(|mut command| std::thread::spawn(move || command.output().unwrap().status.code()))
        .collect();
    let codes: Vec<Option<i32>> = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect();
    assert!(codes.iter().all(|code| *code == Some(0)), "{codes:?}");
    world.release();
}

#[test]
fn start_shows_why_a_daemon_for_the_same_archive_cannot_start() {
    let world = World::new();
    world.ensure_daemon();
    let other = world
        .command(&["start"])
        .env("MSGARC_CONTROL", format!("{}-2", world.control()))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&other.stderr);
    assert_eq!(other.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("did not start") && stderr.contains("another msgarc process"),
        "{stderr}"
    );
}

#[test]
fn the_daemon_log_holds_no_item_body() {
    let world = World::new();
    let secret = "사적인 대화 본문 7f3a";
    let mut broken = numbered(0..2);
    broken.push(item("3", secret));
    broken.push(format!(
        "{{\"type\": \"item\", \"id\": \"4\", \"text\": \"{secret}\"}}"
    ));
    world.write("a.jsonl", &broken);
    world.msgarc(&["run"]).failed();
    let log = world.daemon_log();
    assert!(log.contains("job ended"), "{log}");
    assert!(!log.contains(secret) && !log.contains("7f3a"), "{log}");
    let plugin_log =
        std::fs::read_to_string(world.data().join("logs").join("plugin-chat-main.log"))
            .unwrap_or_default();
    assert!(!plugin_log.contains(secret), "{plugin_log}");
}
