//! A test IO that simulates unreliable storage: the bytes actually on disk
//! can lag behind what the process has written.
//!
//! Real storage only guarantees a write after an fsync of its file; until
//! then the write sits in the OS page cache and may or may not reach the
//! platter. This module tracks that gap for every file: reads and the live
//! database always see all writes (the page-cache view), but each write
//! stays volatile until the next fsync of its file promotes it to durable.
//!
//! A test can then materialize the disk image each kind of failure leaves
//! behind:
//!
//! - Process crash: the OS and its page cache survive, so no write is lost.
//!   Just reopen the database on the same [`UnreliableIo`].
//! - Power loss or kernel crash, strictest outcome: only fsync-acknowledged
//!   bytes survive; every unsynced write is lost.
//!   [`UnreliableIo::durable_files`] returns that image for every file.
//! - Power loss during a specific file's fsync, with torn writeback: arm it
//!   with [`UnreliableIo::arm_crash_on_sync`] and collect
//!   [`UnreliableIo::take_crash_snapshot`]. An arbitrary (alternating)
//!   subset of the target file's unsynced writes survives and all other
//!   files keep only their durable bytes — also a legal outcome, because
//!   the kernel may write back some dirty pages while others never reach
//!   the platter.
//! - Power loss during the nth fsync from now, whichever file it syncs:
//!   [`UnreliableIo::crash_on_nth_sync`]. [`UnreliableIo::sync_count`] tells
//!   how many fsyncs a workload issues, so a test can crash at each in turn.
//!
//! [`UnreliableIo::set_surviving_writes`] chooses which of the crash-target
//! file's unsynced writes survive; see [`SurvivingWrites`]. The process keeps
//! running after the crash point, so a test notices it by polling
//! [`UnreliableIo::take_crash_snapshot`].
//!
//! To reopen a database on a materialized post-crash image, write each
//! file's bytes to disk and open with the regular platform IO.
//! [`UnreliableIo::crash_now_and_recover`] does this for the strictest outcome.
//!
//! [`UnreliableIo::fail_next_sync`] makes an fsync fail, as a disk that
//! cannot write back the dirty pages makes it, reported either way an IO
//! backend can report it (see [`SyncFailure`]).
//!
//! Other kinds of storage misbehavior tests need — injected write or fsync
//! errors, reordered writeback — belong in this module too.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use turso_core::{
    io::FileSyncType, Buffer, Clock, Completion, CompletionError, ConnectOpts, Connection,
    Database, File, LimboError, MonotonicInstant, OpenFlags, PlatformIO, SessionRole,
    WallClockInstant, IO,
};
use turso_sqlite::SqliteDialect;

/// How a failed fsync reaches the caller.
#[derive(Clone, Copy, Debug)]
pub enum SyncFailure {
    /// `File::sync` returns the error, as `UnixIO` and `WindowsIO` do.
    Returned,
    /// `File::sync` accepts the fsync and its completion fails, as `UringIO`
    /// reports a failed fsync.
    Completed,
}

/// Which of the crash-target file's unsynced writes reach the disk at the
/// simulated power loss. Writes are counted in submission order from 0.
#[derive(Clone, Copy, Debug)]
pub enum SurvivingWrites {
    /// No unsynced write or truncate survives.
    None,
    /// Writes 0, 2, 4, ... survive; truncates are lost.
    EveryOther,
    /// Writes `0..k` survive whole, together with the truncates issued among
    /// them. Write `k` survives up to the first 512-byte boundary of the file
    /// strictly inside it; a write that crosses no such boundary lies within
    /// one sector, which the disk writes whole, so it survives whole. Later
    /// writes and truncates are lost. `Prefix(usize::MAX)` keeps everything:
    /// the data reached the disk but the fsync never returned.
    Prefix(usize),
}

const SECTOR_SIZE: usize = 512;

/// A single not-yet-durable file mutation.
enum UnsyncedOp {
    Write { pos: usize, data: Vec<u8> },
    Truncate { len: usize },
}

impl UnsyncedOp {
    fn apply(&self, image: &mut Vec<u8>) {
        match self {
            UnsyncedOp::Write { pos, data } => write_at(image, *pos, data),
            UnsyncedOp::Truncate { len } => {
                image.resize(*len, 0);
            }
        }
    }
}

#[derive(Default)]
struct FileShadow {
    /// Bytes guaranteed to be on stable storage (covered by an fsync).
    durable: Vec<u8>,
    /// Writes/truncates issued since the last fsync, in submission order.
    unsynced: Vec<UnsyncedOp>,
    io_counts: FileIoCounts,
}

/// How many calls that change a file, and how many fsyncs, it has received.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileIoCounts {
    /// `pwrite`, `pwritev` and `truncate` calls.
    pub writes: usize,
    pub syncs: usize,
}

impl FileShadow {
    fn promote_all(&mut self) {
        for op in self.unsynced.drain(..) {
            op.apply(&mut self.durable);
        }
    }
}

/// The captured post-crash disk state.
pub struct CrashSnapshot {
    /// Per-file disk image at the crash point.
    pub files: HashMap<String, Vec<u8>>,
    /// The crash-target file: the one whose fsync was in flight.
    pub target: String,
    /// Unsynced writes to the crash-target file that made it to disk whole.
    pub writes_persisted: usize,
    /// File offset of the unsynced write to the crash-target file that made
    /// it to disk only up to a sector boundary inside it, if any. At most one
    /// write is cut.
    pub cut_at: Option<usize>,
    /// Unsynced writes to the crash-target file that were lost.
    pub writes_dropped: usize,
}

/// The fsync during which the simulated power loss happens.
enum CrashPoint {
    /// The next fsync of this file that has pending (unsynced) writes.
    NextSyncWithWritesOf(String),
    /// The fsync with this number, counting every fsync of every file from 1.
    SyncNumber(usize),
}

struct UnreliableIoState {
    files: Mutex<HashMap<String, Arc<Mutex<FileShadow>>>>,
    crash_point: Mutex<Option<CrashPoint>>,
    surviving_writes: Mutex<SurvivingWrites>,
    syncs: AtomicUsize,
    snapshot: Mutex<Option<CrashSnapshot>>,
    /// When set, the next fsync of this file fails this way.
    failing_sync: Mutex<Option<(String, SyncFailure)>>,
}

impl UnreliableIoState {
    /// Builds the post-crash disk image: durable bytes everywhere, plus the
    /// unsynced writes to the crash-target file that the chosen
    /// [`SurvivingWrites`] keeps, and none of the unsynced writes to any
    /// other file.
    fn build_crash_snapshot(&self, crash_path: &str) -> CrashSnapshot {
        let surviving = *self.surviving_writes.lock().unwrap();
        let files = self.files.lock().unwrap();
        let mut images = HashMap::new();
        let mut persisted = 0usize;
        let mut cut_at = None;
        let mut dropped = 0usize;
        for (path, shadow) in files.iter() {
            let shadow = shadow.lock().unwrap();
            let mut image = shadow.durable.clone();
            if path == crash_path {
                let mut write_idx = 0usize;
                for op in &shadow.unsynced {
                    match op {
                        UnsyncedOp::Truncate { .. } => {
                            if matches!(surviving, SurvivingWrites::Prefix(k) if write_idx <= k) {
                                op.apply(&mut image);
                            }
                        }
                        UnsyncedOp::Write { pos, data } => {
                            match surviving.surviving_len(write_idx, *pos, data.len()) {
                                0 => dropped += 1,
                                len if len == data.len() => {
                                    op.apply(&mut image);
                                    persisted += 1;
                                }
                                len => {
                                    write_at(&mut image, *pos, &data[..len]);
                                    cut_at = Some(*pos);
                                }
                            }
                            write_idx += 1;
                        }
                    }
                }
            }
            images.insert(path.clone(), image);
        }
        CrashSnapshot {
            files: images,
            target: crash_path.to_string(),
            writes_persisted: persisted,
            cut_at,
            writes_dropped: dropped,
        }
    }
}

impl SurvivingWrites {
    /// How many leading bytes of the unsynced write number `write_idx`, of
    /// `len` bytes at file offset `pos`, reach the disk.
    fn surviving_len(self, write_idx: usize, pos: usize, len: usize) -> usize {
        match self {
            SurvivingWrites::None => 0,
            SurvivingWrites::EveryOther if write_idx % 2 == 0 => len,
            SurvivingWrites::EveryOther => 0,
            SurvivingWrites::Prefix(k) if write_idx < k => len,
            SurvivingWrites::Prefix(k) if write_idx == k => {
                let first_boundary = (pos / SECTOR_SIZE + 1) * SECTOR_SIZE;
                if first_boundary < pos + len {
                    first_boundary - pos
                } else {
                    len
                }
            }
            SurvivingWrites::Prefix(_) => 0,
        }
    }
}

fn write_at(image: &mut Vec<u8>, pos: usize, data: &[u8]) {
    let end = pos + data.len();
    if image.len() < end {
        image.resize(end, 0);
    }
    image[pos..end].copy_from_slice(data);
}

pub struct UnreliableIo {
    inner: Arc<dyn IO>,
    state: Arc<UnreliableIoState>,
}

impl Default for UnreliableIo {
    fn default() -> Self {
        Self::new()
    }
}

impl UnreliableIo {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(turso_core::MemoryIO::new()),
            state: Arc::new(UnreliableIoState {
                files: Mutex::new(HashMap::new()),
                crash_point: Mutex::new(None),
                surviving_writes: Mutex::new(SurvivingWrites::EveryOther),
                syncs: AtomicUsize::new(0),
                snapshot: Mutex::new(None),
                failing_sync: Mutex::new(None),
            }),
        }
    }

    /// Settle: pretend everything written so far reached stable storage
    /// (baseline state before the scenario under test).
    pub fn mark_all_durable(&self) {
        for shadow in self.state.files.lock().unwrap().values() {
            shadow.lock().unwrap().promote_all();
        }
    }

    /// Arm the power-loss trigger: the next fsync of `path` that has
    /// pending (unsynced) writes captures the crash snapshot.
    pub fn arm_crash_on_sync(&self, path: &str) {
        *self.state.crash_point.lock().unwrap() =
            Some(CrashPoint::NextSyncWithWritesOf(path.to_string()));
    }

    /// The power loss happens during the `n`th fsync from now, counting from
    /// 1, whichever file it syncs and whether or not that file has unsynced
    /// writes.
    pub fn crash_on_nth_sync(&self, n: usize) {
        assert!(n >= 1, "fsyncs are counted from 1");
        *self.state.crash_point.lock().unwrap() =
            Some(CrashPoint::SyncNumber(self.sync_count() + n));
    }

    /// Chooses which of the crash-target file's unsynced writes survive the
    /// power loss. The default is [`SurvivingWrites::EveryOther`].
    pub fn set_surviving_writes(&self, surviving: SurvivingWrites) {
        *self.state.surviving_writes.lock().unwrap() = surviving;
    }

    /// Number of fsyncs issued so far, of every file.
    pub fn sync_count(&self) -> usize {
        self.state.syncs.load(Ordering::SeqCst)
    }

    /// The next fsync of `path` fails, reported as `failure` says. Its
    /// unsynced writes stay unsynced.
    pub fn fail_next_sync(&self, path: &str, failure: SyncFailure) {
        *self.state.failing_sync.lock().unwrap() = Some((path.to_string(), failure));
    }

    pub fn take_crash_snapshot(&self) -> Option<CrashSnapshot> {
        self.state.snapshot.lock().unwrap().take()
    }

    /// Simulates a power loss at this exact moment (every unsynced write in every
    /// file is lost) and recovers the surviving image with a fresh database.
    /// The image has the database file, its WAL and its MVCC logical log.
    /// Returns the tempdir alongside the connection to keep the files alive.
    pub fn crash_now_and_recover(
        &self,
        db_path_sim: &str,
    ) -> anyhow::Result<(tempfile::TempDir, Arc<Connection>)> {
        let files = self.durable_files();
        let dir = tempfile::TempDir::new()?;
        let db_path = dir.path().join("recovered.db");
        std::fs::write(
            &db_path,
            files
                .get(db_path_sim)
                .map(Vec::as_slice)
                .unwrap_or_default(),
        )?;
        for suffix in ["-wal", "-log"] {
            if let Some(bytes) = files.get(&format!("{db_path_sim}{suffix}")) {
                std::fs::write(dir.path().join(format!("recovered.db{suffix}")), bytes)?;
            }
        }
        let recovered_db = Database::open_file(
            Arc::new(PlatformIO::new()?),
            db_path.to_str().unwrap(),
            Arc::new(SqliteDialect),
        )?;
        let recovered = recovered_db.connect(ConnectOpts::new(SessionRole::Superuser))?;
        Ok((dir, recovered))
    }

    /// Simulate power loss right now: return, for each file, only the bytes
    /// that were fsync-acknowledged. Every unsynced write is lost.
    pub fn durable_files(&self) -> HashMap<String, Vec<u8>> {
        self.state
            .files
            .lock()
            .unwrap()
            .iter()
            .map(|(path, shadow)| (path.clone(), shadow.lock().unwrap().durable.clone()))
            .collect()
    }

    /// The writes and fsyncs `path` has received so far.
    pub fn io_counts(&self, path: &str) -> FileIoCounts {
        self.state
            .files
            .lock()
            .unwrap()
            .get(path)
            .map(|shadow| shadow.lock().unwrap().io_counts)
            .unwrap_or_default()
    }

    /// True when `path` has writes not yet covered by a successful fsync.
    pub fn has_unsynced_writes(&self, path: &str) -> bool {
        self.state
            .files
            .lock()
            .unwrap()
            .get(path)
            .is_some_and(|shadow| !shadow.lock().unwrap().unsynced.is_empty())
    }
}

impl Clock for UnreliableIo {
    fn current_time_monotonic(&self) -> MonotonicInstant {
        self.inner.current_time_monotonic()
    }
    fn current_time_wall_clock(&self) -> WallClockInstant {
        self.inner.current_time_wall_clock()
    }
}

impl IO for UnreliableIo {
    fn open_file(
        &self,
        path: &str,
        flags: OpenFlags,
        direct: bool,
    ) -> turso_core::Result<Arc<dyn File>> {
        let inner = self.inner.open_file(path, flags, direct)?;
        let shadow = self
            .state
            .files
            .lock()
            .unwrap()
            .entry(path.to_string())
            .or_default()
            .clone();
        Ok(Arc::new(UnreliableFile {
            path: path.to_string(),
            inner,
            shadow,
            state: self.state.clone(),
        }))
    }

    fn remove_file(&self, path: &str) -> turso_core::Result<()> {
        self.state.files.lock().unwrap().remove(path);
        self.inner.remove_file(path)
    }

    fn step(&self) -> turso_core::Result<()> {
        self.inner.step()
    }

    fn cancel(&self, completions: &[Completion]) -> turso_core::Result<()> {
        self.inner.cancel(completions)
    }

    fn drain_completions(&self, completions: &[Completion]) -> turso_core::Result<()> {
        self.inner.drain_completions(completions)
    }

    fn file_id(&self, path: &str) -> turso_core::Result<turso_core::io::FileId> {
        self.inner.file_id(path)
    }

    fn fill_bytes(&self, dest: &mut [u8]) {
        self.inner.fill_bytes(dest);
    }

    fn generate_random_number(&self) -> i64 {
        self.inner.generate_random_number()
    }
}

struct UnreliableFile {
    path: String,
    inner: Arc<dyn File>,
    shadow: Arc<Mutex<FileShadow>>,
    state: Arc<UnreliableIoState>,
}

impl File for UnreliableFile {
    fn lock_file(&self, exclusive: bool) -> turso_core::Result<()> {
        self.inner.lock_file(exclusive)
    }

    fn unlock_file(&self) -> turso_core::Result<()> {
        self.inner.unlock_file()
    }

    fn pread(&self, pos: u64, c: Completion) -> turso_core::Result<Completion> {
        self.inner.pread(pos, c)
    }

    fn pwrite(
        &self,
        pos: u64,
        buffer: Arc<Buffer>,
        c: Completion,
    ) -> turso_core::Result<Completion> {
        {
            let mut shadow = self.shadow.lock().unwrap();
            shadow.io_counts.writes += 1;
            shadow.unsynced.push(UnsyncedOp::Write {
                pos: pos as usize,
                data: buffer.as_slice().to_vec(),
            });
        }
        self.inner.pwrite(pos, buffer, c)
    }

    fn pwritev(
        &self,
        pos: u64,
        buffers: Vec<Arc<Buffer>>,
        c: Completion,
    ) -> turso_core::Result<Completion> {
        {
            let mut shadow = self.shadow.lock().unwrap();
            shadow.io_counts.writes += 1;
            let mut off = pos as usize;
            for buffer in &buffers {
                shadow.unsynced.push(UnsyncedOp::Write {
                    pos: off,
                    data: buffer.as_slice().to_vec(),
                });
                off += buffer.len();
            }
        }
        self.inner.pwritev(pos, buffers, c)
    }

    fn sync(&self, c: Completion, sync_type: FileSyncType) -> turso_core::Result<Completion> {
        let failure = self
            .state
            .failing_sync
            .lock()
            .unwrap()
            .take_if(|(path, _)| *path == self.path);
        if let Some((_, failure)) = failure {
            let err = CompletionError::IOError(std::io::ErrorKind::Other, "sync");
            return match failure {
                SyncFailure::Returned => Err(LimboError::CompletionError(err)),
                SyncFailure::Completed => {
                    c.error(err);
                    Ok(c)
                }
            };
        }
        // Simulated power loss: crash while this fsync is in flight, i.e.
        // after the file's writes were submitted but before any of them were
        // made durable.
        let sync_number = self.state.syncs.fetch_add(1, Ordering::SeqCst) + 1;
        let crash_here = self
            .state
            .crash_point
            .lock()
            .unwrap()
            .take_if(|crash_point| match crash_point {
                CrashPoint::NextSyncWithWritesOf(path) => {
                    *path == self.path && !self.shadow.lock().unwrap().unsynced.is_empty()
                }
                CrashPoint::SyncNumber(n) => *n == sync_number,
            })
            .is_some();
        if crash_here {
            *self.state.snapshot.lock().unwrap() =
                Some(self.state.build_crash_snapshot(&self.path));
        }
        {
            let mut shadow = self.shadow.lock().unwrap();
            shadow.io_counts.syncs += 1;
            shadow.promote_all();
        }
        self.inner.sync(c, sync_type)
    }

    fn truncate(&self, len: u64, c: Completion) -> turso_core::Result<Completion> {
        {
            let mut shadow = self.shadow.lock().unwrap();
            shadow.io_counts.writes += 1;
            shadow
                .unsynced
                .push(UnsyncedOp::Truncate { len: len as usize });
        }
        self.inner.truncate(len, c)
    }

    fn size(&self) -> turso_core::Result<u64> {
        self.inner.size()
    }
}
