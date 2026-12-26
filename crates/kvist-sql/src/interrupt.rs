//! Statement cancellation: client cancel requests, clients that hang up, `statement_timeout`, and
//! `lock_timeout`.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use kvist_store::{AdvisoryKey, KvistStore, RowLockGuard, StoreError};

use crate::commit::LockSet;
use crate::error::{SqlError, SqlResult};

/// Rows processed between two looks at the clock.
const CHECK_EVERY: u32 = 1_024;

/// Waiting statements look at their lock every `LOCK_POLL`; this leaves room for a busy machine.
const LOCK_WAIT_FRESH_MS: u64 = 250;

/// Same text as PostgreSQL's `pg_terminate_backend`.
pub const SESSION_TERMINATED: &str = "terminating connection due to administrator command";

/// Looks whether a client is still connected. Says when to look again, or `None` if it is gone.
type Look = Box<dyn Fn() -> Option<Duration> + Send + Sync>;

/// Stops the running statement of a session from another thread.
#[derive(Default)]
pub struct Interrupt {
    /// A statement is running. Guards against a late cancel hitting the next statement.
    running: Mutex<bool>,
    /// It is made of several steps, which don't start and finish on their own.
    in_steps: AtomicBool,
    cancelled: AtomicBool,
    /// The whole session has to end. Never cleared.
    terminated: AtomicBool,
    /// When the statement last found its lock taken: milliseconds since `epoch()`, 0 = never.
    lock_wait_seen: AtomicU64,
    /// Milliseconds since `epoch()`, 0 = none.
    deadline: AtomicU64,
    /// Milliseconds, 0 = wait forever.
    lock_timeout: AtomicU64,
    client: OnceLock<Look>,
    /// Milliseconds between two looks at the client, 0 = never look.
    client_interval: AtomicU64,
    /// Milliseconds since `epoch()`, 0 = never.
    next_look: AtomicU64,
}

fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

fn now_ms() -> u64 {
    epoch().elapsed().as_millis() as u64
}

impl Interrupt {
    /// Cancel the running statement. Returns `false` if there is none.
    pub fn cancel(&self) -> bool {
        let running = self.running.lock().unwrap();
        if *running {
            self.cancelled.store(true, Ordering::Relaxed);
        }
        *running
    }

    /// Stop the running statement and make every later one fail. The connection's owner ends the
    /// session once it sees `is_terminated`.
    pub fn terminate(&self) {
        self.terminated.store(true, Ordering::Release);
    }

    pub fn is_terminated(&self) -> bool {
        self.terminated.load(Ordering::Acquire)
    }

    /// Is the running statement waiting for another session's lock?
    pub fn is_waiting_for_lock(&self) -> bool {
        let seen = self.lock_wait_seen.load(Ordering::Relaxed);
        seen != 0 && now_ms().saturating_sub(seen) <= LOCK_WAIT_FRESH_MS
    }

    /// Statements stop once `look` says that the client is gone, and so does the session. It is
    /// called by the thread that runs the statement.
    pub fn watch_client(&self, look: impl Fn() -> Option<Duration> + Send + Sync + 'static) {
        let _ = self.client.set(Box::new(look));
    }

    /// The rest of the statement matters even if nobody hears of it.
    pub(crate) fn ignore_client(&self) {
        self.next_look.store(0, Ordering::Relaxed);
    }

    pub(crate) fn start(&self, statement_timeout: u64, lock_timeout: u64, client_interval: u64) {
        if self.in_steps.load(Ordering::Relaxed) {
            return;
        }
        let after = |ms| match ms {
            0 => 0,
            t => now_ms().saturating_add(t).max(1),
        };
        (self.deadline).store(after(statement_timeout), Ordering::Relaxed);
        if self.client.get().is_some() {
            (self.client_interval).store(client_interval, Ordering::Relaxed);
            (self.next_look).store(after(client_interval), Ordering::Relaxed);
        }
        self.lock_timeout.store(lock_timeout, Ordering::Relaxed);
        *self.running.lock().unwrap() = true;
    }

    pub(crate) fn finish(&self) {
        self.lock_wait_seen.store(0, Ordering::Relaxed);
        if self.in_steps.load(Ordering::Relaxed) {
            return;
        }
        let mut running = self.running.lock().unwrap();
        *running = false;
        self.cancelled.store(false, Ordering::Relaxed);
        self.deadline.store(0, Ordering::Relaxed);
        self.next_look.store(0, Ordering::Relaxed);
    }

    /// Fails if the running statement has to stop.
    pub(crate) fn check(&self) -> SqlResult<()> {
        let stop = |why: &str| {
            Err(SqlError::Pg {
                code: "57014",
                message: format!("canceling statement due to {why}"),
            })
        };
        if self.is_terminated() {
            return Err(SqlError::Pg {
                code: "57P01",
                message: SESSION_TERMINATED.into(),
            });
        }
        if self.cancelled.load(Ordering::Relaxed) {
            return stop("user request");
        }
        let deadline = self.deadline.load(Ordering::Relaxed);
        let next_look = self.next_look.load(Ordering::Relaxed);
        if deadline == 0 && next_look == 0 {
            return Ok(());
        }
        let now = now_ms();
        if deadline != 0 && now >= deadline {
            return stop("statement timeout");
        }
        if next_look != 0 && now >= next_look {
            return self.look_for_client(now);
        }
        Ok(())
    }

    #[cold]
    fn look_for_client(&self, now: u64) -> SqlResult<()> {
        let interval = self.client_interval.load(Ordering::Relaxed);
        // Other threads of this statement don't have to look as well.
        self.next_look.store(now + interval, Ordering::Relaxed);
        match self.client.get().map(|look| look()) {
            None => Ok(()),
            Some(Some(pause)) => {
                let pause = pause.min(Duration::from_millis(interval)).as_millis() as u64;
                self.next_look.store(now + pause, Ordering::Relaxed);
                Ok(())
            }
            Some(None) => {
                self.terminate();
                Err(SqlError::Pg {
                    code: "08006",
                    message: "connection to client lost".into(),
                })
            }
        }
    }

    /// Cheap version of `check` for loops over rows.
    #[inline]
    pub(crate) fn tick(&self) -> SqlResult<()> {
        thread_local!(static ROWS: Cell<u32> = const { Cell::new(0) });
        let n = ROWS.get().wrapping_add(1);
        ROWS.set(n);
        if n.is_multiple_of(CHECK_EVERY) {
            self.check()
        } else {
            Ok(())
        }
    }
}

impl Interrupt {
    /// To be called now and then while waiting for a lock: fails once the statement has to stop.
    pub(crate) fn check_waiting(&self, since: Instant) -> SqlResult<()> {
        self.check()?;
        self.lock_wait_seen
            .store(now_ms().max(1), Ordering::Relaxed);
        let timeout = match self.lock_timeout.load(Ordering::Relaxed) {
            0 => return Ok(()),
            ms => Duration::from_millis(ms),
        };
        if since.elapsed() < timeout {
            return Ok(());
        }
        Err(SqlError::Pg {
            code: "55P03",
            message: "canceling statement due to lock timeout".into(),
        })
    }
}

/// Fails if the branch was deleted. Whoever waits for a lock on it would wait for nothing.
pub(crate) fn check_branch(store: &KvistStore, branch: &str, id: u64) -> SqlResult<()> {
    match store.branch_id(branch) {
        Some(current) if current == id => Ok(()),
        _ => Err(StoreError::BranchNotFound(branch.to_string()).into()),
    }
}

/// A statement that runs in steps while its client sends data. It can be cancelled and time out as
/// a whole, but between the steps whoever waits has to look.
pub struct ClientWait(Arc<Interrupt>);

impl ClientWait {
    /// The statement must have been started.
    pub(crate) fn new(interrupt: Arc<Interrupt>) -> Self {
        interrupt.in_steps.store(true, Ordering::Relaxed);
        Self(interrupt)
    }

    /// Fails if the statement has to stop.
    pub fn check(&self) -> SqlResult<()> {
        self.0.check()
    }
}

impl Drop for ClientWait {
    fn drop(&mut self) {
        self.0.in_steps.store(false, Ordering::Relaxed);
        self.0.finish();
    }
}

/// Takes locks for one session.
pub(crate) struct Locker<'a> {
    pub store: &'a KvistStore,
    pub branch: &'a str,
    pub branch_id: u64,
    pub owner: u64,
    pub interrupt: &'a Interrupt,
    /// Locks from an earlier attempt of the running statement that this one has not asked for yet.
    /// Released before waiting for any other, so a retry causes no deadlock.
    pub earlier: &'a RefCell<LockSet>,
}

impl Locker<'_> {
    pub fn lock(&self, key: &[u8]) -> SqlResult<Arc<RowLockGuard>> {
        if let Some(guard) = self.try_lock(key) {
            return Ok(guard);
        }
        self.earlier.borrow_mut().clear();
        let guard = (self.store).lock_row(self.branch_id, key, self.owner, self.while_waiting())?;
        Ok(Arc::new(guard))
    }

    pub fn lock_advisory(&self, key: &AdvisoryKey, for_tx: bool) -> SqlResult<()> {
        if self.store.try_advisory_lock(key, self.owner, for_tx) {
            return Ok(());
        }
        self.earlier.borrow_mut().clear();
        (self.store).advisory_lock(key, self.owner, for_tx, self.while_waiting())
    }

    fn while_waiting(&self) -> impl Fn() -> SqlResult<()> + '_ {
        let since = Instant::now();
        move || {
            check_branch(self.store, self.branch, self.branch_id)?;
            self.interrupt.check_waiting(since)
        }
    }

    pub fn try_lock(&self, key: &[u8]) -> Option<Arc<RowLockGuard>> {
        let earlier = self.earlier.borrow_mut().remove(key);
        earlier.or_else(|| {
            let guard = self.store.try_lock_row(self.branch_id, key, self.owner)?;
            Some(Arc::new(guard))
        })
    }
}

/// Parse a duration setting such as `250`, `'250ms'`, `'1.5s'` or `'1min'` into milliseconds. The
/// largest is the one of PostgreSQL, about 24 days.
pub(crate) fn parse_duration_ms(name: &str, raw: &str) -> SqlResult<u64> {
    let s = raw.trim();
    if s.eq_ignore_ascii_case("default") {
        return Ok(0);
    }
    let is_number = |c: char| c.is_ascii_digit() || c == '.';
    let digits = s.find(|c| !is_number(c)).unwrap_or(s.len());
    let unit = match s[digits..].trim() {
        "us" => 0.001,
        "" | "ms" => 1.0,
        "s" => 1_000.0,
        "min" => 60_000.0,
        "h" => 3_600_000.0,
        "d" => 86_400_000.0,
        _ => f64::NAN,
    };
    (s[..digits].parse::<f64>().ok())
        .map(|n| (n * unit).round_ties_even())
        .filter(|ms| *ms <= f64::from(i32::MAX))
        .map(|ms| ms as u64)
        .ok_or_else(|| SqlError::Pg {
            code: "22023",
            message: format!("invalid value for parameter \"{name}\": \"{raw}\""),
        })
}
