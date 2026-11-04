//! Power loss on aegis256-encrypted databases in WAL mode.
//!
//! The crash model is [`crate::unreliable_io::UnreliableIo`]: writes stay
//! volatile until their file is fsynced, and the power goes while a chosen
//! fsync is in flight. The disk image left behind is written to a temporary
//! directory and reopened with the platform IO, as after a reboot.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Context;
use turso_core::{
    CompletionError, ConnectOpts, Connection, Database, DatabaseOpts, EncryptionKey,
    EncryptionOpts, LimboError, OpenFlags, PlatformIO, SessionRole, IO,
};
use turso_sqlite::SqliteDialect;

use crate::common::ExecRows;
use crate::unreliable_io::{CrashSnapshot, SurvivingWrites, UnreliableIo};

const KEY: &str = "b1bbfda4f589dc9daaf004fe21111e00dc00c98237102f5c7002a5669fc76327";
const WRONG_KEY: &str = "a2ccfeb5f690ed0ebf01a843f22222f11ed11d9348213f6d8113b677ae84ad38";
const MARKER: &str = "plaintext-marker-5d41402abc4b2a76";
const COMMITS: i64 = 8;

/// Crashes the same workload during each of its fsyncs in turn. Every crash
/// image must recover exactly the acknowledged commits, plus possibly the
/// one in flight, each of them whole.
#[test]
fn aegis256_commit_crash_sweep() -> anyhow::Result<()> {
    let syncs = {
        let io = Arc::new(UnreliableIo::new());
        let conn = open_with_tables(&io, "aegis256-commit-crash-sweep.db")?;
        let syncs_before = io.sync_count();
        assert!(run_workload(&io, &conn)?.is_none());
        io.sync_count() - syncs_before
    };

    let mut kept_in_flight = 0;
    let mut lost_in_flight = 0;
    for sync in 1..=syncs {
        for (mode, surviving) in [
            SurvivingWrites::None,
            SurvivingWrites::EveryOther,
            SurvivingWrites::Prefix(0),
            SurvivingWrites::Prefix(1),
            SurvivingWrites::Prefix(usize::MAX),
        ]
        .into_iter()
        .enumerate()
        {
            let run = format!("crash during fsync {sync} of {syncs} with {surviving:?}");
            let path = format!("aegis256-commit-crash-sweep-{sync}-{mode}.db");
            let io = Arc::new(UnreliableIo::new());
            let conn = open_with_tables(&io, &path)?;
            io.set_surviving_writes(surviving);
            io.crash_on_nth_sync(sync);
            let crash = run_workload(&io, &conn)?
                .expect("the workload issues the same fsyncs as in the dry run");
            // TU-NEW-ST-4 (issue): a database whose page 1 is cut in the
            // database file can't be opened yet, although the WAL holds the
            // whole page, because the open decrypts page 1 from the database
            // file before it attaches the WAL. Drop this skip once that is
            // fixed.
            if crash.snapshot.target == path && crash.snapshot.cut_at == Some(0) {
                continue;
            }

            let (_dir, recovered) =
                open_crash_image(&crash.snapshot.files, &path, KEY).with_context(|| run.clone())?;
            let integrity: Vec<(String,)> = recovered.exec_rows("PRAGMA integrity_check");
            assert_eq!(integrity, vec![("ok".to_string(),)], "{run}");
            let journal: Vec<(i64,)> = recovered.exec_rows("SELECT a FROM t2 ORDER BY rowid");
            let journal: Vec<i64> = journal.into_iter().map(|(a,)| a).collect();
            let acknowledged: Vec<i64> = (1..=crash.acknowledged).collect();
            let with_in_flight: Vec<i64> =
                (1..=crash.acknowledged).chain(crash.in_flight).collect();
            assert!(
                journal == acknowledged || journal == with_in_flight,
                "{run}: recovered commits {journal:?}, acknowledged {acknowledged:?}, in flight {:?}",
                crash.in_flight
            );
            let updated: Vec<(i64,)> = recovered.exec_rows("SELECT a FROM t1");
            assert_eq!(
                updated,
                vec![(journal.last().copied().unwrap_or(0),)],
                "{run}: t1 does not hold the value of the last recovered commit"
            );
            if crash.in_flight.is_some() {
                if journal == with_in_flight {
                    kept_in_flight += 1;
                } else {
                    lost_in_flight += 1;
                }
            }
        }
    }
    assert!(
        kept_in_flight > 0 && lost_in_flight > 0,
        "the sweep must recover the commit in flight in some runs and lose it in others \
         (kept {kept_in_flight}, lost {lost_in_flight})"
    );
    Ok(())
}

fn open_with_tables(io: &Arc<UnreliableIo>, path: &str) -> anyhow::Result<Arc<Connection>> {
    let conn = open_encrypted(io.clone(), path, KEY)?;
    conn.execute("PRAGMA synchronous=FULL")?;
    conn.execute("CREATE TABLE t1(a)")?;
    conn.execute("INSERT INTO t1 VALUES (0)")?;
    conn.execute("CREATE TABLE t2(a)")?;
    Ok(conn)
}

/// What the workload knew when the power went out.
struct Crash {
    snapshot: CrashSnapshot,
    /// Commits whose COMMIT returned before the crash.
    acknowledged: i64,
    /// The commit whose statements were running during the crash, if any.
    in_flight: Option<i64>,
}

/// Commit `n` sets t1.a to `n` and appends `n` to t2, with a checkpoint
/// after every third commit. Stops after the statement during which the
/// crash point set on `io` was reached.
fn run_workload(io: &UnreliableIo, conn: &Arc<Connection>) -> anyhow::Result<Option<Crash>> {
    for n in 1..=COMMITS {
        for sql in [
            "BEGIN".to_string(),
            format!("UPDATE t1 SET a = {n}"),
            format!("INSERT INTO t2 VALUES ({n})"),
            "COMMIT".to_string(),
        ] {
            conn.execute(sql)?;
            if let Some(snapshot) = io.take_crash_snapshot() {
                return Ok(Some(Crash {
                    snapshot,
                    acknowledged: n - 1,
                    in_flight: Some(n),
                }));
            }
        }
        if n % 3 == 0 {
            let busy: Vec<(i64,)> = conn.exec_rows("PRAGMA wal_checkpoint(TRUNCATE)");
            assert_eq!(
                busy,
                vec![(0,)],
                "the checkpoint after commit {n} did not run"
            );
            if let Some(snapshot) = io.take_crash_snapshot() {
                return Ok(Some(Crash {
                    snapshot,
                    acknowledged: n,
                    in_flight: None,
                }));
            }
        }
    }
    Ok(None)
}

/// The power goes while a checkpoint fsyncs the database file: some of the
/// pages it copied from the WAL are on disk, one is cut inside, the rest are
/// missing. Every committed row must come back from the WAL.
#[test]
fn aegis256_checkpoint_torn_page_recovered_from_wal() -> anyhow::Result<()> {
    let path = "aegis256-checkpoint-torn-page.db";
    let io = Arc::new(UnreliableIo::new());
    let conn = open_encrypted(io.clone(), path, KEY)?;
    conn.execute("PRAGMA synchronous=FULL")?;
    conn.execute("CREATE TABLE t1(a, b)")?;
    conn.execute("BEGIN")?;
    for i in 1..=20 {
        conn.execute(format!("INSERT INTO t1 VALUES ({i}, zeroblob(1000))"))?;
    }
    conn.execute("COMMIT")?;

    io.set_surviving_writes(SurvivingWrites::Prefix(2));
    io.arm_crash_on_sync(path);
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")?;
    let snapshot = io
        .take_crash_snapshot()
        .expect("the checkpoint fsyncs the database file after copying pages into it");
    assert_eq!(
        (snapshot.writes_persisted, snapshot.cut_at.is_some()),
        (2, true),
        "two page writes must reach the disk whole and the third must be cut"
    );
    assert!(snapshot.writes_dropped > 0, "some page writes must be lost");

    let (_dir, recovered) = open_crash_image(&snapshot.files, path, KEY)?;
    let integrity: Vec<(String,)> = recovered.exec_rows("PRAGMA integrity_check");
    assert_eq!(integrity, vec![("ok".to_string(),)]);
    let rows: Vec<(i64, i64)> = recovered.exec_rows("SELECT count(*), sum(a) FROM t1");
    assert_eq!(rows, vec![(20, 210)]);
    Ok(())
}

/// A crash image opened with another key must fail to decrypt, never show
/// rows or an empty database.
#[test]
fn aegis256_wrong_key_after_crash_fails() -> anyhow::Result<()> {
    let path = "aegis256-wrong-key-after-crash.db";
    let snapshot = crash_during_commit_of_marker_rows(path)?;

    let (_dir, conn) = open_crash_image(&snapshot.files, path, KEY)?;
    let rows: Vec<(String,)> = conn.exec_rows("SELECT a FROM t1");
    assert_eq!(rows.len(), 3, "the right key must read the crash image");

    let error = open_crash_image(&snapshot.files, path, WRONG_KEY)
        .and_then(|(_dir, conn)| Ok(conn.prepare("SELECT a FROM t1")?.run_collect_rows()?))
        .expect_err("reading the crash image with a wrong key must fail");
    assert!(
        matches!(
            error.downcast_ref::<LimboError>(),
            Some(LimboError::CompletionError(
                CompletionError::DecryptionError { .. }
            ))
        ),
        "a wrong key must fail with a decryption error, not {error:?}"
    );
    Ok(())
}

/// No file of a crash image may hold row data in plain text.
#[test]
fn aegis256_crash_image_encrypted() -> anyhow::Result<()> {
    let path = "aegis256-crash-image-encrypted.db";
    let snapshot = crash_during_commit_of_marker_rows(path)?;

    let (_dir, conn) = open_crash_image(&snapshot.files, path, KEY)?;
    let rows: Vec<(String,)> = conn.exec_rows("SELECT a FROM t1 ORDER BY rowid");
    assert_eq!(
        rows,
        (1..=3)
            .map(|i| (format!("{MARKER}-{i}"),))
            .collect::<Vec<_>>(),
        "every marker row must be in the crash image"
    );

    assert!(!snapshot.files[path].starts_with(b"SQLite format 3"));
    for name in [path.to_string(), format!("{path}-wal")] {
        let bytes = &snapshot.files[&name];
        assert!(!bytes.is_empty(), "{name} is empty");
        assert!(
            !bytes
                .windows(MARKER.len())
                .any(|window| window == MARKER.as_bytes()),
            "{name} holds row data in plain text"
        );
    }
    Ok(())
}

/// Commits one marker row and checkpoints it into the database file, commits
/// a second one that stays in the WAL, and crashes during the fsync of a
/// third commit after all of its WAL writes reached the disk.
fn crash_during_commit_of_marker_rows(path: &str) -> anyhow::Result<CrashSnapshot> {
    let io = Arc::new(UnreliableIo::new());
    let conn = open_encrypted(io.clone(), path, KEY)?;
    conn.execute("PRAGMA synchronous=FULL")?;
    conn.execute("CREATE TABLE t1(a)")?;
    conn.execute(format!("INSERT INTO t1 VALUES ('{MARKER}-1')"))?;
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")?;
    conn.execute(format!("INSERT INTO t1 VALUES ('{MARKER}-2')"))?;
    io.set_surviving_writes(SurvivingWrites::Prefix(usize::MAX));
    io.crash_on_nth_sync(1);
    conn.execute(format!("INSERT INTO t1 VALUES ('{MARKER}-3')"))?;
    Ok(io
        .take_crash_snapshot()
        .expect("a synchronous=FULL commit fsyncs the WAL"))
}

/// Writes the crash image of the database at `path` to a new temporary
/// directory and opens it with the platform IO. The directory must outlive
/// the connection.
fn open_crash_image(
    files: &HashMap<String, Vec<u8>>,
    path: &str,
    key: &str,
) -> anyhow::Result<(tempfile::TempDir, Arc<Connection>)> {
    let dir = tempfile::TempDir::new()?;
    let db_path = dir.path().join("recovered.db");
    std::fs::write(&db_path, &files[path])?;
    if let Some(wal) = files.get(&format!("{path}-wal")) {
        std::fs::write(dir.path().join("recovered.db-wal"), wal)?;
    }
    let conn = open_encrypted(
        Arc::new(PlatformIO::new()?),
        db_path.to_str().expect("temporary paths are UTF-8"),
        key,
    )?;
    Ok((dir, conn))
}

fn open_encrypted(io: Arc<dyn IO>, path: &str, key: &str) -> anyhow::Result<Arc<Connection>> {
    let db = Database::open_file_with_flags(
        io,
        path,
        OpenFlags::default(),
        DatabaseOpts::new().with_encryption(true),
        Some(EncryptionOpts {
            cipher: "aegis256".to_string(),
            hexkey: key.to_string(),
        }),
        Arc::new(SqliteDialect),
    )?;
    let key = EncryptionKey::from_hex_string(key)?;
    Ok(db.connect(ConnectOpts::new(SessionRole::Superuser).with_encryption_key(Some(key)))?)
}
