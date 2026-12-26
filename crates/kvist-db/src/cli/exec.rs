//! `kvistdb branch exec`: run a command with `DATABASE_URL` set to a branch.

use std::ffi::OsString;
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::unix::process::ExitStatusExt;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use serde::Serialize;
use tokio::signal::unix::{Signal, SignalKind, signal};

use super::{Backend, Branch};

#[derive(Debug, Clone)]
pub struct ExecOptions {
    pub name: String,
    pub from: Option<String>,
    pub ttl: Option<Duration>,
    /// Create the branch and delete it when the command ends.
    pub ephemeral: bool,
    pub program: OsString,
    pub args: Vec<OsString>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Report {
    pub branch: Branch,
    pub exit_code: u8,
    pub created: bool,
    pub deleted: bool,
}

/// Signals that would end this process before it deleted the branch.
struct Signals {
    int: Option<Signal>,
    quit: Option<Signal>,
    term: Option<Signal>,
    hup: Option<Signal>,
}

/// Handle a signal, unless this process was started to ignore it, for example by `nohup`. The child
/// then ignores it as well.
fn handle(kind: SignalKind) -> std::io::Result<Option<Signal>> {
    let mut current = std::mem::MaybeUninit::<libc::sigaction>::zeroed();
    // SAFETY: without a new action, this only writes the current one to `current`, for which all
    // zeroes is a valid value.
    let ignored = unsafe {
        libc::sigaction(kind.as_raw_value(), std::ptr::null(), current.as_mut_ptr()) == 0
            && current.assume_init().sa_sigaction == libc::SIG_IGN
    };
    (!ignored).then(|| signal(kind)).transpose()
}

async fn received(signal: &mut Option<Signal>) {
    match signal {
        Some(signal) => {
            signal.recv().await;
        }
        None => std::future::pending().await,
    }
}

impl Signals {
    fn new() -> std::io::Result<Self> {
        Ok(Self {
            int: handle(SignalKind::interrupt())?,
            quit: handle(SignalKind::quit())?,
            term: handle(SignalKind::terminate())?,
            hup: handle(SignalKind::hangup())?,
        })
    }

    async fn next(&mut self) -> i32 {
        tokio::select! {
            () = received(&mut self.int) => libc::SIGINT,
            () = received(&mut self.quit) => libc::SIGQUIT,
            () = received(&mut self.term) => libc::SIGTERM,
            () = received(&mut self.hup) => libc::SIGHUP,
        }
    }
}

/// Whether Ctrl-C in the terminal reaches this process, and with it the child, which is in the same
/// process group. Sending it again would look like a second Ctrl-C, which many programs take as an
/// order to stop without cleaning up.
fn terminal_signals_reach_child() -> bool {
    // Standard input may be a pipe although the command runs in a terminal.
    let Ok(terminal) = std::fs::File::open("/dev/tty") else {
        return false;
    };
    // SAFETY: both calls only read process state, and the file is still open.
    unsafe { libc::tcgetpgrp(terminal.as_raw_fd()) == libc::getpgrp() }
}

/// Print an error that does not replace the report, in the same form as other errors.
fn print_error(json: bool, message: &str) {
    if json {
        eprintln!("{}", serde_json::json!({ "error": message }));
    } else {
        eprintln!("Error: {message}");
    }
}

fn exit_code(status: ExitStatus) -> u8 {
    match (status.code(), status.signal()) {
        (Some(code), _) => code as u8,
        // The convention of shells.
        (None, Some(signal)) => 128u8.wrapping_add(signal as u8),
        (None, None) => 1,
    }
}

async fn run_command(
    options: &ExecOptions,
    branch: &Branch,
    url: &str,
    json: bool,
    signals: &mut Signals,
) -> u8 {
    let mut command = tokio::process::Command::new(&options.program);
    command
        .args(&options.args)
        .env("DATABASE_URL", url)
        .env("KVIST_BRANCH", &branch.name);
    if json {
        // Standard output is for the report.
        command.stdout(Stdio::from(std::io::stderr()));
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            let program = options.program.to_string_lossy();
            print_error(json, &format!("cannot run {program}: {e}"));
            return if e.kind() == ErrorKind::NotFound {
                127
            } else {
                126
            };
        }
    };
    let pid = child.id().map(|id| id as libc::pid_t);
    loop {
        let signal = tokio::select! {
            status = child.wait() => {
                return status.map_or(1, exit_code);
            }
            signal = signals.next() => signal,
        };
        let from_terminal = matches!(signal, libc::SIGINT | libc::SIGQUIT);
        if let Some(pid) = pid
            && !(from_terminal && terminal_signals_reach_child())
        {
            // SAFETY: the child has not been waited for, so the pid is still its own.
            unsafe { libc::kill(pid, signal) };
        }
    }
}

/// Let a branch that already existed live for at least `ttl` from now.
pub(super) fn extend_ttl(
    backend: &dyn Backend,
    branch: Branch,
    ttl: Option<Duration>,
) -> Result<Branch, String> {
    let Some(ttl) = ttl else {
        return Ok(branch);
    };
    // Someone may count on the branch staying, so a run only makes it live longer.
    let Some(expires_at) = &branch.expires_at else {
        eprintln!(
            "Using the existing branch {}, which does not expire; --ttl has no effect",
            branch.name
        );
        return Ok(branch);
    };
    let long_enough = chrono::DateTime::parse_from_rfc3339(expires_at).is_ok_and(|at| {
        (at.to_utc() - chrono::Utc::now())
            .to_std()
            .is_ok_and(|d| d >= ttl)
    });
    if long_enough {
        return Ok(branch);
    }
    backend.set_ttl(&branch.name, ttl)
}

/// Get the branch to run on. Returns it with whether it was created here.
fn prepare(backend: &dyn Backend, options: &ExecOptions) -> Result<(Branch, bool), String> {
    let name = &options.name;
    let reuse = |branch: Branch| -> Result<(Branch, bool), String> {
        if options.ephemeral {
            return Err(format!(
                "branch {} already exists; --ephemeral only deletes branches it created. \
                 Use another name, or leave out --ephemeral",
                branch.name
            ));
        }
        if options.from.is_some() {
            eprintln!(
                "Using the existing branch {}; --from has no effect",
                branch.name
            );
        }
        extend_ttl(backend, branch, options.ttl).map(|b| (b, false))
    };
    if let Some(branch) = backend.find(name)? {
        return reuse(branch);
    }
    match backend.create(name, options.from.as_deref(), None, options.ttl) {
        Ok(branch) => Ok((branch, true)),
        // Another process may have created it in the meantime.
        Err(e) if !options.ephemeral => match backend.find(name) {
            Ok(Some(branch)) => reuse(branch),
            _ => Err(e),
        },
        Err(e) => Err(e),
    }
}

/// Delete the branch this command created. A branch that is already gone is fine.
fn clean_up(backend: &dyn Backend, branch: &Branch) -> Result<(), String> {
    let Err(e) = backend.delete(&branch.name, Some(&branch.id)) else {
        return Ok(());
    };
    match backend.find(&branch.name) {
        Ok(None) => Ok(()),
        Ok(Some(now)) if now.id != branch.id => Ok(()),
        _ => Err(format!("cannot delete branch {}: {e}", branch.name)),
    }
}

pub(super) fn exec(
    backend: &dyn Backend,
    options: &ExecOptions,
    json: bool,
) -> Result<Report, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    // From here on, signals no longer end this process, so a branch that is created is deleted.
    let mut signals = runtime
        .block_on(async { Signals::new() })
        .map_err(|e| e.to_string())?;

    let (mut branch, created) = prepare(backend, options)?;
    let result = backend.url(&branch.name).map(|url| {
        runtime.block_on(async {
            // A signal during the setup was meant for the command, which does not run yet.
            match tokio::time::timeout(Duration::from_millis(1), signals.next()).await {
                Ok(signal) => 128 + signal as u8,
                Err(_) => run_command(options, &branch, &url, json, &mut signals).await,
            }
        })
    });
    // Also when there was no connection string.
    let deleted = if options.ephemeral && created {
        clean_up(backend, &branch).map(|()| true)
    } else {
        Ok(false)
    };
    let mut exit_code = match (result, &deleted) {
        (Ok(code), _) => code,
        // Someone has to know that the branch is still there.
        (Err(e), Err(left)) => return Err(format!("{e}; {left}")),
        (Err(e), Ok(_)) => return Err(e),
    };
    let deleted = deleted.unwrap_or_else(|e| {
        print_error(json, &e);
        if exit_code == 0 {
            exit_code = 1;
        }
        false
    });
    // The report ends up in logs, so leave out the password.
    branch.url = None;
    Ok(Report {
        branch,
        exit_code,
        created,
        deleted,
    })
}
