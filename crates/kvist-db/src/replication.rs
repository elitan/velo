//! CoW Page-Stream Replication: Primary → Zero-Replay Read Replicas over TCP!
//!
//! Inspired by Neon's Pageserver architecture: because every committed 4KB page in KvistDB is
//! strictly Copy-on-Write immutable, a primary node streams ONLY newly minted 4KB pages over TCP.
//! Read replicas write the delta pages and atomically swap to the latest dual-superblock root —
//! **zero WAL replay, microsecond catch-up, and instant multi-branch visibility on every replica!**

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use kvist_store::superblock::Superblock;
use kvist_store::{
    DirLock, FIRST_DATA_PAGE, KvistStore, OsFileIo, PAGE_SIZE, PageId, SimIo, StoreConfig,
    SystemClock,
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::tiering::hmac_sha256;

const REPL_MAGIC: &[u8; 4] = b"KREP";
/// A peer that does not finish the handshake in time is dropped.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Post-handshake idle read timeout to prevent Slowloris connections on the primary.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Before it answers, the primary writes a checkpoint and reads all of its pages. A replica waits
/// this many times longer for that than for anything else.
const PREPARE_FACTOR: u32 = 60;

/// Proof of knowing the shared secret, bound to both nonces and to who is speaking.
fn handshake_mac(secret: &str, role: &[u8], server: &[u8; 32], client: &[u8; 32]) -> [u8; 32] {
    hmac_sha256(secret.as_bytes(), &[role, server, client].concat())
}

/// Covers all bytes of an answer, whose SHA-256 is `digest`. Checksums of TCP miss some errors,
/// and a page can also be fine but arrive with the wrong number.
fn stream_mac(secret: &str, server: &[u8; 32], client: &[u8; 32], digest: Sha256) -> [u8; 32] {
    let digest: [u8; 32] = digest.finalize().into();
    hmac_sha256(
        secret.as_bytes(),
        &[b"stream", server.as_slice(), client, &digest].concat(),
    )
}

fn mac_matches(a: &[u8; 32], b: &[u8; 32]) -> bool {
    // No early exit, so timing does not reveal how much of a guess was right.
    a.iter().zip(b).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn denied(msg: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::PermissionDenied, msg)
}

#[derive(Debug, Clone)]
pub struct ReplicaSyncReport {
    pub generation: u64,
    pub pages_received: usize,
    pub total_pages: u64,
}

/// Primary replication server: serves incremental 4KB CoW page deltas over TCP.
pub struct ReplicationPrimary {
    store: KvistStore,
    secret: String,
}

impl ReplicationPrimary {
    pub fn new(store: KvistStore) -> Self {
        Self {
            store,
            secret: String::new(),
        }
    }

    /// Only serve replicas that know `secret`. Required to listen beyond loopback. The page
    /// stream itself is not encrypted; use a private network or tunnel.
    pub fn with_secret(mut self, secret: impl Into<String>) -> Self {
        self.secret = secret.into();
        self
    }

    pub async fn serve(
        &self,
        listener: TcpListener,
        mut shutdown: watch::Receiver<bool>,
    ) -> std::io::Result<()> {
        if self.secret.is_empty() && !listener.local_addr()?.ip().is_loopback() {
            return Err(denied(
                "replication without a secret is only allowed on loopback addresses",
            ));
        }
        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                acc = listener.accept() => {
                    let (stream, _) = match acc {
                        Ok(conn) => conn,
                        Err(e) => {
                            tracing::warn!(error = %e, "replication accept failed");
                            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                            continue;
                        }
                    };
                    let store = self.store.clone();
                    let secret = self.secret.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle_replica_conn(stream, store, &secret).await {
                            tracing::warn!(error = %e, "replication connection failed");
                        }
                    });
                }
            }
        }
        Ok(())
    }
}

async fn handle_replica_conn(
    mut stream: TcpStream,
    store: KvistStore,
    secret: &str,
) -> std::io::Result<()> {
    // Handshake: -> [32B server nonce]  <- [4B magic] [32B client nonce] [32B mac]  -> [32B mac]
    let server_nonce: [u8; 32] = rand::random();
    stream.write_all(&server_nonce).await?;
    let mut hello = [0u8; 68];
    tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.read_exact(&mut hello)).await??;
    if &hello[..4] != REPL_MAGIC {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "bad replication magic",
        ));
    }
    let client_nonce: [u8; 32] = hello[4..36].try_into().unwrap();
    let mac: [u8; 32] = hello[36..].try_into().unwrap();
    let expected = handshake_mac(secret, b"replica", &server_nonce, &client_nonce);
    if !mac_matches(&mac, &expected) {
        return Err(denied("replica presented a wrong replication secret"));
    }
    stream
        .write_all(&handshake_mac(
            secret,
            b"primary",
            &server_nonce,
            &client_nonce,
        ))
        .await?;

    // Request format: [4B known_count] { [8B page_id] [32B sha256] }*
    // Pages that the primary does not have (any more, after a vacuum) are skipped, so the memory
    // for this is limited by the size of the database, whatever the replica sends.
    let next_page_id = store.stats().next_page_id;
    let mut reader = tokio::io::BufReader::with_capacity(64 * 1024, &mut stream);
    let known_count = tokio::time::timeout(REQUEST_TIMEOUT, reader.read_u32()).await??;
    let mut known: HashMap<PageId, [u8; 32]> = HashMap::new();
    let mut digest = Sha256::new();
    digest.update(known_count.to_be_bytes());
    let mut entry_buf = [0u8; 40];
    for _ in 0..known_count {
        tokio::time::timeout(REQUEST_TIMEOUT, reader.read_exact(&mut entry_buf)).await??;
        digest.update(entry_buf);
        let pid = u64::from_be_bytes(entry_buf[0..8].try_into().unwrap());
        if pid < next_page_id {
            known.insert(pid, entry_buf[8..40].try_into().unwrap());
        }
    }
    drop(reader);

    // Stream changed pages from a pinned checkpoint off the Tokio worker thread using a
    // bounded 64-page (256 KiB) channel so concurrent initial syncs use constant memory.
    let (hdr_tx, hdr_rx) = tokio::sync::oneshot::channel::<std::io::Result<(u64, u64, u32)>>();
    let (page_tx, mut page_rx) =
        tokio::sync::mpsc::channel::<std::io::Result<(PageId, [u8; PAGE_SIZE])>>(64);
    let producer = tokio::task::spawn_blocking(move || {
        let other = |e: kvist_store::StoreError| std::io::Error::other(e.to_string());
        let checkpoint = match store.read_checkpoint().map_err(other) {
            Ok(c) => c,
            Err(e) => {
                let _ = hdr_tx.send(Err(e));
                return;
            }
        };
        let active_sb = checkpoint.active_superblock_page();
        let generation = checkpoint.generation();
        let total_pages = checkpoint.total_pages();
        let mut changed_pids = Vec::new();
        for pid in 0..total_pages {
            if pid < FIRST_DATA_PAGE && pid != active_sb {
                continue;
            }
            match checkpoint.read_page_checked(pid).map_err(other) {
                Ok(page) => {
                    let hash: [u8; 32] = Sha256::digest(page).into();
                    if known.get(&pid) != Some(&hash) {
                        changed_pids.push(pid);
                    }
                }
                Err(e) => {
                    let _ = hdr_tx.send(Err(e));
                    return;
                }
            }
        }
        if hdr_tx
            .send(Ok((generation, total_pages, changed_pids.len() as u32)))
            .is_err()
        {
            return;
        }
        for pid in changed_pids {
            let item = checkpoint.read_page(pid).map_err(other).map(|p| (pid, p));
            if page_tx.blocking_send(item).is_err() {
                return;
            }
        }
    });

    let (generation, total_pages, delta_count) = hdr_rx
        .await
        .map_err(|_| std::io::Error::other("replication producer aborted"))??;

    // Response format: [4B magic "KREP"] [8B gen] [8B total_pages] [4B delta_count]
    //                  { [8B pid] [4096B page] }* [32B mac of the request and all of this]
    // Enforce per-write timeouts so a stalled replica drops `page_rx`, unblocks the producer,
    // and releases `CheckpointReader`'s GC read lock promptly.
    let mut writer = tokio::io::BufWriter::with_capacity(64 * 1024, &mut stream);
    let header = [
        REPL_MAGIC.as_slice(),
        &generation.to_be_bytes(),
        &total_pages.to_be_bytes(),
        &delta_count.to_be_bytes(),
    ]
    .concat();
    digest.update(&header);
    tokio::time::timeout(REQUEST_TIMEOUT, writer.write_all(&header)).await??;
    while let Some(item) = page_rx.recv().await {
        let (pid, page) = item?;
        digest.update(pid.to_be_bytes());
        digest.update(page);
        tokio::time::timeout(REQUEST_TIMEOUT, async {
            writer.write_u64(pid).await?;
            writer.write_all(&page).await?;
            Ok::<(), std::io::Error>(())
        })
        .await??;
    }
    let mac = stream_mac(secret, &server_nonce, &client_nonce, digest);
    tokio::time::timeout(REQUEST_TIMEOUT, async {
        writer.write_all(&mac).await?;
        writer.flush().await
    })
    .await??;
    let _ = producer.await;
    Ok(())
}

/// The next version of the data file. Deleted when dropped, unless it was renamed: also if the sync
/// fails or gets cancelled.
struct StagedFile {
    path: PathBuf,
    file: File,
    renamed: bool,
    /// Until it is gone, nobody else may use the directory.
    _dir_lock: Arc<DirLock>,
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if !self.renamed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl StagedFile {
    /// Start with a copy of the current data file. Also returns the hashes of its pages.
    fn copy_of(
        data_path: &Path,
        dir_lock: Arc<DirLock>,
    ) -> std::io::Result<(Self, HashMap<PageId, [u8; 32]>)> {
        static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            data_path.with_file_name(format!("kvist.data.sync.{}.{seq}.tmp", std::process::id()));
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).write(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut staged = Self {
            file: opts.open(&path)?,
            path,
            renamed: false,
            _dir_lock: dir_lock,
        };
        match File::open(data_path) {
            Ok(mut existing) => std::io::copy(&mut existing, &mut staged.file)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e),
        };

        // Hash what is really there, instead of remembering what was received. This way a replica
        // can go on after a restart, and gets damaged pages again.
        let mut known = HashMap::new();
        staged.file.seek(SeekFrom::Start(0))?;
        let mut reader = std::io::BufReader::with_capacity(256 * 1024, &staged.file);
        let mut page = [0u8; PAGE_SIZE];
        for pid in 0.. {
            match reader.read_exact(&mut page) {
                Ok(()) => known.insert(pid, Sha256::digest(page).into()),
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(e),
            };
        }
        Ok((staged, known))
    }

    fn write_page(&mut self, pid: PageId, page: &[u8; PAGE_SIZE]) -> std::io::Result<()> {
        self.file.seek(SeekFrom::Start(pid * PAGE_SIZE as u64))?;
        self.file.write_all(page)
    }
}

fn invalid(what: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, what.into())
}

/// Read-Replica client: pulls ONLY changed 4KB CoW pages from a `ReplicationPrimary` over TCP
/// and atomically refreshes its local `KvistStore` with zero WAL replay!
///
/// The primary has to confirm what it sent, which older versions do not do: upgrade it first.
pub struct ReplicationReplica {
    primary_addr: SocketAddr,
    local_dir: PathBuf,
    store: Option<KvistStore>,
    secret: String,
    timeout: Duration,
}

impl ReplicationReplica {
    pub fn new(primary_addr: SocketAddr, local_dir: impl Into<PathBuf>) -> Self {
        Self {
            primary_addr,
            local_dir: local_dir.into(),
            store: None,
            secret: String::new(),
            timeout: REQUEST_TIMEOUT,
        }
    }

    /// The secret given to [`ReplicationPrimary::with_secret`].
    pub fn with_secret(mut self, secret: impl Into<String>) -> Self {
        self.secret = secret.into();
        self
    }

    /// Give up on a primary that is silent for this long. It gets 60 times as long to prepare its
    /// answer, for which it reads the whole database. Default: 30 seconds.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn store(&self) -> Option<&KvistStore> {
        self.store.as_ref()
    }

    /// Get the changed pages from the primary, and write them to `staged`.
    async fn receive(
        &self,
        staged: &mut StagedFile,
        known: &HashMap<PageId, [u8; 32]>,
    ) -> std::io::Result<ReplicaSyncReport> {
        let limit = self.timeout;
        let mut stream =
            tokio::time::timeout(limit, TcpStream::connect(self.primary_addr)).await??;
        let mut server_nonce = [0u8; 32];
        tokio::time::timeout(limit, stream.read_exact(&mut server_nonce)).await??;
        let client_nonce: [u8; 32] = rand::random();
        let mac = handshake_mac(&self.secret, b"replica", &server_nonce, &client_nonce);
        let hello = [REPL_MAGIC.as_slice(), &client_nonce, &mac].concat();
        tokio::time::timeout(limit, stream.write_all(&hello)).await??;
        let mut proof = [0u8; 32];
        tokio::time::timeout(limit, stream.read_exact(&mut proof))
            .await?
            .map_err(|_| denied("primary rejected the replication secret"))?;
        let expected = handshake_mac(&self.secret, b"primary", &server_nonce, &client_nonce);
        if !mac_matches(&proof, &expected) {
            return Err(denied("primary does not know the replication secret"));
        }

        let mut stream = tokio::io::BufStream::with_capacity(64 * 1024, 64 * 1024, stream);
        let count =
            u32::try_from(known.len()).map_err(|_| invalid("the data file is too large"))?;
        let mut digest = Sha256::new();
        digest.update(count.to_be_bytes());
        tokio::time::timeout(limit, stream.write_u32(count)).await??;
        for (pid, hash) in known {
            let entry = [&pid.to_be_bytes()[..], hash].concat();
            digest.update(&entry);
            tokio::time::timeout(limit, stream.write_all(&entry)).await??;
        }
        tokio::time::timeout(limit, stream.flush()).await??;

        let mut header = [0u8; 24];
        let prepare = limit.saturating_mul(PREPARE_FACTOR);
        tokio::time::timeout(prepare, stream.read_exact(&mut header)).await??;
        digest.update(header);
        if &header[..4] != REPL_MAGIC {
            return Err(invalid("bad replication response magic"));
        }
        let generation = u64::from_be_bytes(header[4..12].try_into().unwrap());
        let total_pages = u64::from_be_bytes(header[12..20].try_into().unwrap());
        let delta_count = u32::from_be_bytes(header[20..].try_into().unwrap());
        let bytes = total_pages.checked_mul(PAGE_SIZE as u64);
        let Some(bytes) = bytes.filter(|_| u64::from(delta_count) <= total_pages) else {
            return Err(invalid("bad replication response header"));
        };
        staged.file.set_len(bytes)?;

        // Only one superblock is sent. The other one is from before, or from someone who opened
        // the replica for writing, and may then be newer.
        let mut superblock = Superblock::initial();
        superblock.generation = generation;
        for pid in (0..FIRST_DATA_PAGE).filter(|pid| *pid != superblock.slot_page_id()) {
            staged.write_page(pid, &[0; PAGE_SIZE])?;
        }
        let mut frame = [0u8; 8 + PAGE_SIZE];
        for _ in 0..delta_count {
            tokio::time::timeout(limit, stream.read_exact(&mut frame)).await??;
            digest.update(frame);
            let (pid, page) = frame.split_first_chunk::<8>().unwrap();
            let pid = u64::from_be_bytes(*pid);
            if pid >= total_pages || (pid < FIRST_DATA_PAGE && pid != superblock.slot_page_id()) {
                return Err(invalid(format!("unexpected page {pid} from the primary")));
            }
            staged.write_page(pid, page.try_into().unwrap())?;
        }
        let mut mac = [0u8; 32];
        tokio::time::timeout(limit, stream.read_exact(&mut mac))
            .await?
            .map_err(|e| {
                let why = "the primary did not confirm the pages; if it runs an older version, upgrade it first";
                std::io::Error::new(e.kind(), format!("{why} ({e})"))
            })?;
        if !mac_matches(
            &mac,
            &stream_mac(&self.secret, &server_nonce, &client_nonce, digest),
        ) {
            return Err(invalid(
                "the pages from the primary were damaged on the way",
            ));
        }
        staged.file.sync_all()?;
        Ok(ReplicaSyncReport {
            generation,
            pages_received: delta_count as usize,
            total_pages,
        })
    }

    /// Pull incremental 4KB CoW page deltas from primary and reopen the replica `KvistStore`!
    ///
    /// If this fails, or its future is dropped, the replica stays as it was.
    pub async fn sync_once(&mut self) -> std::io::Result<ReplicaSyncReport> {
        let data_path = self.local_dir.join("kvist.data");
        let wal_path = self.local_dir.join("kvist.wal");
        let wal_bak = self.local_dir.join("kvist.wal.sync_bak");

        // Copy the existing `kvist.data` BEFORE opening the replication stream so
        // copying a large local file never stalls the primary's response write timeout.
        let (mut staged, known) = tokio::task::spawn_blocking({
            let (local_dir, data_path) = (self.local_dir.clone(), data_path.clone());
            move || {
                fs::create_dir_all(&local_dir)?;
                // Acquire exclusive directory ownership BEFORE reading the data file so no other
                // writer or replica can replace it between advertising hashes and the final rename.
                let dir_lock = DirLock::acquire(&local_dir)
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
                crate::tiering::remove_stale_tmp_files(&local_dir)?;
                StagedFile::copy_of(&data_path, dir_lock)
            }
        })
        .await
        .map_err(std::io::Error::other)??;
        let report = self.receive(&mut staged, &known).await?;

        // Never replace a working replica with something that cannot be opened.
        let staged_io = OsFileIo::open(&staged.path);
        let opened = staged_io.and_then(|io| {
            let (wal, clock) = (Arc::new(SimIo::new()), Arc::new(SystemClock));
            KvistStore::open_with_io(Arc::new(io), wal, clock, StoreConfig::default())
        });
        drop(opened.map_err(|e| invalid(format!("cannot open the pages from the primary: {e}")))?);

        // Park any existing WAL before atomic rename so a crash after rename never replays stale
        // WAL records, while a failed rename restores the prior WAL cleanly.
        let parked_wal = match fs::rename(&wal_path, &wal_bak) {
            Ok(()) => {
                #[cfg(unix)]
                if let Ok(dir) = File::open(&self.local_dir) {
                    let _ = dir.sync_all();
                }
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e),
        };

        if let Err(e) = fs::rename(&staged.path, &data_path) {
            if parked_wal {
                let _ = fs::rename(&wal_bak, &wal_path);
            }
            return Err(e);
        }
        staged.renamed = true;
        #[cfg(unix)]
        if let Ok(dir) = File::open(&self.local_dir) {
            let _ = dir.sync_all();
        }
        if parked_wal {
            let _ = fs::remove_file(&wal_bak);
            #[cfg(unix)]
            if let Ok(dir) = File::open(&self.local_dir) {
                let _ = dir.sync_all();
            }
        }

        // Open fresh read-only KvistStore pointing at the newly replicated inode!
        let reopened = KvistStore::open_read_only(&self.local_dir, StoreConfig::default())
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        self.store = Some(reopened);
        Ok(report)
    }

    pub fn local_dir(&self) -> &Path {
        &self.local_dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::KvistDb;

    #[tokio::test]
    async fn cow_page_stream_primary_to_replica_incremental_sync() {
        let base = std::env::temp_dir().join(format!("kvist-repl-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let prim_dir = base.join("primary");
        let repl_dir = base.join("replica");

        // 1. Primary loads 500 rows + creates a branch `staging`
        let prim_db = KvistDb::open(&prim_dir).unwrap();
        prim_db
            .execute(
                "CREATE TABLE ledger (id INT PRIMARY KEY, note TEXT, amt INT);
                 INSERT INTO ledger SELECT i, 'entry-' || i, i * 10 FROM generate_series(1, 500) AS i;",
            )
            .unwrap();
        prim_db.create_branch("staging", "main").unwrap();
        prim_db
            .execute_on("staging", "UPDATE ledger SET amt = 99999 WHERE id = 1;")
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = watch::channel(false);
        let primary = ReplicationPrimary::new(prim_db.store().clone()).with_secret("s3cret");
        tokio::spawn(async move {
            let _ = primary.serve(listener, rx).await;
        });

        // 2. Replica performs initial sync and reads BOTH `main` and `staging`!
        for wrong in ["", "guess"] {
            let mut replica = ReplicationReplica::new(addr, &repl_dir).with_secret(wrong);
            let err = replica.sync_once().await.unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        }
        let mut replica = ReplicationReplica::new(addr, &repl_dir).with_secret("s3cret");
        let r1 = replica.sync_once().await.unwrap();
        assert!(r1.pages_received >= 5);

        let mut sess_main = kvist_sql::Session::new(replica.store().unwrap().clone(), "main");
        let v_main = sess_main
            .execute_sql("SELECT amt FROM ledger WHERE id = 1;")
            .unwrap();
        assert_eq!(v_main[0].rows, vec![vec![kvist_sql::Value::Int64(10)]]);

        let mut sess_stg = kvist_sql::Session::new(replica.store().unwrap().clone(), "staging");
        let v_stg = sess_stg
            .execute_sql("SELECT amt FROM ledger WHERE id = 1;")
            .unwrap();
        assert_eq!(v_stg[0].rows, vec![vec![kvist_sql::Value::Int64(99999)]]);

        // 3. Primary updates ONLY 1 row -> Replica receives ONLY incremental delta pages!
        prim_db
            .execute("UPDATE ledger SET amt = 4242 WHERE id = 250;")
            .unwrap();
        let r2 = replica.sync_once().await.unwrap();
        assert!(
            r2.pages_received < r1.pages_received,
            "incremental sync must transfer far fewer pages than full DB! delta={} initial={}",
            r2.pages_received,
            r1.pages_received
        );

        let mut sess_after = kvist_sql::Session::new(replica.store().unwrap().clone(), "main");
        let v_250 = sess_after
            .execute_sql("SELECT amt FROM ledger WHERE id = 250;")
            .unwrap();
        assert_eq!(v_250[0].rows, vec![vec![kvist_sql::Value::Int64(4242)]]);

        let _ = tx.send(true);

        // 4. An open network address needs a secret.
        let listener = TcpListener::bind("0.0.0.0:0").await.unwrap();
        let (_tx, rx) = watch::channel(false);
        let open = ReplicationPrimary::new(prim_db.store().clone());
        assert!(open.serve(listener, rx).await.is_err());
        let _ = fs::remove_dir_all(&base);
    }
}
