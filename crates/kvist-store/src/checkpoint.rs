//! Parts of a checkpoint that need no access to the store's locks: the chain of meta pages that
//! holds the commit history, and the thread that runs automatic checkpoints.

use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;

use parking_lot::{Condvar, Mutex};

use crate::error::Result;
use crate::page::{PAGE_SIZE, Page, PageId, PageKind};

/// Writes to an offset in the data file. Only call it while [`Writeback`](crate::writeback) is
/// paused: that may still be busy with what a page contained before it became free, and must not
/// overwrite the new content with it.
pub(crate) type WriteAt<'a> = dyn Fn(u64, &[u8]) -> Result<()> + 'a;

/// Neighbouring pages are written together, up to this many.
const MAX_WRITE_PAGES: usize = 64;

/// Writes bytes as a linked chain of [`PageKind::Meta`] pages, front to back. All of them are full
/// except the last one, as `read_meta_blob` expects.
///
/// The pages go straight to the data file and not through the page cache, where a long history
/// would push out pages that queries need. That is safe because free pages are never cached. The
/// caller has to sync the file.
pub(crate) struct MetaWriter<'a, A> {
    write: &'a WriteAt<'a>,
    tx_id: u64,
    /// Returns a page that nothing refers to.
    alloc: A,
    /// The page that the start of `pending` goes to.
    page_id: PageId,
    pending: Vec<u8>,
    /// Finished pages that are not written yet, and the first of their ids.
    run: Vec<u8>,
    run_start: PageId,
    len: u64,
    /// The chain so far.
    pages: Vec<PageId>,
    first: Option<(Vec<u8>, PageId)>,
}

/// The start of a chain that goes on later.
pub(crate) struct ChainStart {
    pub first_page: PageId,
    /// What the first page contains, and the page it links to. `None` if it is not written yet.
    first: Option<(Vec<u8>, PageId)>,
    /// Not written yet, and the page that it goes to.
    pending: Vec<u8>,
    page_id: PageId,
    len: u64,
    pages: Vec<PageId>,
}

impl ChainStart {
    /// How many bytes are waiting for the rest of the chain.
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Replace the first bytes of the chain, and go on with it. The caller must not have synced a
    /// reference to it yet.
    pub fn resume<'a, A: FnMut() -> Result<PageId>>(
        mut self,
        head: &[u8],
        write: &'a WriteAt<'a>,
        tx_id: u64,
        alloc: A,
    ) -> Result<MetaWriter<'a, A>> {
        let mut out = MetaWriter::new(write, tx_id, self.first_page, alloc);
        if let Some((mut payload, next)) = self.first.take() {
            payload[..head.len()].copy_from_slice(head);
            out.put_page(&payload, next)?;
        } else {
            self.pending[..head.len()].copy_from_slice(head);
        }
        (out.page_id, out.pending) = (self.page_id, self.pending);
        (out.len, out.pages) = (self.len, self.pages);
        Ok(out)
    }
}

impl<'a, A: FnMut() -> Result<PageId>> MetaWriter<'a, A> {
    /// The chain starts at page `first`.
    pub fn new(write: &'a WriteAt<'a>, tx_id: u64, first: PageId, alloc: A) -> Self {
        Self {
            write,
            tx_id,
            alloc,
            page_id: first,
            pending: Vec::new(),
            run: Vec::with_capacity(MAX_WRITE_PAGES * PAGE_SIZE),
            run_start: 0,
            len: 0,
            pages: Vec::new(),
            first: None,
        }
    }

    /// Let `encode` append to the chain.
    pub fn append(&mut self, encode: impl FnOnce(&mut Vec<u8>)) -> Result<()> {
        let before = self.pending.len();
        encode(&mut self.pending);
        self.len += (self.pending.len() - before) as u64;
        let mut pending = std::mem::take(&mut self.pending);
        let mut done = 0;
        // Something is always left over for `finish`, which knows where the last page links to.
        while pending.len() - done > Page::OVERFLOW_CAPACITY {
            let next = (self.alloc)()?;
            self.put_page(&pending[done..done + Page::OVERFLOW_CAPACITY], next)?;
            self.page_id = next;
            done += Page::OVERFLOW_CAPACITY;
        }
        pending.drain(..done);
        self.pending = pending;
        Ok(())
    }

    /// Write all pages that are full. [`ChainStart::resume`] goes on from there.
    pub fn pause(mut self, first_page: PageId) -> Result<ChainStart> {
        self.write_run()?;
        Ok(ChainStart {
            first_page,
            first: self.first,
            pending: self.pending,
            page_id: self.page_id,
            len: self.len,
            pages: self.pages,
        })
    }

    /// Write what is left as the end of the chain. Returns the number of bytes in all of
    /// it, and its pages.
    pub fn finish(mut self) -> Result<(u64, Vec<PageId>)> {
        let pending = std::mem::take(&mut self.pending);
        self.put_page(&pending, 0)?;
        self.write_run()?;
        Ok((self.len, self.pages))
    }

    fn put_page(&mut self, payload: &[u8], next: PageId) -> Result<()> {
        let pages = self.run.len() / PAGE_SIZE;
        if pages == MAX_WRITE_PAGES || self.run_start + pages as u64 != self.page_id {
            self.write_run()?;
            self.run_start = self.page_id;
        }
        let mut page = Page::new(PageKind::Meta, self.tx_id);
        page.set_payload(payload, next);
        page.write_sealed(&mut self.run);
        self.pages.push(self.page_id);
        self.first.get_or_insert_with(|| (payload.to_vec(), next));
        Ok(())
    }

    fn write_run(&mut self) -> Result<()> {
        if !self.run.is_empty() {
            (self.write)(self.run_start * PAGE_SIZE as u64, &self.run)?;
            self.run.clear();
        }
        Ok(())
    }
}

#[derive(Default)]
struct State {
    has_work: bool,
    shutdown: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    work: Condvar,
}

/// Runs automatic checkpoints, so that no commit has to wait for one.
///
/// Dropping this waits for the checkpoint in progress: whoever opens the same files next must not
/// find us still writing to them.
#[derive(Default)]
pub(crate) struct Checkpointer {
    shared: Arc<Shared>,
    thread: OnceLock<JoinHandle<()>>,
}

impl Checkpointer {
    /// Run `checkpoint` soon. Requests that come in before it starts count as one.
    pub fn request<F: Fn() + Send + 'static>(&self, checkpoint: impl FnOnce() -> F) {
        self.thread.get_or_init(|| {
            let (shared, checkpoint) = (Arc::clone(&self.shared), checkpoint());
            std::thread::Builder::new()
                .name("kvist-checkpoint".into())
                .spawn(move || {
                    loop {
                        {
                            let mut st = shared.state.lock();
                            while !st.has_work && !st.shutdown {
                                shared.work.wait(&mut st);
                            }
                            if st.shutdown {
                                return;
                            }
                            st.has_work = false;
                        }
                        checkpoint();
                    }
                })
                .expect("cannot start the checkpoint thread")
        });
        self.shared.state.lock().has_work = true;
        self.shared.work.notify_one();
    }
}

impl Drop for Checkpointer {
    fn drop(&mut self) {
        self.shared.state.lock().shutdown = true;
        self.shared.work.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
