//! Exclusive locks on single rows, and advisory locks.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::hash::{BuildHasher, Hash, Hasher};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use parking_lot::{Condvar, Mutex};

use crate::cache::{FxBuildHasher, FxHashMap};
use crate::error::{Result, StoreError};

const ROW_LOCK_SHARDS: usize = 64;

/// How often someone waiting for a row lock should look for deadlocks and for a reason to give up.
pub const LOCK_POLL: Duration = Duration::from_millis(20);

/// `branch id | key`, without a heap allocation for the usual integer primary keys.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum LockKey {
    Inline { len: u8, buf: [u8; 32] },
    Heap(Vec<u8>),
}

impl LockKey {
    pub fn new(branch_id: u64, key: &[u8]) -> Self {
        let branch = branch_id.to_be_bytes();
        let len = branch.len() + key.len();
        let mut buf = [0u8; 32];
        if len > buf.len() {
            return Self::Heap([&branch, key].concat());
        }
        buf[..branch.len()].copy_from_slice(&branch);
        buf[branch.len()..len].copy_from_slice(key);
        Self::Inline {
            len: len as u8,
            buf,
        }
    }

    fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Inline { len, buf } => &buf[..*len as usize],
            Self::Heap(v) => v,
        }
    }
}

impl Hash for LockKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write(self.as_bytes());
    }
}

#[derive(Default)]
struct LockEntry {
    /// `None` while the lock is on its way from one holder to the next.
    owner: Option<u64>,
    /// Waiting futures by id, first come first served.
    waiters: VecDeque<(u64, Waker)>,
}

/// An advisory lock: every database of every branch has its own.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AdvisoryKey {
    pub branch_id: u64,
    pub database: String,
    /// `key` is a pair of 32-bit keys, which never equals a single 64-bit key.
    pub is_pair: bool,
    pub key: i64,
}

struct AdvisoryLock {
    owner: u64,
    /// How many times the owner took it for the session, and for the transaction.
    session: u32,
    tx: u32,
}

/// What a blocked owner waits for.
#[derive(Clone)]
enum WaitsFor {
    Row(LockKey),
    Advisory(AdvisoryKey),
}

#[repr(align(64))]
struct RowLockShard(Mutex<FxHashMap<LockKey, LockEntry>>);

/// Row locks for PostgreSQL-style `READ COMMITTED` updates without false `40001` aborts, and
/// re-entrant advisory locks. Waiters that block each other in a cycle get SQLSTATE `40P01`.
pub(crate) struct LockTable {
    shards: [RowLockShard; ROW_LOCK_SHARDS],
    advisory: Mutex<HashMap<AdvisoryKey, AdvisoryLock>>,
    advisory_freed: Condvar,
    /// Advisory locks were taken for a transaction since the store was opened. Lets a commit that
    /// has nothing to release skip `advisory`.
    used_by_tx: AtomicBool,
    waiting: Mutex<HashMap<u64, WaitsFor>>,
}

impl LockTable {
    pub fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| RowLockShard(Mutex::default())),
            advisory: Mutex::default(),
            advisory_freed: Condvar::new(),
            used_by_tx: AtomicBool::new(false),
            waiting: Mutex::default(),
        }
    }

    fn shard(&self, key: &LockKey) -> &Mutex<FxHashMap<LockKey, LockEntry>> {
        &self.shards[(FxBuildHasher.hash_one(key) as usize) % ROW_LOCK_SHARDS].0
    }

    pub fn try_lock(self: &Arc<Self>, key: &LockKey, owner: u64) -> Option<RowLockGuard> {
        let mut shard = self.shard(key).lock();
        match shard.get_mut(key) {
            Some(LockEntry { owner: Some(_), .. }) => return None,
            Some(entry) => entry.owner = Some(owner),
            None => {
                let entry = LockEntry {
                    owner: Some(owner),
                    waiters: VecDeque::new(),
                };
                shard.insert(key.clone(), entry);
            }
        }
        Some(RowLockGuard {
            table: Arc::clone(self),
            key: key.clone(),
        })
    }

    /// Keys of all rows of a branch that someone other than `owner` has locked.
    pub fn locked_by_others(&self, branch_id: u64, owner: u64) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for shard in &self.shards {
            for (key, entry) in shard.0.lock().iter() {
                if entry.owner.is_some_and(|o| o != owner)
                    && let Some(key) = key.as_bytes().strip_prefix(&branch_id.to_be_bytes())
                {
                    out.push(key.to_vec());
                }
            }
        }
        out
    }

    pub fn lock<E: From<StoreError>>(
        self: &Arc<Self>,
        key: LockKey,
        owner: u64,
        mut keep_waiting: impl FnMut() -> std::result::Result<(), E>,
    ) -> std::result::Result<RowLockGuard, E> {
        if let Some(guard) = self.try_lock(&key, owner) {
            return Ok(guard);
        }
        struct Unpark(std::thread::Thread);
        impl Wake for Unpark {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }
        let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
        let mut cx = Context::from_waker(&waker);
        let mut lock = RowLockFuture::new(Arc::clone(self), key, owner);
        loop {
            if let Poll::Ready(guard) = Pin::new(&mut lock).poll(&mut cx) {
                return Ok(guard);
            }
            keep_waiting()?;
            lock.check_deadlock()?;
            std::thread::park_timeout(LOCK_POLL);
        }
    }

    /// The lock of `key` is free: hand it to the next in line, or forget it.
    fn pass_on(&self, key: &LockKey) {
        let next = {
            let mut shard = self.shard(key).lock();
            let Some(entry) = shard.get_mut(key).filter(|e| e.owner.is_none()) else {
                return;
            };
            let next = entry.waiters.pop_front();
            if next.is_none() {
                shard.remove(key);
            }
            next
        };
        if let Some((_, waker)) = next {
            waker.wake();
        }
    }

    fn check_deadlock(&self, owner: u64, suspected: &mut bool) -> Result<()> {
        // The lookups are not atomic, so only believe a cycle that is seen twice.
        let cycle = self.is_deadlock_victim(owner);
        if cycle && *suspected {
            return Err(StoreError::Deadlock);
        }
        *suspected = cycle;
        Ok(())
    }

    /// Is `owner` part of a cycle of waiting owners, and the one that has to give up?
    fn is_deadlock_victim(&self, owner: u64) -> bool {
        let mut cur = owner;
        // Only the youngest gives up, not every member. A long chain is no cycle through `owner`.
        for _ in 0..1_000 {
            let Some(lock) = self.waiting.lock().get(&cur).cloned() else {
                return false;
            };
            let holder = match &lock {
                WaitsFor::Row(key) => self.shard(key).lock().get(key).and_then(|e| e.owner),
                WaitsFor::Advisory(key) => self.advisory.lock().get(key).map(|l| l.owner),
            };
            match holder {
                Some(h) if h == owner => return true,
                Some(h) if h < owner => cur = h,
                _ => return false,
            }
        }
        false
    }
}

impl LockTable {
    /// Take an advisory lock unless someone else has it.
    pub fn try_lock_advisory(&self, key: &AdvisoryKey, owner: u64, for_tx: bool) -> bool {
        let mut locks = self.advisory.lock();
        let lock = locks.entry(key.clone()).or_insert(AdvisoryLock {
            owner,
            session: 0,
            tx: 0,
        });
        if lock.owner != owner {
            return false;
        }
        if for_tx {
            self.used_by_tx.store(true, Ordering::Relaxed);
            lock.tx += 1;
        } else {
            lock.session += 1;
        }
        true
    }

    pub fn lock_advisory<E: From<StoreError>>(
        &self,
        key: &AdvisoryKey,
        owner: u64,
        for_tx: bool,
        mut keep_waiting: impl FnMut() -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        if self.try_lock_advisory(key, owner, for_tx) {
            return Ok(());
        }
        struct Waiting<'a>(&'a LockTable, u64);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0.waiting.lock().remove(&self.1);
            }
        }
        (self.waiting.lock()).insert(owner, WaitsFor::Advisory(key.clone()));
        let _waiting = Waiting(self, owner);
        let mut suspected = false;
        while !self.try_lock_advisory(key, owner, for_tx) {
            keep_waiting()?;
            self.check_deadlock(owner, &mut suspected)?;
            let mut locks = self.advisory.lock();
            if locks.contains_key(key) {
                self.advisory_freed.wait_for(&mut locks, LOCK_POLL);
            }
        }
        Ok(())
    }

    /// Returns whether `owner` had the lock for its session.
    pub fn unlock_advisory(&self, key: &AdvisoryKey, owner: u64) -> bool {
        let had = (self.advisory.lock().get_mut(key))
            .filter(|l| l.owner == owner && l.session > 0)
            .map(|l| l.session -= 1);
        if had.is_some() {
            self.free_advisory(|_, _| {}, owner);
        }
        had.is_some()
    }

    pub fn unlock_advisory_session(&self, owner: u64) {
        self.free_advisory(|_, l| l.session = 0, owner);
    }

    /// The advisory locks that `owner` took for its transaction, and how often.
    pub fn advisory_of_tx(&self, owner: u64) -> Vec<(AdvisoryKey, u32)> {
        // The owner itself set this if it has any.
        if !self.used_by_tx.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let locks = self.advisory.lock();
        (locks.iter())
            .filter(|(_, l)| l.owner == owner && l.tx > 0)
            .map(|(key, l)| (key.clone(), l.tx))
            .collect()
    }

    /// Release what `owner` took for its transaction since `advisory_of_tx` returned `keep`.
    pub fn unlock_advisory_tx(&self, owner: u64, keep: &[(AdvisoryKey, u32)]) {
        if self.used_by_tx.load(Ordering::Relaxed) {
            let kept =
                |key: &AdvisoryKey| keep.iter().find(|(k, _)| k == key).map_or(0, |(_, n)| *n);
            self.free_advisory(|key, l| l.tx = kept(key), owner);
        }
    }

    /// Apply `release` to all locks of `owner` and remove those that it does not hold any more.
    fn free_advisory(&self, release: impl Fn(&AdvisoryKey, &mut AdvisoryLock), owner: u64) {
        let mut locks = self.advisory.lock();
        let before = locks.len();
        locks.retain(|key, l| {
            if l.owner == owner {
                release(key, l);
            }
            l.session + l.tx > 0
        });
        if locks.len() < before {
            self.advisory_freed.notify_all();
        }
    }
}

/// Waits for a row lock without blocking the thread. May be dropped at any time.
///
/// Waiting can go on forever: call [`Self::check_deadlock`] every [`LOCK_POLL`].
pub struct RowLockFuture {
    table: Arc<LockTable>,
    key: LockKey,
    owner: u64,
    id: u64,
    /// `poll` has returned `Pending`, so the lock may be passed on to us.
    waiting: bool,
    suspected: bool,
}

impl RowLockFuture {
    pub(crate) fn new(table: Arc<LockTable>, key: LockKey, owner: u64) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        Self {
            table,
            key,
            owner,
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            waiting: false,
            suspected: false,
        }
    }

    /// Fails with [`StoreError::Deadlock`] if waiting on is pointless.
    pub fn check_deadlock(&mut self) -> Result<()> {
        self.table.check_deadlock(self.owner, &mut self.suspected)
    }
}

impl Future for RowLockFuture {
    type Output = RowLockGuard;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<RowLockGuard> {
        let this = self.get_mut();
        {
            let mut shard = this.table.shard(&this.key).lock();
            let entry = shard.entry(this.key.clone()).or_default();
            let place = entry.waiters.iter().position(|(id, _)| *id == this.id);
            if entry.owner.is_some() {
                match place {
                    Some(i) => entry.waiters[i].1.clone_from(cx.waker()),
                    // It was our turn, but someone else was faster: stay first in line.
                    None if this.waiting => {
                        entry.waiters.push_front((this.id, cx.waker().clone()));
                    }
                    None => entry.waiters.push_back((this.id, cx.waker().clone())),
                }
                drop(shard);
                if !this.waiting {
                    this.waiting = true;
                    let mut waiting = this.table.waiting.lock();
                    waiting.insert(this.owner, WaitsFor::Row(this.key.clone()));
                }
                return Poll::Pending;
            }
            entry.owner = Some(this.owner);
            if let Some(i) = place {
                entry.waiters.remove(i);
            }
        }
        if std::mem::take(&mut this.waiting) {
            this.table.waiting.lock().remove(&this.owner);
        }
        Poll::Ready(RowLockGuard {
            table: Arc::clone(&this.table),
            key: this.key.clone(),
        })
    }
}

impl Drop for RowLockFuture {
    fn drop(&mut self) {
        if !self.waiting {
            return;
        }
        self.table.waiting.lock().remove(&self.owner);
        if let Some(entry) = self.table.shard(&self.key).lock().get_mut(&self.key) {
            entry.waiters.retain(|(id, _)| *id != self.id);
        }
        // The lock may already have been passed on to us.
        self.table.pass_on(&self.key);
    }
}

/// RAII exclusive per-row lock held by a `READ COMMITTED` transaction until `COMMIT`/`ROLLBACK`.
pub struct RowLockGuard {
    table: Arc<LockTable>,
    key: LockKey,
}

impl Drop for RowLockGuard {
    fn drop(&mut self) {
        if let Some(entry) = self.table.shard(&self.key).lock().get_mut(&self.key) {
            entry.owner = None;
        }
        self.table.pass_on(&self.key);
    }
}
