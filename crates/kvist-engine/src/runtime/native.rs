use std::fs::OpenOptions;
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::Utc;
use kvist_core::{
    BranchLifecycleState, ComputeConfig, ComputeHandle, ComputeRuntime, KvistError, Result,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::Command;

use crate::pg_bin::PostgresBinaries;

/// Native local PostgreSQL process runtime tuned for sub-150ms cold start
/// and < 2ms freeze/thaw via POSIX process-group signaling.
pub struct NativePostgresRuntime {
    bins: PostgresBinaries,
}

impl NativePostgresRuntime {
    pub fn new(bins: PostgresBinaries) -> Self {
        Self { bins }
    }

    pub fn discover() -> Result<Self> {
        Ok(Self::new(PostgresBinaries::discover()?))
    }

    pub fn binaries(&self) -> &PostgresBinaries {
        &self.bins
    }

    /// Allocate an ephemeral unused TCP port on 127.0.0.1.
    pub fn allocate_port() -> Result<u16> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| KvistError::Runtime(format!("failed to bind ephemeral port: {e}")))?;
        let port = listener
            .local_addr()
            .map_err(|e| KvistError::Runtime(format!("failed to read ephemeral port: {e}")))?
            .port();
        Ok(port)
    }

    /// Initialize a clean PostgreSQL cluster at `pgdata_dir`.
    /// When `postgres_password` is `Some`, configures SCRAM-SHA-256 authentication on TCP
    /// (`127.0.0.1` / `::1`) while keeping local Unix socket `trust` for internal admin ops.
    pub async fn init_cluster(
        &self,
        pgdata_dir: &Path,
        postgres_password: Option<&str>,
    ) -> Result<()> {
        if let Some(parent) = pgdata_dir.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let mut cmd = Command::new(&self.bins.initdb);
        cmd.args([
            "-D",
            pgdata_dir
                .to_str()
                .ok_or_else(|| KvistError::Runtime("pgdata path is not valid UTF-8".into()))?,
            "-U",
            "postgres",
            "--encoding=UTF8",
            "--no-sync",
        ]);

        let pwfile_path = if let Some(pw) = postgres_password.filter(|s| !s.is_empty()) {
            let tmp = std::env::temp_dir().join(format!("kvist-pw-{}", uuid::Uuid::now_v7()));
            tokio::fs::write(&tmp, format!("{pw}\n")).await?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
            }
            cmd.args([
                "--auth-local=trust",
                "--auth-host=scram-sha-256",
                "--pwfile",
                tmp.to_str().unwrap_or_default(),
            ]);
            Some(tmp)
        } else {
            cmd.arg("--auth=trust");
            None
        };

        let output = cmd
            .output()
            .await
            .map_err(|e| KvistError::Runtime(format!("failed to run initdb: {e}")))?;

        if let Some(ref p) = pwfile_path {
            let _ = tokio::fs::remove_file(p).await;
        }

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            return Err(KvistError::Runtime(format!(
                "initdb failed: {} {}",
                stderr.trim(),
                stdout.trim()
            )));
        }

        Self::write_pg_hba(pgdata_dir, postgres_password.is_some_and(|s| !s.is_empty())).await?;
        Ok(())
    }

    /// Write Kvist's managed `pg_hba.conf`. When `require_password` is true, TCP connections
    /// (including through `kvist-proxy`) require SCRAM-SHA-256 for `postgres` and all roles.
    pub async fn write_pg_hba(pgdata_dir: &Path, require_password: bool) -> Result<()> {
        let host_postgres_auth = if require_password {
            "scram-sha-256"
        } else {
            "trust"
        };
        let hba = [
            "# Kvist managed pg_hba.conf",
            "local   all             postgres                                trust",
            &format!(
                "host    all             postgres        127.0.0.1/32            {host_postgres_auth}"
            ),
            &format!(
                "host    all             postgres        ::1/128                 {host_postgres_auth}"
            ),
            "local   all             all                                     scram-sha-256",
            "host    all             all             127.0.0.1/32            scram-sha-256",
            "host    all             all             ::1/128                 scram-sha-256",
            "local   replication     all                                     trust",
            "host    replication     all             127.0.0.1/32            trust",
            "host    replication     all             ::1/128                 trust",
            "",
        ]
        .join("\n");
        tokio::fs::write(pgdata_dir.join("pg_hba.conf"), hba).await?;
        Ok(())
    }

    /// Ensure the running cluster's `postgres` superuser password matches `password` by applying
    /// `ALTER ROLE postgres` over the local Unix domain socket (where `local postgres trust` applies).
    pub async fn sync_postgres_password(
        &self,
        socket_dir: &Path,
        port: u16,
        password: &str,
    ) -> Result<()> {
        let escaped = password.replace('\'', "''");
        let sql_stmt = format!(
            "SET password_encryption = 'scram-sha-256'; ALTER ROLE postgres WITH PASSWORD '{escaped}';"
        );
        let psql_bin = self.bins.bin_dir.join("psql");
        let output = Command::new(&psql_bin)
            .args([
                "-h",
                socket_dir
                    .to_str()
                    .ok_or_else(|| KvistError::Runtime("socket_dir not UTF-8".into()))?,
                "-p",
                &port.to_string(),
                "-U",
                "postgres",
                "-d",
                "postgres",
                "-v",
                "ON_ERROR_STOP=1",
                "-c",
                &sql_stmt,
            ])
            .output()
            .await
            .map_err(|e| {
                KvistError::Runtime(format!("failed running psql to set password: {e}"))
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(KvistError::Runtime(format!(
                "failed setting postgres SCRAM password: {}",
                stderr.trim()
            )));
        }
        Ok(())
    }

    /// Briefly freeze a running PostgreSQL process group (`SIGSTOP`) around a non-atomic COW
    /// operation (e.g. APFS clonefile) and immediately thaw (`SIGCONT`) in ~1–3ms.
    #[cfg(unix)]
    pub fn pause_process_group(pid: u32) -> Result<()> {
        send_signal_to_pgid(pid, libc::SIGSTOP)
    }

    #[cfg(unix)]
    pub fn resume_process_group(pid: u32) -> Result<()> {
        send_signal_to_pgid(pid, libc::SIGCONT)
    }

    /// Wait until PostgreSQL accepts TCP connections and completes the v3 Startup handshake,
    /// polling every 2ms in-process (avoiding ~100ms subprocess spawn overhead of `pg_isready`).
    pub async fn wait_until_ready(
        port: u16,
        pid: u32,
        log_file: &Path,
        timeout: Duration,
    ) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();

        loop {
            match probe_pg_wire_ready(addr).await {
                ProbeOutcome::Ready => return Ok(()),
                ProbeOutcome::Starting | ProbeOutcome::ConnectRefused => {}
                ProbeOutcome::Fatal(msg) => {
                    return Err(KvistError::Runtime(format!(
                        "postgres rejected probe on port {port}: {msg}"
                    )));
                }
            }

            if !is_pid_alive(pid) {
                let log_tail = read_log_tail(log_file, 2000).await;
                return Err(KvistError::Runtime(format!(
                    "postgres (pid {pid}) exited before becoming ready.\n{log_tail}"
                )));
            }

            if Instant::now() >= deadline {
                let log_tail = read_log_tail(log_file, 2000).await;
                return Err(KvistError::Runtime(format!(
                    "timed out waiting for postgres (pid {pid}) on port {port}.\n{log_tail}"
                )));
            }

            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

#[async_trait]
impl ComputeRuntime for NativePostgresRuntime {
    fn runtime_name(&self) -> &'static str {
        "native-postgres"
    }

    async fn start(&self, config: &ComputeConfig) -> Result<ComputeHandle> {
        tokio::fs::create_dir_all(&config.socket_dir).await?;
        if let Some(parent) = config.log_file.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        // Reap any lingering postmaster from a previous crash before removing postmaster.pid
        // so we never launch two postmasters against the same PGDATA directory.
        let pid_file = config.pgdata_dir.join("postmaster.pid");
        if pid_file.exists() {
            #[cfg(unix)]
            if let Ok(content) = tokio::fs::read_to_string(&pid_file).await
                && let Some(first_line) = content.lines().next()
                && let Ok(old_pid) = first_line.trim().parse::<i32>()
                && old_pid > 1
            {
                let alive = unsafe { libc::kill(old_pid, 0) == 0 };
                if alive {
                    tracing::warn!(pid = old_pid, "reaping lingering postmaster before startup");
                    unsafe {
                        libc::kill(old_pid, libc::SIGINT);
                    }
                    let deadline = Instant::now() + Duration::from_secs(3);
                    while Instant::now() < deadline {
                        if unsafe { libc::kill(old_pid, 0) != 0 } {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    if unsafe { libc::kill(old_pid, 0) == 0 } {
                        unsafe {
                            libc::kill(old_pid, libc::SIGKILL);
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            }
            let _ = tokio::fs::remove_file(&pid_file).await;
        }

        let log_out = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&config.log_file)?;
        let log_err = log_out.try_clone()?;

        let mut cmd = Command::new(&self.bins.postgres);
        cmd.arg("-D")
            .arg(&config.pgdata_dir)
            .arg("-p")
            .arg(config.port.to_string())
            .arg("-h")
            .arg(&config.listen_host)
            .arg("-k")
            .arg(&config.socket_dir)
            .args([
                "-c",
                "logging_collector=off",
                "-c",
                "max_wal_senders=8",
                "-c",
                "wal_keep_size=64MB",
                "-c",
                "hot_standby=on",
                "-c",
                "ssl=off",
            ])
            .arg("-c")
            .arg(format!("wal_level={}", config.wal_level.as_str()))
            .arg("-c")
            .arg(format!("shared_buffers={}", config.shared_buffers))
            .arg("-c")
            .arg(format!("max_connections={}", config.max_connections));

        if let Some(ref work_mem) = config.work_mem {
            cmd.arg("-c").arg(format!("work_mem={work_mem}"));
        }

        if self.bins.has_pg_stat_statements {
            cmd.args(["-c", "shared_preload_libraries=pg_stat_statements"]);
        }

        if config.ephemeral_tuning {
            cmd.args([
                "-c",
                "fsync=off",
                "-c",
                "synchronous_commit=off",
                "-c",
                "autovacuum=off",
                "-c",
                "checkpoint_timeout=30min",
                "-c",
                "max_wal_size=256MB",
            ]);
        }

        if let Some(ref conninfo) = config.primary_conninfo {
            cmd.arg("-c").arg(format!("primary_conninfo={conninfo}"));
        }

        if let Some(ref wal_dir) = config.wal_archive_dir {
            tokio::fs::create_dir_all(wal_dir).await?;
            let wal_str = wal_dir
                .to_str()
                .ok_or_else(|| KvistError::Runtime("wal_archive_dir is not valid UTF-8".into()))?;
            let escaped = wal_str.replace('\'', "'\\''");
            // Succeed if already archived; otherwise copy + atomic mv and propagate real I/O failures
            // so PostgreSQL retries instead of silently recycling unarchived WAL segments.
            let archive_cmd = format!(
                "test -f '{escaped}/%f' || (cp '%p' '{escaped}/%f.tmp' && mv '{escaped}/%f.tmp' '{escaped}/%f')"
            );
            cmd.args([
                "-c",
                "archive_mode=on",
                "-c",
                "archive_timeout=60",
                "-c",
                &format!("archive_command={archive_cmd}"),
            ]);
        }

        cmd.stdin(Stdio::null())
            .stdout(Stdio::from(log_out))
            .stderr(Stdio::from(log_err));

        // Put postgres into its own process group so SIGSTOP/SIGCONT/SIGTERM target
        // the entire branch process tree cleanly without affecting the Kvist server.
        #[cfg(unix)]
        unsafe {
            cmd.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }

        let child = cmd
            .spawn()
            .map_err(|e| KvistError::Runtime(format!("failed to spawn postgres: {e}")))?;

        let pid = child
            .id()
            .ok_or_else(|| KvistError::Runtime("spawned postgres had no pid".into()))?;

        // Reap the Child handle asynchronously so stopped processes don't stay zombies.
        tokio::spawn(async move {
            let mut child = child;
            let _ = child.wait().await;
        });

        if let Err(err) =
            Self::wait_until_ready(config.port, pid, &config.log_file, Duration::from_secs(30))
                .await
        {
            // Never leave a timed-out or failed Postgres child running in the background.
            #[cfg(unix)]
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
                libc::kill(pid as i32, libc::SIGKILL);
            }
            return Err(err);
        }

        Ok(ComputeHandle {
            branch_id: config.branch_id.clone(),
            pid,
            port: config.port,
            pgdata_dir: config.pgdata_dir.clone(),
            socket_dir: config.socket_dir.clone(),
            state: BranchLifecycleState::Running,
            started_at: Utc::now(),
        })
    }

    async fn freeze(&self, handle: &ComputeHandle) -> Result<()> {
        #[cfg(unix)]
        {
            if !is_pid_alive(handle.pid) {
                return Err(KvistError::Runtime(format!(
                    "cannot freeze dead branch {} (pid {})",
                    handle.branch_id, handle.pid
                )));
            }
            send_signal_to_pgid(handle.pid, libc::SIGSTOP)?;
        }
        Ok(())
    }

    async fn thaw(&self, handle: &ComputeHandle) -> Result<()> {
        #[cfg(unix)]
        {
            if !is_pid_alive(handle.pid) {
                return Err(KvistError::Runtime(format!(
                    "cannot thaw dead branch {} (pid {})",
                    handle.branch_id, handle.pid
                )));
            }
            send_signal_to_pgid(handle.pid, libc::SIGCONT)?;
        }
        Ok(())
    }

    async fn stop(&self, handle: &ComputeHandle) -> Result<()> {
        #[cfg(unix)]
        {
            if !is_pid_alive(handle.pid) {
                return Ok(());
            }
            // Ensure frozen processes can receive SIGTERM/SIGINT cleanly.
            let _ = send_signal_to_pgid(handle.pid, libc::SIGCONT);
            // PostgreSQL interprets SIGINT as "Fast Shutdown" (clean checkpoint + DB_SHUTDOWNED,
            // terminating active sessions immediately so next cold start skips WAL recovery!).
            unsafe {
                libc::kill(handle.pid as libc::pid_t, libc::SIGINT);
            }

            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if !is_pid_alive(handle.pid) {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }

            // Escalate to SIGKILL on the process group if hung.
            let _ = send_signal_to_pgid(handle.pid, libc::SIGKILL);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }

    async fn is_alive(&self, handle: &ComputeHandle) -> bool {
        is_pid_alive(handle.pid)
    }
}

enum ProbeOutcome {
    Ready,
    Starting,
    ConnectRefused,
    Fatal(String),
}

/// Fast in-process PostgreSQL v3 StartupMessage probe (~0.2ms).
async fn probe_pg_wire_ready(addr: SocketAddr) -> ProbeOutcome {
    let Ok(Ok(mut stream)) =
        tokio::time::timeout(Duration::from_millis(250), TcpStream::connect(addr)).await
    else {
        return ProbeOutcome::ConnectRefused;
    };

    // Minimal v3 StartupMessage: len (4) + version 3.0 (4) + "user\0postgres\0database\0postgres\0\0"
    let params = b"user\0postgres\0database\0postgres\0\0";
    let total_len = (4 + 4 + params.len()) as u32;
    let mut msg = Vec::with_capacity(total_len as usize);
    msg.extend_from_slice(&total_len.to_be_bytes());
    msg.extend_from_slice(&196608u32.to_be_bytes()); // protocol 3.0
    msg.extend_from_slice(params);

    if stream.write_all(&msg).await.is_err() {
        return ProbeOutcome::Starting;
    }

    let mut header = [0u8; 5];
    match tokio::time::timeout(Duration::from_millis(250), stream.read_exact(&mut header)).await {
        Ok(Ok(_)) => {
            let tag = header[0];
            let payload_len =
                u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
            let body_len = payload_len.saturating_sub(4).min(4096);
            let mut body = vec![0u8; body_len];
            let _ = stream.read_exact(&mut body).await;

            if tag == b'R' {
                // Cleanly send Terminate ('X') so postgres doesn't log abrupt EOF.
                let _ = stream.write_all(b"X\0\0\0\x04").await;
                return ProbeOutcome::Ready;
            }
            if tag == b'E' {
                let text = String::from_utf8_lossy(&body);
                // 57P03 = cannot_connect_now (starting up / recovering)
                if text.contains("57P03") || text.contains("starting up") {
                    return ProbeOutcome::Starting;
                }
                return ProbeOutcome::Fatal(text.replace('\0', " "));
            }
            ProbeOutcome::Ready
        }
        _ => ProbeOutcome::Starting,
    }
}

#[cfg(unix)]
fn send_signal_to_pgid(pid: u32, sig: libc::c_int) -> Result<()> {
    let pgid = -(pid as libc::pid_t);
    let rc = unsafe { libc::kill(pgid, sig) };
    if rc == 0 {
        return Ok(());
    }
    // Fallback to signaling just the leader pid if pgid differs.
    let rc2 = unsafe { libc::kill(pid as libc::pid_t, sig) };
    if rc2 == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    Err(KvistError::Runtime(format!(
        "kill(pid={pid}, sig={sig}) failed: {err}"
    )))
}

#[cfg(unix)]
pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    errno == libc::EPERM
}

#[cfg(not(unix))]
pub fn is_pid_alive(_pid: u32) -> bool {
    false
}

async fn read_log_tail(path: &Path, max_bytes: usize) -> String {
    match tokio::fs::read(path).await {
        Ok(bytes) => {
            let start = bytes.len().saturating_sub(max_bytes);
            String::from_utf8_lossy(&bytes[start..]).trim().to_string()
        }
        Err(_) => String::new(),
    }
}
