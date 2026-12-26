use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use parking_lot::RwLock;

use crate::error::Result;
use crate::io::StorageIo;
use crate::page::{Hash128, PAGE_SIZE, Page, PageId, PageKind};

const NUM_SHARDS: usize = 64;
const TLS_SLOTS: usize = 64;

static NEXT_STORE_ID: AtomicU64 = AtomicU64::new(1);

/// Fast non-cryptographic FxHasher (2 CPU instructions for `u64` PageId/CommitId vs SipHash!).
#[derive(Default, Clone, Copy)]
pub struct FxBuildHasher;

pub struct FxHasher {
    hash: u64,
}

impl BuildHasher for FxBuildHasher {
    type Hasher = FxHasher;
    #[inline]
    fn build_hasher(&self) -> FxHasher {
        FxHasher { hash: 0 }
    }
}

impl FxHasher {
    const K: u64 = 0x517c_c1b7_2722_0a95;

    #[inline]
    fn add_to_hash(&mut self, i: u64) {
        self.hash = (self.hash.rotate_left(5) ^ i).wrapping_mul(Self::K);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        while bytes.len() >= 8 {
            let v = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
            self.add_to_hash(v);
            bytes = &bytes[8..];
        }
        if bytes.len() >= 4 {
            let v = u32::from_ne_bytes(bytes[..4].try_into().unwrap()) as u64;
            self.add_to_hash(v);
            bytes = &bytes[4..];
        }
        for &b in bytes {
            self.add_to_hash(b as u64);
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add_to_hash(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add_to_hash(i as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }
}

pub type FxHashMap<K, V> = HashMap<K, V, FxBuildHasher>;
pub type FxHashSet<K> = std::collections::HashSet<K, FxBuildHasher>;

struct TlsSlot {
    page_id: PageId,
    page: Option<Arc<Page>>,
}

/// Neighbouring pages are written together, up to this many.
const MAX_WRITE_PAGES: usize = 64;

struct TlsInternalCache {
    store_id: u64,
    gc_epoch: u64,
    slots: [TlsSlot; TLS_SLOTS],
}

impl TlsInternalCache {
    fn new() -> Self {
        Self {
            store_id: 0,
            gc_epoch: 0,
            slots: std::array::from_fn(|_| TlsSlot {
                page_id: 0,
                page: None,
            }),
        }
    }

    #[inline]
    fn ensure_valid(&mut self, store_id: u64, gc_epoch: u64) {
        if self.store_id != store_id || self.gc_epoch != gc_epoch {
            for s in &mut self.slots {
                s.page_id = 0;
                s.page = None;
            }
            self.store_id = store_id;
            self.gc_epoch = gc_epoch;
        }
    }

    #[inline]
    fn slot_idx(page_id: PageId) -> usize {
        ((page_id.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 58) as usize) & (TLS_SLOTS - 1)
    }
}

thread_local! {
    static TLS_INTERNAL: RefCell<TlsInternalCache> = RefCell::new(TlsInternalCache::new());
}

struct CachedPage {
    page: Arc<Page>,
    dirty: bool,
}

/// Cache-line-padded atomic counter to prevent false sharing across parallel MVCC reader cores.
#[repr(align(64))]
struct PaddedCounter(AtomicU64);

/// Cache-line-padded shard lock to prevent false sharing between adjacent shards.
#[repr(align(64))]
struct PaddedShard(RwLock<CacheShard>);

struct CacheShard {
    capacity: usize,
    clean_count: usize,
    pages: FxHashMap<PageId, CachedPage>,
    evict_queue: VecDeque<PageId>,
}

impl CacheShard {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(8),
            clean_count: 0,
            pages: HashMap::with_hasher(FxBuildHasher),
            evict_queue: VecDeque::new(),
        }
    }

    /// O(1)-amortized eviction: only tracks clean pages in `evict_queue` and returns immediately
    /// when `clean_count == 0` (eliminating quadratic scans over dirty CoW pages!).
    #[inline]
    fn maybe_evict(&mut self) {
        if self.clean_count == 0 || self.pages.len() < self.capacity {
            return;
        }
        while self.pages.len() >= self.capacity && self.clean_count > 0 {
            let Some(pid) = self.evict_queue.pop_front() else {
                self.clean_count = 0;
                break;
            };
            let Some(entry) = self.pages.get(&pid) else {
                continue;
            };
            if entry.dirty {
                continue;
            }
            self.pages.remove(&pid);
            self.clean_count -= 1;
        }
    }

    /// Call this after the page became clean.
    fn queue_for_eviction(&mut self, pid: PageId) {
        self.clean_count += 1;
        self.evict_queue.push_back(pid);
        // Pages that were removed or changed leave their entry behind, and nothing takes it out
        // while the shard has room.
        if self.evict_queue.len() > 2 * self.pages.len().max(self.capacity) {
            let (pages, mut seen) = (&self.pages, FxHashSet::default());
            self.evict_queue
                .retain(|pid| pages.get(pid).is_some_and(|e| !e.dirty) && seen.insert(*pid));
        }
    }
}

/// 64-shard cache-line-padded concurrent page cache with FxHash and thread-local immutable
/// internal-page caching (zero cross-core atomic RMWs on hot root & internal B+Tree pages!).
pub struct PageCache {
    store_id: u64,
    gc_epoch: AtomicU64,
    shards: Vec<PaddedShard>,
    shard_hits: Vec<PaddedCounter>,
    misses: AtomicU64,
    dirty: AtomicUsize,
}

impl PageCache {
    pub fn new(capacity: usize) -> Self {
        let per_shard = (capacity / NUM_SHARDS).max(8);
        let shards = (0..NUM_SHARDS)
            .map(|_| PaddedShard(RwLock::new(CacheShard::new(per_shard))))
            .collect();
        let shard_hits = (0..NUM_SHARDS)
            .map(|_| PaddedCounter(AtomicU64::new(0)))
            .collect();
        Self {
            store_id: NEXT_STORE_ID.fetch_add(1, Ordering::Relaxed),
            gc_epoch: AtomicU64::new(1),
            shards,
            shard_hits,
            misses: AtomicU64::new(0),
            dirty: AtomicUsize::new(0),
        }
    }

    /// Bump GC epoch before recycling any freed `PageId` so thread-local caches invalidate safely.
    #[inline]
    pub fn bump_gc_epoch(&self) {
        self.gc_epoch.fetch_add(1, Ordering::Release);
    }

    #[inline]
    fn shard_idx(page_id: PageId) -> usize {
        ((page_id.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 58) as usize) & (NUM_SHARDS - 1)
    }

    #[inline]
    fn shard(&self, page_id: PageId) -> &RwLock<CacheShard> {
        &self.shards[Self::shard_idx(page_id)].0
    }

    pub fn stats(&self) -> (u64, u64, usize) {
        let total: usize = self.shards.iter().map(|s| s.0.read().pages.len()).sum();
        let hits: u64 = self
            .shard_hits
            .iter()
            .map(|c| c.0.load(Ordering::Relaxed))
            .sum();
        (hits, self.misses.load(Ordering::Relaxed), total)
    }

    /// Zero-refcount-bounce page visit: hits thread-local immutable cache for hot internal pages
    /// with ZERO locks and ZERO atomic RMWs, falling back to a single FxHash shard read for leaves!
    #[inline]
    pub fn with_page<R>(
        &self,
        io: &dyn StorageIo,
        page_id: PageId,
        f: impl FnOnce(&Page) -> R,
    ) -> Result<R> {
        let epoch = self.gc_epoch.load(Ordering::Acquire);
        let tls_idx = TlsInternalCache::slot_idx(page_id);
        let mut visit = Some(f);

        // Fast path: thread-local immutable internal-page hit (0 locks, 0 atomic RMWs!).
        let hit = TLS_INTERNAL.with(|cell| {
            let tls = cell.try_borrow().ok()?;
            if tls.store_id != self.store_id || tls.gc_epoch != epoch {
                return None;
            }
            let slot = &tls.slots[tls_idx];
            let page = slot.page.as_ref().filter(|_| slot.page_id == page_id)?;
            Some(visit.take()?(page))
        });
        if let Some(res) = hit {
            return Ok(res);
        }

        // Shard lookup, without touching the reference count of leaf pages.
        let mut internal = None;
        let res = {
            let shard = self.shard(page_id).read();
            shard.pages.get(&page_id).and_then(|entry| {
                if entry.page.kind() == PageKind::Internal {
                    internal = Some(Arc::clone(&entry.page));
                }
                Some(visit.take()?(&entry.page))
            })
        };
        let res = match (res, visit) {
            (Some(res), _) => res,
            (None, visit) => {
                let page = self.get(io, page_id)?;
                let visit = visit.expect("the page was not visited yet");
                let res = visit(&page);
                if page.kind() == PageKind::Internal {
                    internal = Some(page);
                }
                res
            }
        };
        // Check the epoch again, so that a concurrent GC can never leave a stale entry behind.
        if let Some(page) = internal
            && self.gc_epoch.load(Ordering::Acquire) == epoch
        {
            TLS_INTERNAL.with(|cell| {
                // Busy if `f` was called by another `with_page`.
                if let Ok(mut tls) = cell.try_borrow_mut() {
                    tls.ensure_valid(self.store_id, epoch);
                    tls.slots[tls_idx] = TlsSlot {
                        page_id,
                        page: Some(page),
                    };
                }
            });
        }
        Ok(res)
    }

    /// Parallel-safe page read: only takes a fast userspace `parking_lot::RwLock::read` on 1 of 64 shards!
    #[inline]
    pub fn get(&self, io: &dyn StorageIo, page_id: PageId) -> Result<Arc<Page>> {
        let sidx = Self::shard_idx(page_id);
        let shard_lock = &self.shards[sidx].0;
        {
            let shard = shard_lock.read();
            if let Some(entry) = shard.pages.get(&page_id) {
                self.shard_hits[sidx].0.fetch_add(1, Ordering::Relaxed);
                return Ok(Arc::clone(&entry.page));
            }
        }

        // Cache miss: read from StorageIo outside any lock!
        self.misses.fetch_add(1, Ordering::Relaxed);
        let page = Self::read(io, page_id)?;

        let mut shard = shard_lock.write();
        if let Some(existing) = shard.pages.get(&page_id) {
            return Ok(Arc::clone(&existing.page));
        }
        shard.maybe_evict();
        shard.pages.insert(
            page_id,
            CachedPage {
                page: Arc::clone(&page),
                dirty: false,
            },
        );
        shard.queue_for_eviction(page_id);
        Ok(page)
    }

    fn read(io: &dyn StorageIo, page_id: PageId) -> Result<Arc<Page>> {
        let mut buf = [0u8; PAGE_SIZE];
        let offset = page_id * PAGE_SIZE as u64;
        let n = io.read_at(offset, &mut buf)?;
        if n < PAGE_SIZE {
            return Err(crate::error::StoreError::CorruptPage {
                page_id,
                reason: format!("short read ({n} < {PAGE_SIZE})"),
            });
        }
        Ok(Arc::new(Page::from_bytes(page_id, buf)?))
    }

    /// For going through lots of pages without pushing out those that queries need.
    pub(crate) fn get_without_caching(
        &self,
        io: &dyn StorageIo,
        page_id: PageId,
    ) -> Result<Arc<Page>> {
        let cached = {
            let shard = self.shard(page_id).read();
            shard.pages.get(&page_id).map(|e| Arc::clone(&e.page))
        };
        cached.map_or_else(|| Self::read(io, page_id), Ok)
    }

    /// Fast 16-byte Merkle-lite subtree hash lookup without cloning `Arc<Page>` on cache hit!
    #[inline]
    pub fn get_subtree_hash(&self, io: &dyn StorageIo, page_id: PageId) -> Result<Hash128> {
        let sidx = Self::shard_idx(page_id);
        let shard_lock = &self.shards[sidx].0;
        {
            let shard = shard_lock.read();
            if let Some(entry) = shard.pages.get(&page_id) {
                self.shard_hits[sidx].0.fetch_add(1, Ordering::Relaxed);
                return Ok(entry.page.subtree_hash());
            }
        }
        Ok(self.get(io, page_id)?.subtree_hash())
    }

    /// Take an owned mutable `Page` for transient CoW in-place updates (zero-copy when unshared).
    pub fn take_mut(&self, io: &dyn StorageIo, page_id: PageId) -> Result<Page> {
        let sidx = Self::shard_idx(page_id);
        let shard_lock = &self.shards[sidx].0;
        {
            let mut shard = shard_lock.write();
            if let Some(entry) = shard.pages.remove(&page_id) {
                if entry.dirty {
                    self.dirty.fetch_sub(1, Ordering::Relaxed);
                } else {
                    shard.clean_count = shard.clean_count.saturating_sub(1);
                }
                self.shard_hits[sidx].0.fetch_add(1, Ordering::Relaxed);
                return match Arc::try_unwrap(entry.page) {
                    Ok(p) => Ok(p),
                    Err(shared) => Ok((*shared).clone()),
                };
            }
        }
        let arc = self.get(io, page_id)?;
        Ok((*arc).clone())
    }

    #[inline]
    pub fn put_dirty(&self, page_id: PageId, page: Page) {
        let arc = Arc::new(page);
        let mut shard_guard = self.shard(page_id).write();
        let shard = &mut *shard_guard;
        if let Some(existing) = shard.pages.get_mut(&page_id) {
            if !existing.dirty {
                shard.clean_count = shard.clean_count.saturating_sub(1);
                self.dirty.fetch_add(1, Ordering::Relaxed);
            }
            existing.page = arc;
            existing.dirty = true;
            return;
        }
        shard.maybe_evict();
        self.dirty.fetch_add(1, Ordering::Relaxed);
        shard.pages.insert(
            page_id,
            CachedPage {
                page: arc,
                dirty: true,
            },
        );
    }

    pub fn remove(&self, page_id: PageId) {
        let mut shard = self.shard(page_id).write();
        match shard.pages.remove(&page_id) {
            Some(entry) if entry.dirty => {
                self.dirty.fetch_sub(1, Ordering::Relaxed);
            }
            Some(_) => shard.clean_count = shard.clean_count.saturating_sub(1),
            None => {}
        }
    }

    pub fn dirty_count(&self) -> usize {
        self.dirty.load(Ordering::Relaxed)
    }

    /// Write all dirty pages to the data file, in the order of their ids, and sync it. Pages may
    /// change in the meantime, and then stay dirty, but only one thread at a time may call this.
    ///
    /// All pages stay dirty, and so in memory, if this fails: after a failed sync, the disk may
    /// have any version of them.
    pub fn flush_dirty(&self, io: &dyn StorageIo) -> Result<usize> {
        let mut dirty: Vec<(PageId, Arc<Page>)> = Vec::new();
        for s in &self.shards {
            let shard = s.0.read();
            let pages = shard.pages.iter().filter(|(_, e)| e.dirty);
            dirty.extend(pages.map(|(&id, e)| (id, Arc::clone(&e.page))));
        }
        dirty.sort_unstable_by_key(|(id, _)| *id);

        let mut buf = Vec::with_capacity(MAX_WRITE_PAGES * PAGE_SIZE);
        for run in dirty.chunk_by(|(a, _), (b, _)| a + 1 == *b) {
            for run in run.chunks(MAX_WRITE_PAGES) {
                buf.clear();
                for (_, page) in run {
                    page.write_sealed(&mut buf);
                }
                io.write_at(run[0].0 * PAGE_SIZE as u64, &buf)?;
            }
        }
        io.sync()?;

        for (id, page) in &dirty {
            let mut shard = self.shard(*id).write();
            if let Some(entry) = shard.pages.get_mut(id)
                && entry.dirty
                && Arc::ptr_eq(&entry.page, page)
            {
                entry.dirty = false;
                self.dirty.fetch_sub(1, Ordering::Relaxed);
                shard.queue_for_eviction(*id);
            }
        }
        for s in &self.shards {
            s.0.write().maybe_evict();
        }
        Ok(dirty.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::SimIo;

    /// A small database that is vacuumed all the time never evicts anything.
    #[test]
    fn the_eviction_queue_does_not_grow_forever() {
        let (cache, io) = (PageCache::new(6_400), SimIo::new());
        for _ in 0..20 {
            for pid in 3..1_003 {
                cache.remove(pid);
                cache.put_dirty(pid, Page::new(PageKind::Leaf, 1));
            }
            cache.flush_dirty(&io).unwrap();
        }
        let queued = |s: &PaddedShard| s.0.read().evict_queue.len();
        let queued: usize = cache.shards.iter().map(queued).sum();
        assert!(queued <= 2 * 6_400, "{queued} entries for 1,000 pages");

        // Nothing that can be evicted was forgotten.
        for shard in &cache.shards {
            let mut shard = shard.0.write();
            shard.capacity = 1;
            shard.maybe_evict();
            assert!(shard.pages.is_empty() && shard.clean_count == 0);
        }
    }
}
