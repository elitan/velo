//! Group commit: one background thread writes and syncs the WAL for everyone.
//!
//! Writers add their record to a buffer while they hold the writer lock, and wait for it to become
//! durable afterwards. Everything that piles up during one `fsync` shares the next one.

use std::sync::{Arc, OnceLock};
use std::task::Waker;
use std::thread::JoinHandle;

use parking_lot::{Condvar, Mutex, MutexGuard};

use crate::error::Result;
use crate::io::StorageIo;
use crate::wal::{WAL_GROW_BYTES, Wal, WalOp};

#[derive(Default)]
struct State {
    written_lsn: u64,
    synced_lsn: u64,
    /// Encoded records that the thread has not picked up yet, and their place in the file.
    pending: Vec<u8>,
    pending_at: u64,
    /// Changes whenever a checkpoint starts the WAL over.
    generation: u64,
    has_work: bool,
    shutdown: bool,
    /// The last write failed, for records up to this LSN.
    error: Option<(u64, String)>,
    /// Waiting futures: id, LSN, waker.
    waiters: Vec<(u64, u64, Waker)>,
}

impl State {
    /// Is the record with this LSN on disk? `None` = not known yet.
    fn outcome(&self, lsn: u64) -> Option<std::result::Result<(), String>> {
        if self.synced_lsn >= lsn {
            return Some(Ok(()));
        }
        match &self.error {
            Some((failed, e)) if *failed >= lsn => Some(Err(e.clone())),
            _ => None,
        }
    }
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    work: Condvar,
    done: Condvar,
    /// Held while the WAL file is written or started over. Taken before `state`.
    file: Mutex<()>,
}

impl Shared {
    fn finish(&self, mut st: MutexGuard<'_, State>) {
        let (ready, waiting) = std::mem::take(&mut st.waiters)
            .into_iter()
            .partition(|(_, lsn, _)| st.outcome(*lsn).is_some());
        st.waiters = waiting;
        drop(st);
        self.done.notify_all();
        let ready: Vec<(u64, u64, Waker)> = ready;
        for (_, _, waker) in ready {
            waker.wake();
        }
    }

    fn run(&self, io: &dyn StorageIo) {
        // Records that are not on disk yet. After an error they are written again together with the
        // next ones, so that the file never has a gap.
        let mut buf = Vec::new();
        let mut buf_at = 0;
        let mut generation = 0;
        let mut allocated = 0;
        loop {
            {
                let mut st = self.state.lock();
                while !st.has_work {
                    if st.shutdown {
                        return;
                    }
                    self.work.wait(&mut st);
                }
                st.has_work = false;
            }
            let _file = self.file.lock();
            let lsn = {
                let mut st = self.state.lock();
                if st.generation != generation {
                    generation = st.generation;
                    allocated = 0;
                    buf.clear();
                }
                if buf.is_empty() {
                    buf_at = st.pending_at;
                    std::mem::swap(&mut buf, &mut st.pending);
                } else {
                    buf.append(&mut st.pending);
                }
                st.written_lsn
            };
            if buf.is_empty() {
                continue;
            }
            let end = buf_at + buf.len() as u64;
            if end > allocated {
                allocated = end.next_multiple_of(WAL_GROW_BYTES);
                // Only an optimization. If the disk is full, the write below reports it.
                let _ = io.preallocate(allocated);
            }
            let res = io.write_at(buf_at, &buf).and_then(|()| io.sync());
            let mut st = self.state.lock();
            match res {
                Ok(()) => {
                    buf.clear();
                    // Let go of the memory of a huge record.
                    buf.shrink_to(WAL_GROW_BYTES as usize);
                    st.synced_lsn = st.synced_lsn.max(lsn);
                    st.error = None;
                }
                Err(e) => st.error = Some((lsn, e.to_string())),
            }
            self.finish(st);
        }
    }
}

pub(crate) struct Flusher {
    shared: Arc<Shared>,
    io: Arc<dyn StorageIo>,
    thread: OnceLock<JoinHandle<()>>,
}

impl Flusher {
    pub fn new(io: Arc<dyn StorageIo>) -> Self {
        Self {
            shared: Arc::default(),
            io,
            thread: OnceLock::new(),
        }
    }

    /// Append `op` to the WAL. Call `flush` afterwards.
    pub fn append(&self, wal: &mut Wal, op: &WalOp) -> Result<u64> {
        let mut st = self.shared.state.lock();
        let was_empty = st.pending.is_empty();
        let (lsn, at) = wal.encode_op_into(op, &mut st.pending)?;
        if was_empty {
            st.pending_at = at;
        }
        st.written_lsn = lsn;
        st.has_work = true;
        Ok(lsn)
    }

    /// Start writing everything appended so far.
    pub fn flush(&self) {
        self.thread.get_or_init(|| {
            let (shared, io) = (Arc::clone(&self.shared), Arc::clone(&self.io));
            std::thread::Builder::new()
                .name("kvist-wal-flush".into())
                .spawn(move || shared.run(&*io))
                .expect("cannot start the WAL thread")
        });
        self.shared.work.notify_one();
    }

    /// Everything up to `lsn` counts as durable.
    pub fn mark_synced(&self, lsn: u64) {
        let mut st = self.shared.state.lock();
        st.written_lsn = st.written_lsn.max(lsn);
        st.synced_lsn = st.synced_lsn.max(lsn);
        self.shared.finish(st);
    }

    /// Start the WAL over after a checkpoint that includes all of its records.
    pub fn reset(&self, wal: &mut Wal) -> Result<()> {
        let _file = self.shared.file.lock();
        wal.reset_after_checkpoint(&*self.io)?;
        let mut st = self.shared.state.lock();
        st.generation += 1;
        st.pending.clear();
        st.error = None;
        drop(st);
        self.mark_synced(wal.current_lsn());
        Ok(())
    }

    /// Wait until everything appended so far is durable. Tries again if the last write failed.
    pub fn wait_for_all(&self) -> std::result::Result<(), String> {
        let lsn = {
            let mut st = self.shared.state.lock();
            if st.synced_lsn >= st.written_lsn {
                return Ok(());
            }
            if st.error.take().is_some() {
                st.has_work = true;
            }
            st.written_lsn
        };
        // Whoever appended it may not have come to this yet.
        self.flush();
        self.wait(lsn)
    }

    pub fn wait(&self, lsn: u64) -> std::result::Result<(), String> {
        let mut st = self.shared.state.lock();
        loop {
            if let Some(res) = st.outcome(lsn) {
                return res;
            }
            self.shared.done.wait(&mut st);
        }
    }

    /// Like `wait`, but calls `waker` instead of blocking. `id` identifies the waiting future.
    pub fn poll(
        &self,
        id: u64,
        lsn: u64,
        waker: &Waker,
    ) -> Option<std::result::Result<(), String>> {
        let mut st = self.shared.state.lock();
        let res = st.outcome(lsn);
        if res.is_none() {
            match st.waiters.iter_mut().find(|w| w.0 == id) {
                Some(w) => w.2.clone_from(waker),
                None => st.waiters.push((id, lsn, waker.clone())),
            }
        }
        res
    }

    pub fn forget(&self, id: u64) {
        self.shared.state.lock().waiters.retain(|w| w.0 != id);
    }
}

impl Drop for Flusher {
    fn drop(&mut self) {
        self.shared.state.lock().shutdown = true;
        self.shared.work.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
