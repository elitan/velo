//! Exclusive locks on single rows.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::hash::{BuildHasher, Hash, Hasher};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use parking_lot::Mutex;

use crate::cache::{FxBuildHasher, FxHashMap};
use crate::error::{Result, StoreError};

const ROW_LOCK_SHARDS: usize = 64;

/// How often someone waiting for a row lock should look for deadlocks and for a reason to give up.
pub const LOCK_POLL: Duration = Duration::from_millis(20);

/// `branch | 0x00 | key`, without a heap allocation for the usual integer primary keys.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum LockKey {
    Inline { len: u8, buf: [u8; 32] },
    Heap(Vec<u8>),
}

impl LockKey {
    pub fn new(branch: &str, key: &[u8]) -> Self {
        let parts = [branch.as_bytes(), &[0], key];
        let len = branch.len() + 1 + key.len();
        let mut buf = [0u8; 32];
        if len > buf.len() {
            return Self::Heap(parts.concat());
        }
        let mut at = 0;
        for p in parts {
            buf[at..at + p.len()].copy_from_slice(p);
            at += p.len();
        }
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

#[repr(align(64))]
struct RowLockShard(Mutex<FxHashMap<LockKey, LockEntry>>);

/// Per-row lock table for PostgreSQL-style `READ COMMITTED` updates without false `40001` aborts.
/// Waiters that block each other in a cycle get SQLSTATE `40P01`.
pub(crate) struct RowLockTable {
    shards: [RowLockShard; ROW_LOCK_SHARDS],
    /// Blocked owner -> the key it waits for.
    waiting: Mutex<HashMap<u64, LockKey>>,
}

impl RowLockTable {
    pub fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| RowLockShard(Mutex::default())),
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

    /// Keys of all rows of `branch` that someone other than `owner` has locked.
    pub fn locked_by_others(&self, branch: &str, owner: u64) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for shard in &self.shards {
            for (key, entry) in shard.0.lock().iter() {
                if entry.owner.is_some_and(|o| o != owner)
                    && let Some(key) = key.as_bytes().strip_prefix(branch.as_bytes())
                    && let Some(key) = key.strip_prefix(&[0])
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

    /// Is `owner` part of a cycle of waiting owners, and the one that has to give up?
    fn is_deadlock_victim(&self, owner: u64) -> bool {
        let mut cur = owner;
        // Only the youngest gives up, not every member. A long chain is no cycle through `owner`.
        for _ in 0..1_000 {
            let Some(key) = self.waiting.lock().get(&cur).cloned() else {
                return false;
            };
            let holder = self.shard(&key).lock().get(&key).and_then(|e| e.owner);
            match holder {
                Some(h) if h == owner => return true,
                Some(h) if h < owner => cur = h,
                _ => return false,
            }
        }
        false
    }
}

/// Waits for a row lock without blocking the thread. May be dropped at any time.
///
/// Waiting can go on forever: call [`Self::check_deadlock`] every [`LOCK_POLL`].
pub struct RowLockFuture {
    table: Arc<RowLockTable>,
    key: LockKey,
    owner: u64,
    id: u64,
    /// `poll` has returned `Pending`, so the lock may be passed on to us.
    waiting: bool,
    suspected: bool,
}

impl RowLockFuture {
    pub(crate) fn new(table: Arc<RowLockTable>, key: LockKey, owner: u64) -> Self {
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
        // The lookups are not atomic, so only believe a cycle that is seen twice.
        let cycle = self.table.is_deadlock_victim(self.owner);
        if cycle && self.suspected {
            return Err(StoreError::Deadlock);
        }
        self.suspected = cycle;
        Ok(())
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
                    waiting.insert(this.owner, this.key.clone());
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
    table: Arc<RowLockTable>,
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
