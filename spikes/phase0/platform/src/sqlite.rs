//! SQLite checks: exclusive-lock WAL (the mode used for a DB on a network share) and an FTS table for old `sqlite3`.

use rusqlite::Connection;

use crate::Result;

pub fn run(op: &str, args: &[String]) -> Result {
    let path = args.first().ok_or("sqlite <op> <db path>")?;
    match op {
        "lock" => lock(path),
        "open" => open(path),
        "make-fts" => make_fts(path),
        _ => Err("sqlite lock|open|make-fts <db path>".into()),
    }
}

fn siblings(path: &str) -> String {
    ["", "-wal", "-shm", "-journal"]
        .iter()
        .filter(|suffix| std::path::Path::new(&format!("{path}{suffix}")).exists())
        .map(|suffix| {
            if suffix.is_empty() {
                "db"
            } else {
                &suffix[1..]
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Opens the DB with an exclusive lock before the first access, switches to WAL, writes, then starts a
/// second process that tries to read while the lock is held.
fn lock(path: &str) -> Result {
    println!("sqlite_version={}", rusqlite::version());
    let conn = Connection::open(path)?;
    let locking: String = conn.query_row("PRAGMA locking_mode=EXCLUSIVE", [], |r| r.get(0))?;
    let journal: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
    println!("locking_mode={locking} journal_mode={journal}");
    conn.execute_batch("CREATE TABLE IF NOT EXISTS t(id INTEGER PRIMARY KEY, body TEXT)")?;
    for i in 0..1000 {
        conn.execute("INSERT INTO t(body) VALUES (?1)", [format!("주간회의 {i}")])?;
    }
    let count: i64 = conn.query_row("SELECT count(*) FROM t", [], |r| r.get(0))?;
    println!("rows={count}");
    println!("files_while_open={}", siblings(path));
    let second = std::process::Command::new(std::env::current_exe()?)
        .args(["sqlite", "open", path])
        .output()?;
    println!(
        "second_process={}",
        String::from_utf8_lossy(&second.stdout).trim()
    );
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
    drop(conn);
    println!("files_after_close={}", siblings(path));
    let after = std::process::Command::new(std::env::current_exe()?)
        .args(["sqlite", "open", path])
        .output()?;
    println!(
        "after_close={}",
        String::from_utf8_lossy(&after.stdout).trim()
    );
    Ok(())
}

fn open(path: &str) -> Result {
    let outcome = Connection::open(path).and_then(|conn| {
        conn.busy_timeout(std::time::Duration::from_millis(300))?;
        conn.query_row("SELECT count(*) FROM t", [], |r| r.get::<_, i64>(0))
    });
    match outcome {
        Ok(count) => println!("read ok, rows={count}"),
        Err(e) => println!("refused: {e}"),
    }
    Ok(())
}

/// Creates a plain table, a view and a contentless-delete FTS5 table, to open with an older `sqlite3`.
fn make_fts(path: &str) -> Result {
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "CREATE TABLE items(id INTEGER PRIMARY KEY, sender TEXT, body TEXT);
         CREATE VIEW v_items AS SELECT id, sender, body FROM items;
         CREATE VIRTUAL TABLE items_fts USING fts5(body, content='', contentless_delete=1);
         INSERT INTO items(id, sender, body) VALUES (1, 'kim', '주간회의 일정 공유');
         INSERT INTO items_fts(rowid, body) VALUES (1, '주간 간회 회의 일정 공유');",
    )?;
    println!("created with sqlite {}", rusqlite::version());
    Ok(())
}
