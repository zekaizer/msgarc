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
        "{DESCRIBE}{}{}print(json.dumps({{\"type\": \"cursor\", \"value\": 2}}), flush=True)\nif os.path.exists({flag:?}):\n    open({pid:?}, \"w\").write(str(os.getpid()))\n    time.sleep(120)\n{}{}print(json.dumps({{\"type\": \"done\"}}))\n",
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
    while !pid_file.exists() {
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
