use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::RwLock;

use crate::error::Result;
use crate::io::StorageIo;
use crate::page::{Hash128, PAGE_SIZE, Page, PageId};

const NUM_SHARDS: usize = 64;

struct CachedPage {
    page: Arc<Page>,
    dirty: bool,
}

/// Cache-line-padded atomic counter to prevent false sharing across parallel MVCC reader cores.
#[repr(align(64))]
struct PaddedCounter(AtomicU64);

struct CacheShard {
    capacity: usize,
    pages: HashMap<PageId, CachedPage>,
    evict_queue: VecDeque<PageId>,
}

impl CacheShard {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(8),
            pages: HashMap::new(),
            evict_queue: VecDeque::new(),
        }
    }

    fn maybe_evict(&mut self) {
        let mut scans = 0;
        let max_scans = self.evict_queue.len().saturating_mul(2).max(16);
        while self.pages.len() >= self.capacity && scans < max_scans {
            scans += 1;
            let Some(pid) = self.evict_queue.pop_front() else {
                break;
            };
            let Some(entry) = self.pages.get(&pid) else {
                continue;
            };
            if entry.dirty {
                self.evict_queue.push_back(pid);
                continue;
            }
            self.pages.remove(&pid);
        }
    }
}

/// 16-shard concurrent page cache enabling parallel lock-free-contended MVCC readers
/// with zero-copy `Arc<Page>` hits and write-back CoW checkpointing.
pub struct PageCache {
    shards: Vec<RwLock<CacheShard>>,
    shard_hits: Vec<PaddedCounter>,
    misses: AtomicU64,
}

impl PageCache {
    pub fn new(capacity: usize) -> Self {
        let per_shard = (capacity / NUM_SHARDS).max(8);
        let shards = (0..NUM_SHARDS)
            .map(|_| RwLock::new(CacheShard::new(per_shard)))
            .collect();
        let shard_hits = (0..NUM_SHARDS)
            .map(|_| PaddedCounter(AtomicU64::new(0)))
            .collect();
        Self {
            shards,
            shard_hits,
            misses: AtomicU64::new(0),
        }
    }

    #[inline]
    fn shard_idx(page_id: PageId) -> usize {
        ((page_id.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 58) as usize) & (NUM_SHARDS - 1)
    }

    #[inline]
    fn shard(&self, page_id: PageId) -> &RwLock<CacheShard> {
        &self.shards[Self::shard_idx(page_id)]
    }

    pub fn stats(&self) -> (u64, u64, usize) {
        let total: usize = self.shards.iter().map(|s| s.read().pages.len()).sum();
        let hits: u64 = self
            .shard_hits
            .iter()
            .map(|c| c.0.load(Ordering::Relaxed))
            .sum();
        (hits, self.misses.load(Ordering::Relaxed), total)
    }

    /// Zero-refcount-bounce page visit: passes `&Page` directly under a brief shared read guard
    /// without `Arc::clone` / `Arc::drop` atomic RMWs on hot root/internal pages!
    #[inline]
    pub fn with_page<R>(
        &self,
        io: &dyn StorageIo,
        page_id: PageId,
        f: impl FnOnce(&Page) -> R,
    ) -> Result<R> {
        let sidx = Self::shard_idx(page_id);
        let shard_lock = &self.shards[sidx];
        {
            let shard = shard_lock.read();
            if let Some(entry) = shard.pages.get(&page_id) {
                return Ok(f(&entry.page));
            }
        }
        let page = self.get(io, page_id)?;
        Ok(f(&page))
    }

    /// Parallel-safe page read: only takes a fast userspace `parking_lot::RwLock::read` on 1 of 64 shards!
    #[inline]
    pub fn get(&self, io: &dyn StorageIo, page_id: PageId) -> Result<Arc<Page>> {
        let sidx = Self::shard_idx(page_id);
        let shard_lock = &self.shards[sidx];
        {
            let shard = shard_lock.read();
            if let Some(entry) = shard.pages.get(&page_id) {
                self.shard_hits[sidx].0.fetch_add(1, Ordering::Relaxed);
                return Ok(Arc::clone(&entry.page));
            }
        }

        // Cache miss: read from StorageIo outside any lock!
        self.misses.fetch_add(1, Ordering::Relaxed);
        let mut buf = [0u8; PAGE_SIZE];
        let offset = page_id * PAGE_SIZE as u64;
        let n = io.read_at(offset, &mut buf)?;
        if n < PAGE_SIZE {
            return Err(crate::error::StoreError::CorruptPage {
                page_id,
                reason: format!("short read ({n} < {PAGE_SIZE})"),
            });
        }
        let page = Arc::new(Page::from_bytes(page_id, buf)?);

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
        shard.evict_queue.push_back(page_id);
        Ok(page)
    }

    /// Fast 16-byte Merkle-lite subtree hash lookup without cloning `Arc<Page>` on cache hit!
    #[inline]
    pub fn get_subtree_hash(&self, io: &dyn StorageIo, page_id: PageId) -> Result<Hash128> {
        let sidx = Self::shard_idx(page_id);
        let shard_lock = &self.shards[sidx];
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
        let shard_lock = &self.shards[sidx];
        {
            let mut shard = shard_lock.write();
            if let Some(entry) = shard.pages.remove(&page_id) {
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

    pub fn put_dirty(&self, page_id: PageId, page: Page) {
        let arc = Arc::new(page);
        let mut shard = self.shard(page_id).write();
        if let Some(existing) = shard.pages.get_mut(&page_id) {
            existing.page = arc;
            existing.dirty = true;
            return;
        }
        shard.maybe_evict();
        shard.pages.insert(
            page_id,
            CachedPage {
                page: arc,
                dirty: true,
            },
        );
        shard.evict_queue.push_back(page_id);
    }

    pub fn remove(&self, page_id: PageId) {
        self.shard(page_id).write().pages.remove(&page_id);
    }

    pub fn dirty_count(&self) -> usize {
        self.shards
            .iter()
            .map(|s| s.read().pages.values().filter(|p| p.dirty).count())
            .sum()
    }

    /// Flush all dirty pages to the data file in sorted PageId order (sealing checksums on flush).
    pub fn flush_dirty(&self, io: &dyn StorageIo) -> Result<usize> {
        let mut dirty_ids: Vec<PageId> = Vec::new();
        for s in &self.shards {
            let guard = s.read();
            for (&id, e) in &guard.pages {
                if e.dirty {
                    dirty_ids.push(id);
                }
            }
        }
        dirty_ids.sort_unstable();
        for &id in &dirty_ids {
            let mut shard = self.shard(id).write();
            if let Some(entry) = shard.pages.get_mut(&id)
                && entry.dirty
            {
                let page_mut = Arc::make_mut(&mut entry.page);
                page_mut.seal_checksum();
                io.write_at(id * PAGE_SIZE as u64, &*page_mut.data)?;
                entry.dirty = false;
            }
        }
        for s in &self.shards {
            s.write().maybe_evict();
        }
        Ok(dirty_ids.len())
    }
}
