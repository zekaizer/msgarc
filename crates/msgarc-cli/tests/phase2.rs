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
    ] {
        let output = world.command(args).output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(3), "{args:?}: {stderr}");
        assert!(stderr.contains("not running"), "{args:?}: {stderr}");
    }
    // Commands that work without the daemon.
    world.msgarc(&["plugin", "list"]).ok();
    world.msgarc(&["search", "회의"]).ok();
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
    let sources = world.source(
        "chat-main",
        "",
        "cursor_every = 1\nstall_after_records = 4\nstall_seconds = 3",
    );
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
fn r14_run_returns_at_once_and_the_job_is_recorded() {
    let world = World::new();
    world.configure(
        "",
        "cursor_every = 1\nstall_after_records = 1\nstall_seconds = 3",
    );
    world.write("a.jsonl", &numbered(0..2));
    world.ensure_daemon();
    let asked = Instant::now();
    let run = world.run_queued(&[]).ok();
    assert!(
        asked.elapsed() < Duration::from_secs(2),
        "run waited for the job"
    );
    assert_eq!(run.stdout.trim(), "queued");
    world.wait_for(
        "SELECT count(*) FROM job_runs WHERE stage = 'ingest' AND trigger = 'cli'",
        |runs| runs == 1,
    );
    assert!(
        asked.elapsed() < Duration::from_secs(2),
        "the record appears while the job runs"
    );
    world.wait_for(
        "SELECT count(*) FROM job_runs WHERE stage = 'index' AND status = 'ok'",
        |runs| runs == 1,
    );
    assert_eq!(world.items(), 2);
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
    assert!(
        asked.elapsed() < Duration::from_secs(10),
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

#[test]
fn r11_a_scheduled_time_runs_its_stages_without_a_command() {
    let world = World::new();
    let at = local_time_in(6);
    let sources = world.source("chat-main", "", "");
    world.configure_raw(&format!(
        "[[schedule]]\nname = 'soon'\nat = ['{at}']\nstages = ['ingest', 'index', 'embed']\n\n{sources}"
    ));
    world.write("a.jsonl", &numbered(0..3));
    let started = Instant::now();
    world.ensure_daemon();
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the daemon must register the entry before {at}"
    );
    assert_eq!(
        world.count("SELECT count(*) FROM job_runs"),
        0,
        "a new entry waits for its time"
    );

    world.wait_for("SELECT count(*) FROM job_runs WHERE stage = 'index' AND trigger = 'schedule' AND status = 'ok'", |runs| runs == 1);
    assert_eq!(
        world.count("SELECT count(*) FROM job_runs WHERE trigger != 'schedule'"),
        0
    );
    assert_eq!(world.items(), 3);
    assert_eq!(
        world
            .msgarc(&["search", "메시지"])
            .ok()
            .stdout
            .lines()
            .count(),
        3
    );
    assert!(
        world
            .msgarc(&["status"])
            .ok()
            .stdout
            .contains("last: index ok (schedule)")
    );
}

#[test]
fn r16_a_time_missed_while_the_daemon_was_down_runs_once_at_the_next_start() {
    let world = World::new();
    let at = local_time_in(4);
    let sources = world.source("chat-main", "", "");
    world.configure_raw(&format!(
        "[[schedule]]\nname = 'soon'\nat = ['{at}']\nstages = ['ingest', 'index']\n\n{sources}"
    ));
    world.write("a.jsonl", &numbered(0..2));
    let started = Instant::now();
    world.ensure_daemon();
    world.stop_daemon();
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the daemon must be down before {at}"
    );

    // The scheduled time passes while no daemon runs.
    std::thread::sleep(
        Duration::from_secs(5).saturating_sub(started.elapsed()) + Duration::from_secs(1),
    );
    assert_eq!(world.count("SELECT count(*) FROM job_runs"), 0);
    world.ensure_daemon();
    world.wait_for("SELECT count(*) FROM job_runs WHERE stage = 'index' AND trigger = 'catchup' AND status = 'ok'", |runs| runs == 1);
    assert_eq!(world.items(), 2);
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(
        world.count("SELECT count(*) FROM job_runs WHERE stage = 'ingest'"),
        1,
        "caught up once"
    );
}

#[test]
fn a_schedule_entry_with_only_embed_runs_nothing() {
    let world = World::new();
    let at = local_time_in(2);
    let sources = world.source("chat-main", "", "");
    world.configure_raw(&format!(
        "[[schedule]]\nname = 'vectors'\nat = ['{at}']\nstages = ['embed']\n\n{sources}"
    ));
    world.write("a.jsonl", &numbered(0..2));
    world.ensure_daemon();
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(
        world.count("SELECT count(*) FROM job_runs"),
        0,
        "embed is not built, so the entry has nothing to run"
    );
    let status = world.msgarc(&["status"]).ok().stdout;
    assert!(!status.contains("next: vectors"), "{status}");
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

/// Sends one raw line to the daemon of `world` and returns the first answer line.
fn raw_request(world: &World, line: &str) -> String {
    use msgarc_core::platform::control;
    let mut client =
        control::connect(&control::address_from(&world.control())).expect("the daemon answers");
    client.send(line).unwrap();
    client.read_line().unwrap().expect("an answer")
}

#[test]
fn a_request_the_daemon_cannot_read_gets_an_error_answer() {
    let world = World::new();
    world.ensure_daemon();
    for line in [
        "",
        "not json",
        r#"{"op": "delete_everything"}"#,
        r#"{"op": "run", "stages": ["embed"]}"#,
        "[1, 2]",
    ] {
        let answer: serde_json::Value = serde_json::from_str(&raw_request(&world, line)).unwrap();
        assert_eq!(answer["ok"], false, "{line:?}: {answer}");
        assert_eq!(answer["error"]["code"], "bad_request", "{line:?}: {answer}");
    }
    world.msgarc(&["status"]).ok();
}

#[test]
fn a_client_that_leaves_while_it_waits_does_not_stop_the_job() {
    let world = World::new();
    world.configure(
        "",
        "cursor_every = 1\nstall_after_records = 2\nstall_seconds = 2",
    );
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
    world.configure(
        "",
        "cursor_every = 1\nstall_after_records = 2\nstall_seconds = 30",
    );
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

#[test]
fn stop_during_the_index_stage_cancels_it_between_batches() {
    const ITEMS: usize = 30_000;
    let world = World::new();
    world.write("a.jsonl", &numbered(0..ITEMS));
    world.msgarc(&["run", "ingest"]).ok();
    world.run_queued(&["index"]).ok();
    world.wait_for(
        "SELECT count(*) FROM items WHERE fts_version IS NOT NULL",
        |indexed| indexed > 0,
    );
    world.msgarc(&["stop"]).ok();
    let indexed = world.count("SELECT count(*) FROM items WHERE fts_version IS NOT NULL");
    assert!(
        indexed < ITEMS as i64,
        "the stage finished before it could be stopped"
    );
    assert_eq!(indexed % 1000, 0);
    let (status, error): (String, Option<String>) = world
        .db()
        .query_row(
            "SELECT status, error FROM job_runs WHERE stage = 'index'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        (status.as_str(), error.as_deref()),
        ("cancelled", Some("cancelled"))
    );

    world.msgarc(&["run", "index"]).ok();
    assert_eq!(
        world.count("SELECT count(*) FROM items WHERE fts_version IS NULL"),
        0
    );
    assert_eq!(
        world
            .msgarc(&["search", "번호12345"])
            .ok()
            .stdout
            .lines()
            .count(),
        1
    );
}

#[test]
fn a_failed_scheduled_run_is_tried_again_after_the_retry_wait() {
    let world = World::new();
    let at = local_time_in(2);
    let sources = world.source("chat-main", "", "fail_after_records = 0");
    world.configure_raw(&format!(
        "[[schedule]]\nname = 'soon'\nat = ['{at}']\nstages = ['ingest']\nretry_after_minutes = 0.05\n\n{sources}"
    ));
    world.write("a.jsonl", &numbered(0..1));
    world.ensure_daemon();
    world.wait_for(
        "SELECT count(*) FROM job_runs WHERE trigger = 'schedule' AND status = 'failed'",
        |runs| runs == 2,
    );
    let started: Vec<i64> = world
        .db()
        .prepare("SELECT started_at FROM job_runs ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    assert!(
        started[1] - started[0] >= 3_000,
        "the second attempt waited for the retry: {started:?}"
    );
    let state: (Option<i64>, i64) = world
        .db()
        .query_row(
            "SELECT done_due_at, last_attempt_at FROM schedule_state WHERE entry = 'soon'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(
        state.0.unwrap() < started[0],
        "the failed time is not marked as done"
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
    world.configure(
        "",
        "cursor_every = 1\nstall_after_records = 2\nstall_seconds = 2",
    );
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
