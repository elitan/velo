//! CoW Page-Stream Replication: Primary → Zero-Replay Read Replicas over TCP!
//!
//! Inspired by Neon's Pageserver architecture: because every committed 4KB page in KvistDB is
//! strictly Copy-on-Write immutable, a primary node streams ONLY newly minted 4KB pages over TCP.
//! Read replicas write the delta pages and atomically swap to the latest dual-superblock root —
//! **zero WAL replay, microsecond catch-up, and instant multi-branch visibility on every replica!**

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use kvist_store::{FIRST_DATA_PAGE, KvistStore, PAGE_SIZE, PageId, StoreConfig};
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

/// Proof of knowing the shared secret, bound to both nonces and to who is speaking.
fn handshake_mac(secret: &str, role: &[u8], server: &[u8; 32], client: &[u8; 32]) -> [u8; 32] {
    hmac_sha256(secret.as_bytes(), &[role, server, client].concat())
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
    // Use per-read idle timeouts with buffered I/O and derive the entry cap from the live store
    // size so multi-hundred-GiB replicas can sync incrementally without hitting a fixed ceiling.
    let max_allowed = (store.stats().next_page_id as usize)
        .saturating_add(1_048_576)
        .max(16_777_216);
    let mut reader = tokio::io::BufReader::with_capacity(64 * 1024, &mut stream);
    let known_count = tokio::time::timeout(REQUEST_TIMEOUT, reader.read_u32()).await?? as usize;
    if known_count > max_allowed {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("replica known_count {known_count} exceeds limit {max_allowed}"),
        ));
    }
    let mut known: HashMap<PageId, [u8; 32]> = HashMap::with_capacity(known_count.min(65_536));
    let mut entry_buf = [0u8; 40];
    for _ in 0..known_count {
        tokio::time::timeout(REQUEST_TIMEOUT, reader.read_exact(&mut entry_buf)).await??;
        let pid = u64::from_be_bytes(entry_buf[0..8].try_into().unwrap());
        let hash: [u8; 32] = entry_buf[8..40].try_into().unwrap();
        known.insert(pid, hash);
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
            match checkpoint.read_page(pid).map_err(other) {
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

    // Response format: [4B magic "KREP"] [8B gen] [8B total_pages] [4B delta_count] { [8B pid] [4096B page] }*
    // Enforce per-write timeouts so a stalled replica drops `page_rx`, unblocks the producer,
    // and releases `CheckpointReader`'s GC read lock promptly.
    let mut writer = tokio::io::BufWriter::with_capacity(64 * 1024, &mut stream);
    tokio::time::timeout(REQUEST_TIMEOUT, async {
        writer.write_all(REPL_MAGIC).await?;
        writer.write_u64(generation).await?;
        writer.write_u64(total_pages).await?;
        writer.write_u32(delta_count).await?;
        Ok::<(), std::io::Error>(())
    })
    .await??;
    while let Some(item) = page_rx.recv().await {
        let (pid, page) = item?;
        tokio::time::timeout(REQUEST_TIMEOUT, async {
            writer.write_u64(pid).await?;
            writer.write_all(&page).await?;
            Ok::<(), std::io::Error>(())
        })
        .await??;
    }
    tokio::time::timeout(REQUEST_TIMEOUT, writer.flush()).await??;
    let _ = producer.await;
    Ok(())
}

fn file_sig(path: &Path) -> Option<(u64, u128)> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some((meta.len(), mtime))
}

/// Read-Replica client: pulls ONLY changed 4KB CoW pages from a `ReplicationPrimary` over TCP
/// and atomically refreshes its local `KvistStore` with zero WAL replay!
pub struct ReplicationReplica {
    primary_addr: SocketAddr,
    local_dir: PathBuf,
    known_hashes: HashMap<PageId, [u8; 32]>,
    /// File fingerprint `(len, modified_nanos)` of `kvist.data` when `known_hashes` was captured.
    /// If another writer or replica replaces `kvist.data` between syncs, we clear `known_hashes`
    /// under `DirLock` before advertising hashes to the primary.
    known_file_sig: Option<(u64, u128)>,
    store: Option<KvistStore>,
    secret: String,
}

impl ReplicationReplica {
    pub fn new(primary_addr: SocketAddr, local_dir: impl Into<PathBuf>) -> Self {
        Self {
            primary_addr,
            local_dir: local_dir.into(),
            known_hashes: HashMap::new(),
            known_file_sig: None,
            store: None,
            secret: String::new(),
        }
    }

    /// The secret given to [`ReplicationPrimary::with_secret`].
    pub fn with_secret(mut self, secret: impl Into<String>) -> Self {
        self.secret = secret.into();
        self
    }

    pub fn store(&self) -> Option<&KvistStore> {
        self.store.as_ref()
    }

    /// Pull incremental 4KB CoW page deltas from primary and reopen the replica `KvistStore`!
    pub async fn sync_once(&mut self) -> std::io::Result<ReplicaSyncReport> {
        fs::create_dir_all(&self.local_dir)?;
        // Acquire exclusive directory ownership BEFORE advertising `known_hashes` so no other
        // writer or replica can replace `kvist.data` between advertising hashes and copying it.
        let _dir_lock = kvist_store::DirLock::acquire(&self.local_dir)
            .map_err(|e| std::io::Error::other(e.to_string()))?;

        let data_path = self.local_dir.join("kvist.data");
        let wal_path = self.local_dir.join("kvist.wal");
        let wal_bak = self.local_dir.join("kvist.wal.sync_bak");
        let cur_sig = file_sig(&data_path);
        if self.known_file_sig != cur_sig {
            self.known_hashes.clear();
            self.known_file_sig = None;
        }

        // Pre-stage a copy of the existing `kvist.data` BEFORE opening the replication stream so
        // copying a large local file never stalls the primary's response write timeout.
        static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let staged_path = self.local_dir.join(format!(
            "kvist.data.sync.{}.{}.tmp",
            std::process::id(),
            seq
        ));
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).write(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut file = opts.open(&staged_path)?;
        if data_path.exists()
            && let Err(e) = (|| -> std::io::Result<()> {
                let mut existing = File::open(&data_path)?;
                std::io::copy(&mut existing, &mut file)?;
                Ok(())
            })()
        {
            drop(file);
            let _ = fs::remove_file(&staged_path);
            return Err(e);
        }

        let mut known = self.known_hashes.clone();
        let stage_res: std::io::Result<(u64, u64, usize)> = async {
            let mut stream = TcpStream::connect(self.primary_addr).await?;
            let mut server_nonce = [0u8; 32];
            stream.read_exact(&mut server_nonce).await?;
            let client_nonce: [u8; 32] = rand::random();
            let mac = handshake_mac(&self.secret, b"replica", &server_nonce, &client_nonce);
            stream
                .write_all(&[REPL_MAGIC.as_slice(), &client_nonce, &mac].concat())
                .await?;
            let mut proof = [0u8; 32];
            stream
                .read_exact(&mut proof)
                .await
                .map_err(|_| denied("primary rejected the replication secret"))?;
            let expected = handshake_mac(&self.secret, b"primary", &server_nonce, &client_nonce);
            if !mac_matches(&proof, &expected) {
                return Err(denied("primary does not know the replication secret"));
            }

            stream.write_u32(self.known_hashes.len() as u32).await?;
            for (&pid, hash) in &self.known_hashes {
                stream.write_u64(pid).await?;
                stream.write_all(hash).await?;
            }
            stream.flush().await?;

            let mut magic = [0u8; 4];
            stream.read_exact(&mut magic).await?;
            if &magic != REPL_MAGIC {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "bad replication response magic",
                ));
            }
            let generation = stream.read_u64().await?;
            let total_pages = stream.read_u64().await?;
            let delta_count = stream.read_u32().await? as usize;

            file.set_len(total_pages * PAGE_SIZE as u64)?;

            let mut deferred_sbs: Vec<(PageId, [u8; PAGE_SIZE])> = Vec::new();
            let mut page = [0u8; PAGE_SIZE];
            for _ in 0..delta_count {
                let pid = stream.read_u64().await?;
                stream.read_exact(&mut page).await?;
                if pid < FIRST_DATA_PAGE {
                    if !page.iter().all(|&b| b == 0) {
                        deferred_sbs.push((pid, page));
                    }
                } else {
                    file.seek(SeekFrom::Start(pid * PAGE_SIZE as u64))?;
                    file.write_all(&page)?;
                    known.insert(pid, Sha256::digest(page).into());
                }
            }
            file.sync_all()?;

            let updated_sb_pids: Vec<PageId> = deferred_sbs.iter().map(|(pid, _)| *pid).collect();
            for (pid, sb_page) in deferred_sbs {
                file.seek(SeekFrom::Start(pid * PAGE_SIZE as u64))?;
                file.write_all(&sb_page)?;
                known.insert(pid, Sha256::digest(sb_page).into());
            }
            if !updated_sb_pids.is_empty() {
                let zero_page = [0u8; PAGE_SIZE];
                for slot in 0..FIRST_DATA_PAGE {
                    if !updated_sb_pids.contains(&slot) {
                        file.seek(SeekFrom::Start(slot * PAGE_SIZE as u64))?;
                        file.write_all(&zero_page)?;
                        known.remove(&slot);
                    }
                }
            }
            file.sync_all()?;
            known.retain(|&pid, _| pid < total_pages);
            Ok((generation, total_pages, delta_count))
        }
        .await;
        drop(file);

        let (generation, total_pages, delta_count) = match stage_res {
            Ok(v) => v,
            Err(e) => {
                let _ = fs::remove_file(&staged_path);
                return Err(e);
            }
        };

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
            Err(e) => {
                let _ = fs::remove_file(&staged_path);
                return Err(e);
            }
        };

        if let Err(e) = fs::rename(&staged_path, &data_path) {
            let _ = fs::remove_file(&staged_path);
            if parked_wal {
                let _ = fs::rename(&wal_bak, &wal_path);
            }
            return Err(e);
        }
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
        self.known_hashes = known;
        self.known_file_sig = file_sig(&data_path);
        self.store = Some(reopened);

        Ok(ReplicaSyncReport {
            generation,
            pages_received: delta_count,
            total_pages,
        })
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
