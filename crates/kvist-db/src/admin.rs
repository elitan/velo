//! Branch management for the standalone `kvistdb` server, outside SQL.
//!
//! The server listens on a Unix socket inside its data directory and the `kvistdb branch` commands
//! talk to it there. Access is controlled by file permissions, so a client that only has a database
//! connection string cannot create, reset, delete or open other branches.
//!
//! The protocol is one line of JSON each way: a [`BranchCommand`], answered by `{"ok": ...}` or
//! `{"error": "..."}`. The TypeScript SDK (`packages/kvist-live`) uses it too.

use std::fs::{File, TryLockError};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use kvist_core::naming::normalize_slug;
use kvist_sql::commit_touches_catalog;
use kvist_sql::types::parse_as_of_timestamp_ms;
use kvist_store::{CommitId, KvistStore, StoreError};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

use crate::tiering::hmac_sha256;

const SOCKET_FILE: &str = "kvistdb.sock";
const LOCK_FILE: &str = "kvistdb.lock";
const SECRET_FILE: &str = "kvistdb.secret";
/// The operating system limit for socket paths, without the ending zero byte.
const MAX_SOCKET_PATH: usize = if cfg!(target_os = "linux") { 107 } else { 103 };
const MAX_REQUEST_BYTES: u64 = 16 * 1024;
const MAX_COMMITS: usize = 500;
const DEFAULT_BRANCH: &str = "main";

/// One branch command, sent as a single line of JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum BranchCommand {
    Create {
        name: String,
        from: String,
        /// Point in the source branch's history: `-5m`, `-2h` or a timestamp.
        #[serde(default)]
        at: Option<String>,
        /// Exact commit in the source branch's history. Cannot be combined with `at`.
        #[serde(default)]
        at_commit: Option<u64>,
    },
    List,
    /// The newest commits on one branch.
    Commits {
        name: String,
        limit: usize,
    },
    Url {
        name: String,
    },
    Reset {
        name: String,
        from: String,
    },
    Delete {
        name: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reply {
    Ok(serde_json::Value),
    Error(String),
}

/// Entry in the reply to [`BranchCommand::List`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchEntry {
    pub name: String,
    pub head_commit: u64,
}

/// Entry in the reply to [`BranchCommand::Commits`], newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitEntry {
    pub commit_id: u64,
    pub parent_id: Option<u64>,
    pub timestamp_ms: u64,
    pub message: String,
    /// The commit changed a table, view or enum definition.
    pub is_ddl: bool,
}

/// Derives one password per branch from a secret stored next to the data.
///
/// Nothing has to be kept in sync with the branch list, and `kvistdb branch url` can always print
/// the connection string again. The branch id is part of the input, so a deleted branch's
/// password does not open a later branch with the same name.
#[derive(Clone)]
pub struct BranchPasswords {
    secret: Arc<[u8]>,
    store: KvistStore,
}

impl BranchPasswords {
    /// Load the secret from `data_dir`, creating it (readable by the owner only) on first start.
    /// Uses a unique `O_EXCL` temporary file and non-overwriting `hard_link` publication so
    /// concurrent processes can never truncate or clobber an existing secret.
    pub fn load_or_create(data_dir: &Path, store: KvistStore) -> std::io::Result<Self> {
        let path = data_dir.join(SECRET_FILE);
        let secret = match std::fs::read(&path) {
            Ok(s) if s.len() == 32 => {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
                s
            }
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("{} is damaged", path.display()),
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut s = vec![0u8; 32];
                rand::rng().fill_bytes(&mut s);
                let nonce: u64 = rand::random();
                let tmp = data_dir.join(format!(
                    "{SECRET_FILE}.tmp.{}.{nonce:016x}",
                    std::process::id()
                ));
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&tmp)?;
                if let Err(err) = f.write_all(&s).and_then(|()| f.sync_all()) {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(err);
                }
                drop(f);
                match std::fs::hard_link(&tmp, &path) {
                    Ok(()) => {
                        let _ = std::fs::remove_file(&tmp);
                        #[cfg(unix)]
                        if let Ok(dir) = std::fs::File::open(data_dir) {
                            let _ = dir.sync_all();
                        }
                        s
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        let _ = std::fs::remove_file(&tmp);
                        let existing = std::fs::read(&path)?;
                        if existing.len() != 32 {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                format!("{} is damaged", path.display()),
                            ));
                        }
                        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
                        existing
                    }
                    Err(e) => {
                        let _ = std::fs::remove_file(&tmp);
                        return Err(e);
                    }
                }
            }
            Err(e) => return Err(e),
        };
        Ok(Self {
            secret: secret.into(),
            store,
        })
    }

    /// Password for `branch`, or `None` if it does not exist.
    pub fn password_for(&self, branch: &str) -> Option<String> {
        self.password_for_version(branch, 0)
    }

    /// Password for `branch` at rotation `version`, or `None` if it does not exist.
    /// Version `0` matches [`Self::password_for`] (standalone `kvistdb` default).
    pub fn password_for_version(&self, branch: &str, version: u64) -> Option<String> {
        let id = self.store.branch_id(branch)?;
        let input = if version == 0 {
            format!("{id}:{branch}")
        } else {
            format!("{id}:{branch}:v{version}")
        };
        let mac = hmac_sha256(&self.secret, input.as_bytes());
        Some(URL_SAFE_NO_PAD.encode(&mac[..24]))
    }
}

/// Serves [`BranchCommand`]s for a running `kvistdb`.
pub struct AdminServer {
    listener: UnixListener,
    path: PathBuf,
    store: KvistStore,
    passwords: Option<BranchPasswords>,
    pg_addr: SocketAddr,
}

/// Claim `data_dir` for this process, or fail if another server is using it. Call this before
/// opening the store and keep the result: the lock ends when it is dropped or the process exits.
pub fn lock_data_dir(data_dir: &Path) -> std::io::Result<File> {
    // Other users must not read the data files or connect to the socket, which would get around
    // branch passwords. Explicitly tighten existing directories as well (DirBuilder::mode only
    // applies when creating a new directory).
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(data_dir)?;
    std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o700))?;
    for name in ["kvist.data", "kvist.wal"] {
        // Created by an older version.
        let path = data_dir.join(name);
        if path.exists() {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(data_dir.join(LOCK_FILE))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            format!("kvistdb is already running on {}", data_dir.display()),
        )),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// A path short enough for a Unix socket's `sun_path` buffer.
///
/// When `data_dir/kvistdb.sock` fits within [`MAX_SOCKET_PATH`], this uses it directly.
/// Otherwise it creates a private (`0700`) temporary directory containing a symlink `d -> data_dir`
/// so `bind`/`connect` traverses a short path while the real socket stays inside `data_dir`.
/// Dropping the guard removes the symlink and temporary directory immediately.
struct ShortSocketPath {
    path: PathBuf,
    temp_dir: Option<PathBuf>,
}

impl ShortSocketPath {
    fn new(data_dir: &Path) -> std::io::Result<Self> {
        let direct = data_dir.join(SOCKET_FILE);
        if direct.as_os_str().len() <= MAX_SOCKET_PATH {
            return Ok(Self {
                path: direct,
                temp_dir: None,
            });
        }
        let canonical = std::fs::canonicalize(data_dir)?;
        let canonical_sock = canonical.join(SOCKET_FILE);
        if canonical_sock.as_os_str().len() <= MAX_SOCKET_PATH {
            return Ok(Self {
                path: canonical_sock,
                temp_dir: None,
            });
        }

        let mut last_err = None;
        let mut bytes = [0u8; 8];
        for base in candidate_temp_dirs() {
            for _ in 0..16 {
                rand::rng().fill_bytes(&mut bytes);
                let name = format!("kv-{:016x}", u64::from_ne_bytes(bytes));
                let dir = base.join(name);
                let link = dir.join("d");
                let sock = link.join(SOCKET_FILE);
                if sock.as_os_str().len() > MAX_SOCKET_PATH {
                    break;
                }
                match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                    Ok(()) => {
                        if let Err(e) = std::os::unix::fs::symlink(&canonical, &link) {
                            let _ = std::fs::remove_dir(&dir);
                            last_err = Some(e);
                            break;
                        }
                        return Ok(Self {
                            path: sock,
                            temp_dir: Some(dir),
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => {
                        last_err = Some(e);
                        break;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "cannot create a short temporary symlink for socket in {}",
                    data_dir.display()
                ),
            )
        }))
    }
}

impl Drop for ShortSocketPath {
    fn drop(&mut self) {
        if let Some(dir) = self.temp_dir.take() {
            // Unlink the symlink itself before removing the directory; never recurse.
            let _ = std::fs::remove_file(dir.join("d"));
            let _ = std::fs::remove_dir(&dir);
        }
    }
}

/// Only place ephemeral symlink directories inside an absolute parent directory where another user
/// cannot rename or replace our `0700` child directory:
/// - owned by our effective UID and not group/world-writable (`mode & 0o022 == 0`), or
/// - sticky (`0o1000`) and owned by root or our effective UID (such as `/tmp`).
fn is_safe_temp_parent(dir: &Path) -> bool {
    if !dir.is_absolute() {
        return false;
    }
    let Ok(meta) = std::fs::metadata(dir) else {
        return false;
    };
    if !meta.is_dir() {
        return false;
    }
    let uid = meta.uid();
    let mode = meta.mode() & 0o7777;
    // SAFETY: `geteuid` has no preconditions and always succeeds.
    let euid = unsafe { libc::geteuid() };
    let private_to_owner = uid == euid && (mode & 0o022) == 0;
    let sticky_shared = (mode & 0o1000) != 0 && (uid == 0 || uid == euid);
    private_to_owner || sticky_shared
}

fn candidate_temp_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for candidate in [
        std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from),
        Some(std::env::temp_dir()),
        Some(PathBuf::from("/tmp")),
    ]
    .into_iter()
    .flatten()
    {
        if !dirs.contains(&candidate) && is_safe_temp_parent(&candidate) {
            dirs.push(candidate);
        }
    }
    dirs
}

impl AdminServer {
    /// Bind the socket in `data_dir`, which must be locked with [`lock_data_dir`]. `passwords: None` prints connection strings without one.
    pub fn bind(
        data_dir: &Path,
        store: KvistStore,
        passwords: Option<BranchPasswords>,
        pg_addr: SocketAddr,
    ) -> std::io::Result<Self> {
        let real_dir = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
        let path = real_dir.join(SOCKET_FILE);
        // Left behind by a server that was killed.
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_socket()) {
            std::fs::remove_file(&path)?;
        }
        let bind_path = ShortSocketPath::new(data_dir)?;
        let listener = StdUnixListener::bind(&bind_path.path)?;
        drop(bind_path);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener: UnixListener::from_std(listener)?,
            path,
            store,
            passwords,
            pg_addr,
        })
    }

    pub async fn serve(self) {
        let this = Arc::new(self);
        loop {
            let stream = match this.listener.accept().await {
                Ok((stream, _)) => stream,
                Err(e) => {
                    tracing::warn!(error = %e, "branch command socket failed to accept");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let this = Arc::clone(&this);
            tokio::spawn(async move {
                let (rd, mut wr) = stream.into_split();
                let mut line = String::new();
                let mut rd = tokio::io::BufReader::new(rd.take(MAX_REQUEST_BYTES));
                if rd.read_line(&mut line).await.is_err() {
                    return;
                }
                let reply = match serde_json::from_str::<BranchCommand>(&line) {
                    Ok(cmd) => tokio::task::spawn_blocking(move || this.run(cmd))
                        .await
                        .unwrap_or_else(|e| Err(e.to_string())),
                    Err(e) => Err(format!("invalid request: {e}")),
                };
                let reply = match reply {
                    Ok(s) => Reply::Ok(s),
                    Err(s) => Reply::Error(s),
                };
                if let Ok(mut out) = serde_json::to_vec(&reply) {
                    out.push(b'\n');
                    let _ = wr.write_all(&out).await;
                }
            });
        }
    }

    /// `create` stores names in lower case, so accept `MyAgent` for `myagent` everywhere. Branches
    /// made by older versions can have other names; those match exactly.
    fn find(&self, name: String) -> String {
        if self.store.branch_id(&name).is_some() {
            return name;
        }
        normalize_slug(&name).unwrap_or(name)
    }

    fn run(&self, cmd: BranchCommand) -> Result<serde_json::Value, String> {
        match cmd {
            BranchCommand::Create {
                name,
                from,
                at,
                at_commit,
            } => {
                let name = normalize_slug(&name).map_err(|e| e.to_string())?;
                let from = self.find(from);
                let now = chrono::Utc::now().timestamp_millis().max(0) as u64;
                match (at, at_commit) {
                    (Some(_), Some(_)) => return Err("use either at or at_commit".into()),
                    (Some(at), None) => {
                        let ts = parse_as_of_timestamp_ms(&at, now).map_err(|e| e.to_string())?;
                        match self.store.create_branch_at_time(&name, &from, ts) {
                            Err(StoreError::BeforeHistory { oldest_ms, .. }) => {
                                let oldest =
                                    chrono::DateTime::from_timestamp_millis(oldest_ms as i64)
                                        .unwrap_or_default();
                                return Err(format!(
                                    "{from} has no history that far back; it starts at {}",
                                    oldest.format("%Y-%m-%d %H:%M:%S UTC")
                                ));
                            }
                            created => created,
                        }
                    }
                    (None, Some(commit)) => {
                        let commit = CommitId(commit);
                        if !self
                            .store
                            .branch_contains_commit(&from, commit)
                            .map_err(|e| e.to_string())?
                        {
                            return Err(format!(
                                "commit {} is not in the history of {from}",
                                commit.0
                            ));
                        }
                        self.store.create_branch_at_commit(&name, commit, now)
                    }
                    (None, None) => self.store.create_branch(&name, &from),
                }
                .map_err(|e| e.to_string())?;
                self.url(&name).map(Into::into)
            }
            BranchCommand::List => to_value(
                &self
                    .store
                    .list_branches()
                    .into_iter()
                    .map(|b| BranchEntry {
                        name: b.name,
                        head_commit: b.head.0,
                    })
                    .collect::<Vec<_>>(),
            ),
            BranchCommand::Commits { name, limit } => to_value(
                &self
                    .store
                    .commit_history(&self.find(name), limit.min(MAX_COMMITS))
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .map(|c| CommitEntry {
                        is_ddl: commit_touches_catalog(&self.store, &c),
                        commit_id: c.id.0,
                        parent_id: c.parent.map(|p| p.0),
                        timestamp_ms: c.timestamp_ms,
                        message: c.message,
                    })
                    .collect::<Vec<_>>(),
            ),
            BranchCommand::Url { name } => self.url(&self.find(name)).map(Into::into),
            BranchCommand::Reset { name, from } => {
                let (name, from) = (self.find(name), self.find(from));
                if name == from {
                    return Err(format!(
                        "cannot reset '{name}' to itself; pass another branch with --from"
                    ));
                }
                self.store
                    .reset_branch_to_branch(&name, &from)
                    .map_err(|e| e.to_string())?;
                Ok(format!("Reset {name} to {from}").into())
            }
            BranchCommand::Delete { name } => {
                let name = self.find(name);
                self.store.delete_branch(&name).map_err(|e| e.to_string())?;
                Ok(format!("Deleted {name}").into())
            }
        }
    }

    fn url(&self, branch: &str) -> Result<String, String> {
        self.store.branch_head(branch).map_err(|e| e.to_string())?;
        let user = if branch == DEFAULT_BRANCH {
            "postgres".to_string()
        } else {
            format!("postgres%40{branch}")
        };
        let password = match &self.passwords {
            Some(p) => format!(
                ":{}",
                p.password_for(branch)
                    .ok_or_else(|| format!("branch not found: {branch}"))?
            ),
            None => String::new(),
        };
        // A wildcard listen address is not something a client can connect to.
        let mut addr = self.pg_addr;
        if addr.ip().is_unspecified() {
            addr.set_ip(match addr.ip() {
                IpAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
                IpAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
            });
        }
        Ok(format!("postgresql://{user}{password}@{addr}/postgres"))
    }
}

fn to_value<T: Serialize>(v: &T) -> Result<serde_json::Value, String> {
    serde_json::to_value(v).map_err(|e| e.to_string())
}

impl Drop for AdminServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Send one command to the server running on `data_dir`.
pub fn send_command(data_dir: &Path, cmd: &BranchCommand) -> Result<serde_json::Value, String> {
    let cannot_reach = |e: std::io::Error| {
        format!(
            "cannot reach kvistdb on {} ({e}). Is the server running? \
             Use --data-dir if its data is somewhere else.",
            data_dir.display()
        )
    };
    let connect_path = ShortSocketPath::new(data_dir).map_err(cannot_reach)?;
    let mut stream = StdUnixStream::connect(&connect_path.path).map_err(cannot_reach)?;
    drop(connect_path);
    let mut line = serde_json::to_vec(cmd).map_err(|e| e.to_string())?;
    line.push(b'\n');
    stream.write_all(&line).map_err(|e| e.to_string())?;
    let mut reply = String::new();
    BufReader::new(stream.take(64 * 1024 * 1024))
        .read_line(&mut reply)
        .map_err(|e| e.to_string())?;
    match serde_json::from_str(&reply) {
        Ok(Reply::Ok(s)) => Ok(s),
        Ok(Reply::Error(s)) => Err(s),
        Err(_) => Err("kvistdb closed the connection without an answer".into()),
    }
}
