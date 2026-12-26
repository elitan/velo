//! What GC remembers from one run to the next, so that it only has to look at what changed.
//!
//! Trees share most of their pages, and a page never changes once it belongs to a commit. So the
//! number of places that refer to each page is all it takes to know which pages a dropped commit
//! leaves behind: reading the pages of new commits and those that become unused is enough.

use std::panic::resume_unwind;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::Relaxed};

use crate::btree::linked_pages;
use crate::cache::{FxHashMap, PageCache};
use crate::dag::CommitId;
use crate::error::{Result, StoreError};
use crate::io::StorageIo;
use crate::page::{PAGE_SIZE, Page, PageId};

/// Which commits to forget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Prune {
    Nothing,
    /// Those that no branch, snapshot or reader can reach.
    Unreachable,
    /// Those before this time. See [`crate::dag::DagState::prune_history`].
    Before(u64),
}

/// The state after the last time that commits were pruned.
pub(crate) struct Pruned {
    pub how: Prune,
    /// Every change of a branch, snapshot or commit is in the WAL.
    pub lsn: u64,
    /// Commits that may only have been kept because someone was reading them.
    pub pinned: Vec<CommitId>,
    /// For [`Prune::Before`]: the time of the oldest commit that was too young.
    pub next_expiry_ms: u64,
}

impl Pruned {
    /// Whether pruning again is sure to remove nothing.
    fn covers(&self, how: Prune, lsn: u64, pinned: &FxHashMap<CommitId, usize>) -> bool {
        let same_or_less = match (self.how, how) {
            (Prune::Unreachable, Prune::Unreachable) => true,
            (Prune::Before(last), Prune::Before(now)) => now <= last || now < self.next_expiry_ms,
            _ => false,
        };
        same_or_less && self.lsn == lsn && self.pinned.iter().all(|c| pinned.contains_key(c))
    }
}

/// Only in memory. The first GC after opening a store looks at everything.
#[derive(Default)]
pub(crate) struct GcState {
    /// `None` if any page could be unused without us knowing.
    pub refs: Option<PageRefs>,
    /// The commits before this one are part of `refs`, unless they were pruned.
    pub counted_until: u64,
    pub pruned: Option<Pruned>,
    /// The last change that was on disk when GC had nothing to do.
    pub durable_lsn: u64,
}

impl GcState {
    pub fn can_skip(&self, how: Prune, lsn: u64, pinned: &FxHashMap<CommitId, usize>) -> bool {
        how == Prune::Nothing
            || (self.pruned.as_ref()).is_some_and(|last| last.covers(how, lsn, pinned))
    }
}

/// How many commits and pages refer to each page.
#[derive(Default)]
pub(crate) struct PageRefs {
    counts: Vec<AtomicU32>,
    /// Number of pages in use.
    used: AtomicUsize,
}

impl PageRefs {
    pub fn is_used(&self, pid: PageId) -> bool {
        (self.counts.get(pid as usize)).is_some_and(|n| n.load(Relaxed) > 0)
    }

    /// Look at the trees of all commits. Pages before `end` are allocated.
    pub fn of_all(pages: &PageReader<'_>, commits: &[(u64, PageId)], end: PageId) -> Result<Self> {
        let mut refs = Self::default();
        refs.counts.resize_with(end as usize, Default::default);
        let roots: Vec<PageId> = commits.iter().map(|c| c.1).collect();
        refs.for_each(pages, &roots, |refs, pages, root| {
            refs.add(pages, root)?;
            Ok(true)
        })?;
        Ok(refs)
    }

    /// Add the commits from `counted_until` on, and take away those that were dropped. `None` if
    /// starting over is faster, or if something is wrong.
    ///
    /// Commits that came and went in the meantime do not matter: nothing refers to their pages.
    pub fn update(
        mut self,
        pages: &PageReader<'_>,
        counted_until: u64,
        kept: &[(u64, PageId)],
        dropped: &[(u64, PageId)],
        end: PageId,
    ) -> Option<Self> {
        // Pages that were cut off the end of the file had no references.
        self.counts.resize_with(end as usize, Default::default);
        let is_new = |c: &&(u64, PageId)| c.0 >= counted_until;
        let added: Vec<PageId> = kept.iter().filter(is_new).map(|c| c.1).collect();
        self.for_each(pages, &added, |refs, pages, root| {
            refs.add(pages, root)?;
            Ok(true)
        })
        .ok()?;

        let removed = dropped.iter().filter(|c| !is_new(c));
        let removed: Vec<PageId> = removed.map(|c| c.1).collect();
        let before = self.used.load(Relaxed);
        let finished = self.for_each(pages, &removed, |refs, pages, root| {
            refs.remove(pages, root)?;
            // Otherwise fewer pages stay than we have read already.
            Ok(refs.used.load(Relaxed) >= before / 2)
        });
        finished.ok()?.then_some(self)
    }

    /// Call `f` for all roots, on a few threads if there are many. Stops early, and returns
    /// `false`, when `f` does.
    fn for_each(
        &self,
        pages: &PageReader<'_>,
        roots: &[PageId],
        f: impl Fn(&Self, &mut PageReader<'_>, PageId) -> Result<bool> + Sync,
    ) -> Result<bool> {
        // Neighbours share a lot, and their new pages are next to each other.
        const CHUNK: usize = 64;
        // Leave some for queries. Checksums take most of the time.
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        let threads = (cores / 2).clamp(1, 4).min(roots.len().div_ceil(CHUNK));
        let (next, stop) = (AtomicUsize::new(0), AtomicBool::new(false));
        let work = || -> Result<()> {
            let mut pages = PageReader::new(pages.io, pages.cache);
            while let Some(chunk) = roots.chunks(CHUNK).nth(next.fetch_add(1, Relaxed)) {
                for &root in chunk {
                    if stop.load(Relaxed) {
                        return Ok(());
                    }
                    let res = f(self, &mut pages, root);
                    if !matches!(res, Ok(true)) {
                        stop.store(true, Relaxed);
                        res?;
                    }
                }
            }
            Ok(())
        };
        std::thread::scope(|scope| {
            let others: Vec<_> = (1..threads).map(|_| scope.spawn(work)).collect();
            let mut res = work();
            for thread in others {
                let other = thread.join().unwrap_or_else(|e| resume_unwind(e));
                res = res.and(other);
            }
            res
        })?;
        Ok(!stop.into_inner())
    }

    fn count(&self, pid: PageId) -> Result<&AtomicU32> {
        self.counts
            .get(pid as usize)
            .ok_or_else(|| StoreError::CorruptPage {
                page_id: pid,
                reason: "a page in use was never allocated".into(),
            })
    }

    /// Reads the pages that were not in use before.
    fn add(&self, pages: &mut PageReader<'_>, root: PageId) -> Result<()> {
        let mut todo = vec![root];
        while let Some(pid) = todo.pop() {
            if pid != 0 && self.count(pid)?.fetch_add(1, Relaxed) == 0 {
                self.used.fetch_add(1, Relaxed);
                linked_pages(&*pages.read(pid)?, |p| todo.push(p));
            }
        }
        Ok(())
    }

    /// Reads the pages that are no longer in use.
    fn remove(&self, pages: &mut PageReader<'_>, root: PageId) -> Result<()> {
        let mut todo = vec![root];
        while let Some(pid) = todo.pop() {
            if pid == 0 {
                continue;
            }
            match self.count(pid)?.fetch_sub(1, Relaxed) {
                0 => {
                    return Err(StoreError::CorruptPage {
                        page_id: pid,
                        reason: "an unused page is still referred to".into(),
                    });
                }
                1 => {
                    self.used.fetch_sub(1, Relaxed);
                    linked_pages(&*pages.read(pid)?, |p| todo.push(p));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Reads pages that are on disk already and do not change, without pushing others out of the
/// cache. The new pages of a commit are next to each other, so it reads some at a time.
pub(crate) struct PageReader<'a> {
    io: &'a dyn StorageIo,
    cache: &'a PageCache,
    first: PageId,
    buf: Vec<u8>,
    /// How much of `buf` is filled.
    len: usize,
}

impl<'a> PageReader<'a> {
    const PAGES: usize = 16;

    pub fn new(io: &'a dyn StorageIo, cache: &'a PageCache) -> Self {
        Self {
            io,
            cache,
            first: 0,
            buf: vec![0; Self::PAGES * PAGE_SIZE],
            len: 0,
        }
    }

    fn buffered(&self, pid: PageId) -> Option<&[u8; PAGE_SIZE]> {
        let at = usize::try_from(pid.checked_sub(self.first)?).ok()?;
        self.buf[..self.len].as_chunks().0.get(at)
    }

    fn read(&mut self, pid: PageId) -> Result<Arc<Page>> {
        if let Some(page) = self.cache.peek(pid) {
            return Ok(page);
        }
        if self.buffered(pid).is_none() {
            self.first = pid - pid % Self::PAGES as u64;
            self.len = 0;
            let offset = self.first * PAGE_SIZE as u64;
            self.len = self.io.read_at(offset, &mut self.buf)?;
        }
        match self.buffered(pid) {
            Some(bytes) => Ok(Arc::new(Page::from_bytes(pid, *bytes)?)),
            // Past the end of the file. Fails the same way as everywhere else.
            None => self.cache.get(self.io, pid),
        }
    }
}
