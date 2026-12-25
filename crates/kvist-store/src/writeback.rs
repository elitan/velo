//! Writes changed pages to the data file in the background, between checkpoints.
//!
//! Every commit makes new copies of the pages it changes. Without this, they pile up in memory
//! until the next checkpoint, which then blocks all writers for as long as writing them takes.
//! Writing them early is safe: nothing on disk refers to them before the checkpoint does.

use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;

use parking_lot::{Condvar, Mutex, MutexGuard};

use crate::cache::PageCache;
use crate::error::{Result, StoreError};
use crate::io::StorageIo;

#[derive(Default)]
struct State {
    has_work: bool,
    shutdown: bool,
    /// The first failure. Later syncs may succeed although pages are missing, so it stays.
    error: Option<String>,
}

struct Shared {
    cache: Arc<PageCache>,
    io: Arc<dyn StorageIo>,
    /// Writers wait while there are more changed pages than this.
    limit: usize,
    state: Mutex<State>,
    work: Condvar,
    done: Condvar,
    /// Held while the data file is written and synced: a failed sync is only reported once, so it
    /// must not go to someone else.
    file: Mutex<()>,
}

impl Shared {
    fn is_due(&self) -> bool {
        self.cache.dirty_count() >= self.limit / 4
    }

    fn run(&self) {
        loop {
            {
                let mut st = self.state.lock();
                while !st.has_work && !st.shutdown {
                    self.work.wait(&mut st);
                }
                if st.shutdown || st.error.is_some() {
                    return;
                }
                st.has_work = false;
            }
            // A checkpoint may have been faster. Hold `file` while recording any error in `state`
            // so `pause()` (which acquires `file` then `state`) can never observe a clean state
            // after a failed flush or sync.
            if self.is_due() {
                let _file = self.file.lock();
                let res = (self.cache.flush_dirty(&*self.io)).and_then(|_| self.io.sync());
                let mut st = self.state.lock();
                if let Err(e) = res {
                    st.error.get_or_insert_with(|| e.to_string());
                }
                self.done.notify_all();
            } else {
                let _st = self.state.lock();
                self.done.notify_all();
            }
        }
    }
}

pub(crate) struct Writeback {
    shared: Arc<Shared>,
    thread: OnceLock<JoinHandle<()>>,
}

impl Writeback {
    pub fn new(cache: Arc<PageCache>, io: Arc<dyn StorageIo>, limit: usize) -> Self {
        Self {
            shared: Arc::new(Shared {
                cache,
                io,
                limit: limit.max(4),
                state: Mutex::default(),
                work: Condvar::new(),
                done: Condvar::new(),
                file: Mutex::default(),
            }),
            thread: OnceLock::new(),
        }
    }

    /// Call this after changing pages, without holding locks. Waits if the disk can't keep up.
    pub fn throttle(&self) {
        let shared = &self.shared;
        if !shared.is_due() {
            return;
        }
        self.thread.get_or_init(|| {
            let shared = Arc::clone(&self.shared);
            std::thread::Builder::new()
                .name("kvist-writeback".into())
                .spawn(move || shared.run())
                .expect("cannot start the writeback thread")
        });
        let mut st = shared.state.lock();
        // After an error, the next checkpoint reports it.
        while st.error.is_none() {
            if !st.has_work {
                st.has_work = true;
                shared.work.notify_one();
            }
            if shared.cache.dirty_count() < shared.limit {
                return;
            }
            shared.done.wait(&mut st);
        }
    }

    /// Keep the data file to ourselves for a checkpoint. Fails if earlier pages got lost.
    pub fn pause(&self) -> Result<MutexGuard<'_, ()>> {
        let file = self.shared.file.lock();
        match &self.shared.state.lock().error {
            None => Ok(file),
            Some(e) => Err(StoreError::Io(std::io::Error::other(e.clone()))),
        }
    }
}

impl Drop for Writeback {
    fn drop(&mut self) {
        self.shared.state.lock().shutdown = true;
        self.shared.work.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
