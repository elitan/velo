use std::collections::BTreeMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rand::Rng;

use crate::error::{Result, StoreError};

/// Abstract random-access block/file storage for Deterministic Simulation Testing (DST).
pub trait StorageIo: Send + Sync {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize>;
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()>;
    fn sync(&self) -> Result<()>;
    fn len(&self) -> Result<u64>;
    fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }
    fn truncate(&self, len: u64) -> Result<()>;
    /// Optional hint to grow the file to `len` bytes, so that not every WAL `fsync` has to update
    /// its size on disk. Commits wait for this, so it must not write the new part. It reads as zeros.
    fn preallocate(&self, _len: u64) -> Result<()> {
        Ok(())
    }
}

/// Abstract wall clock so commit timestamps are deterministic under DST.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
}

pub struct SimClock {
    now: AtomicU64,
}

impl SimClock {
    pub fn new(start_ms: u64) -> Self {
        Self {
            now: AtomicU64::new(start_ms),
        }
    }

    pub fn advance(&self, delta_ms: u64) -> u64 {
        self.now.fetch_add(delta_ms, Ordering::SeqCst) + delta_ms
    }
}

impl Clock for SimClock {
    fn now_ms(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }
}

/// Real OS file I/O using positional `pread`/`pwrite` (`FileExt` on Unix).
pub struct OsFileIo {
    file: File,
}

impl OsFileIo {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        if let Some(parent) = path.as_ref().parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let file = private_file(path.as_ref())?;
        Ok(Self { file })
    }

    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self> {
        let file = OpenOptions::new().read(true).open(path.as_ref())?;
        Ok(Self { file })
    }
}

/// Open or create a file that other users can't read: the store holds every branch.
fn private_file(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    opts.open(path)
}

/// Exclusive claim on a database directory, held against both other processes and duplicate opens
/// within this process (which would otherwise run independent DAGs, page allocators, and WAL
/// offsets against the same files).
pub struct DirLock {
    _file: File,
}

impl DirLock {
    pub fn acquire(dir: &Path) -> Result<Arc<Self>> {
        static HELD: Mutex<BTreeMap<PathBuf, Weak<DirLock>>> = Mutex::new(BTreeMap::new());
        let dir = dir.canonicalize()?;
        let mut held = HELD.lock().unwrap();
        if held.get(&dir).and_then(Weak::upgrade).is_some() {
            return Err(StoreError::Locked(dir.display().to_string()));
        }
        let file = private_file(&dir.join("kvist.lock"))?;
        // A predecessor that is just shutting down gets a moment to let go.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(StoreError::Locked(dir.display().to_string()));
                }
                // Some network filesystems have no locks; keep working there.
                Err(TryLockError::Error(e)) if e.kind() == io::ErrorKind::Unsupported => break,
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
        }
        let lock = Arc::new(Self { _file: file });
        held.retain(|_, l| l.strong_count() > 0);
        held.insert(dir, Arc::downgrade(&lock));
        Ok(lock)
    }
}

/// Make newly created directory entries durable.
pub fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

#[cfg(unix)]
impl StorageIo for OsFileIo {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        use std::os::unix::fs::FileExt;
        let mut total = 0;
        while total < buf.len() {
            let n = self
                .file
                .read_at(&mut buf[total..], offset + total as u64)?;
            if n == 0 {
                break;
            }
            total += n;
        }
        Ok(total)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        use std::os::unix::fs::FileExt;
        let mut total = 0;
        while total < buf.len() {
            let n = self.file.write_at(&buf[total..], offset + total as u64)?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "short write").into());
            }
            total += n;
        }
        Ok(())
    }

    fn sync(&self) -> Result<()> {
        // Match PostgreSQL's default `wal_sync_method = fsync` (POSIX `fsync(fd)`), avoiding
        // macOS Rust stdlib's 50x-slower `F_FULLFSYNC` controller flush while preserving OS crash durability.
        use std::os::unix::io::AsRawFd;
        let rc = unsafe { libc::fsync(self.file.as_raw_fd()) };
        if rc != 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }

    fn len(&self) -> Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn truncate(&self, len: u64) -> Result<()> {
        self.file.set_len(len)?;
        Ok(())
    }

    fn preallocate(&self, target_len: u64) -> Result<()> {
        let cur_len = self.file.metadata()?.len();
        if cur_len >= target_len {
            return Ok(());
        }
        reserve_blocks(&self.file, cur_len, target_len)?;
        // The next `sync` makes the size durable. Losing it in a crash does no harm.
        self.file.set_len(target_len)?;
        Ok(())
    }
}

/// Have the file system set aside blocks for `from..to`, without writing them. Does nothing where
/// that is not supported.
#[cfg(unix)]
fn reserve_blocks(file: &File, from: u64, to: u64) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let (fd, len) = (file.as_raw_fd(), (to - from) as libc::off_t);
    #[cfg(target_os = "linux")]
    let rc = unsafe { libc::fallocate(fd, 0, from as libc::off_t, len) };
    #[cfg(target_vendor = "apple")]
    let rc = {
        let mut store = libc::fstore_t {
            fst_flags: libc::F_ALLOCATEALL,
            fst_posmode: libc::F_PEOFPOSMODE,
            fst_offset: 0,
            fst_length: len,
            fst_bytesalloc: 0,
        };
        unsafe { libc::fcntl(fd, libc::F_PREALLOCATE, &mut store) }
    };
    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    let rc = {
        let _ = (fd, len);
        0
    };
    if rc == -1 {
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::StorageFull {
            return Err(e);
        }
    }
    Ok(())
}

/// The smallest unit that a disk writes at once.
const SECTOR: usize = 512;

#[derive(Clone, Debug)]
struct PendingWrite {
    offset: u64,
    data: Vec<u8>,
}

#[derive(Default)]
struct SimIoState {
    durable: Vec<u8>,
    visible: Vec<u8>,
    pending: Vec<PendingWrite>,
    pending_truncate: Option<u64>,
    sync_count: u64,
}

/// Deterministic simulated disk supporting power cuts, dropped un-synced writes, and torn sectors.
#[derive(Default)]
pub struct SimIo {
    state: Mutex<SimIoState>,
}

impl SimIo {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sync_count(&self) -> u64 {
        self.state.lock().unwrap().sync_count
    }

    /// Simulate a sudden power loss:
    /// - All previously `sync()`ed bytes survive intact.
    /// - Un-synced writes may be dropped, applied whole, or torn at an arbitrary byte/sector boundary.
    pub fn simulate_crash<R: Rng>(&self, rng: &mut R) {
        let mut st = self.state.lock().unwrap();
        let mut crashed = st.durable.clone();

        // Un-synced truncate may or may not have landed.
        if let Some(tlen) = st.pending_truncate
            && rng.random_bool(0.5)
        {
            crashed.resize(tlen as usize, 0);
        }

        // Un-synced writes may be reordered, dropped, or torn mid-write.
        for pw in &st.pending {
            let roll: u8 = rng.random_range(0..100);
            if roll < 40 {
                // Dropped completely
                continue;
            } else if roll < 75 {
                if pw.data.is_empty() {
                    continue;
                }
                if rng.random_bool(0.5) {
                    // The disk writes sectors in any order, so any subset may have landed
                    let mut at = 0;
                    while at < pw.data.len() {
                        let pos = pw.offset as usize + at;
                        let n = (SECTOR - pos % SECTOR).min(pw.data.len() - at);
                        if rng.random_bool(0.5) {
                            if crashed.len() < pos + n {
                                crashed.resize(pos + n, 0);
                            }
                            crashed[pos..pos + n].copy_from_slice(&pw.data[at..at + n]);
                        }
                        at += n;
                    }
                    continue;
                }
                // Torn write: partial prefix or corrupted tail inside the written range
                let cut = rng.random_range(1..=pw.data.len());
                let end = pw.offset as usize + cut;
                if crashed.len() < end {
                    crashed.resize(end, 0);
                }
                crashed[pw.offset as usize..end].copy_from_slice(&pw.data[..cut]);
                // Occasionally flip a byte at the tear boundary to simulate half-flushed sector
                if rng.random_bool(0.3) {
                    crashed[end - 1] ^= 0xA5;
                }
            } else {
                // Landed completely
                let end = pw.offset as usize + pw.data.len();
                if crashed.len() < end {
                    crashed.resize(end, 0);
                }
                crashed[pw.offset as usize..end].copy_from_slice(&pw.data);
            }
        }

        st.durable = crashed.clone();
        st.visible = crashed;
        st.pending.clear();
        st.pending_truncate = None;
    }

    /// Cleanly drop un-synced writes (strict durable rollback without torn writes).
    pub fn drop_unsynced(&self) {
        let mut st = self.state.lock().unwrap();
        st.visible = st.durable.clone();
        st.pending.clear();
        st.pending_truncate = None;
    }
}

impl StorageIo for SimIo {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let st = self.state.lock().unwrap();
        let off = offset as usize;
        if off >= st.visible.len() {
            return Ok(0);
        }
        let avail = st.visible.len() - off;
        let n = avail.min(buf.len());
        buf[..n].copy_from_slice(&st.visible[off..off + n]);
        Ok(n)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        let end = offset as usize + buf.len();
        if st.visible.len() < end {
            st.visible.resize(end, 0);
        }
        st.visible[offset as usize..end].copy_from_slice(buf);
        st.pending.push(PendingWrite {
            offset,
            data: buf.to_vec(),
        });
        Ok(())
    }

    fn sync(&self) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        st.durable = st.visible.clone();
        st.pending.clear();
        st.pending_truncate = None;
        st.sync_count += 1;
        Ok(())
    }

    fn len(&self) -> Result<u64> {
        Ok(self.state.lock().unwrap().visible.len() as u64)
    }

    fn truncate(&self, len: u64) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        st.visible.resize(len as usize, 0);
        st.pending_truncate = Some(len);
        Ok(())
    }
}
