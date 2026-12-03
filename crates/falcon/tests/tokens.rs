#![cfg(feature = "core")]
use rusqlite::Connection;
use std::{fs, process::Command};
use tempfile::tempdir;

#[test]
fn tokens_reports_full_price_and_filters_by_agent_and_dates() {
    let tmp = tempdir().unwrap();
    fs::write(
        tmp.path().join("falcon.toml"),
        "database = 'falcon.db'\nagents_dir = 'agents'\n",
    )
    .unwrap();
    let db = Connection::open(tmp.path().join("falcon.db")).unwrap();
    db.execute_batch("CREATE TABLE ledger (turn_id INTEGER, agent TEXT, ts TEXT, input INTEGER, cache_read INTEGER, cache_write INTEGER, output INTEGER);
      INSERT INTO ledger VALUES (1,'alpha','2026-01-02T10:00:00Z',100,70,20,10),(1,'alpha','2026-01-02T10:00:01Z',50,30,0,5),(2,'alpha','2026-01-03T10:00:00Z',200,100,50,20),(3,'beta','2026-01-02T10:00:00Z',300,250,10,30);").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(tmp.path())
        .args([
            "tokens",
            "--agent",
            "alpha",
            "--from",
            "2026-01-02",
            "--to",
            "2026-01-02",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("turn\t1\t150\t100\t20\t15"), "{stdout}");
    assert!(
        stdout.contains("agent\talpha\t150\t100\t20\t15"),
        "{stdout}"
    );
    assert!(
        stdout.contains("day\t2026-01-02\t150\t100\t20\t15"),
        "{stdout}"
    );
    assert!(!stdout.contains("beta"));
    assert!(!stdout.contains("2026-01-03"));
    let all = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(tmp.path())
        .arg("tokens")
        .output()
        .unwrap();
    let all = String::from_utf8(all.stdout).unwrap();
    assert!(all.contains("agent\talpha\t350\t200\t70\t35"), "{all}");
    assert!(all.contains("day\t2026-01-02\t450\t350\t30\t45"), "{all}");
    let bad = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(tmp.path())
        .args(["tokens", "--from", "2026-02-30"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
}

#[test]
fn unknown_cache_write_is_not_reported_as_zero() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("falcon.toml"), "database = 'falcon.db'\n").unwrap();
    let db = Connection::open(tmp.path().join("falcon.db")).unwrap();
    db.execute_batch("CREATE TABLE ledger (turn_id INTEGER, agent TEXT, ts TEXT, input INTEGER, cache_read INTEGER, cache_write INTEGER, cache_write_reported INTEGER, output INTEGER);
      INSERT INTO ledger VALUES (1,'alpha','2026-01-02T10:00:00Z',100,70,0,0,10),(1,'alpha','2026-01-02T10:00:01Z',50,30,20,1,5);").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(tmp.path())
        .arg("tokens")
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("turn\t1\t150\t100\tunknown\t15"), "{text}");
}

#[test]
fn tokens_without_database_returns_empty_report_without_creating_database() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("falcon.toml"), "database='new.db'\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(tmp.path())
        .arg("tokens")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "group\tkey\tinput\tcache_read\tcache_write\toutput\n"
    );
    assert!(!tmp.path().join("new.db").exists());
}
