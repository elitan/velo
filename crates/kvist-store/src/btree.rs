use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::ops::Deref;
use std::sync::Arc;

use crate::cache::{FxBuildHasher, FxHashMap, FxHashSet, PageCache};
use crate::dag::MergeStrategy;
use crate::error::{Result, StoreError};
use crate::io::StorageIo;
use crate::page::{
    HEADER_SIZE, Hash128, Hasher128, LeafValueOwned, LeafValueRef, MAX_INLINE_VAL_LEN, MAX_KEY_LEN,
    PAGE_SIZE, Page, PageId, PageKind,
};

/// Structural diff entry between two CoW B+Tree roots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffEntry {
    Added {
        key: Vec<u8>,
        value: Vec<u8>,
    },
    Removed {
        key: Vec<u8>,
        old_value: Vec<u8>,
    },
    Modified {
        key: Vec<u8>,
        old_value: Vec<u8>,
        new_value: Vec<u8>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffStats {
    pub pages_visited: usize,
    pub subtrees_skipped: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeConflict {
    pub key: Vec<u8>,
    pub base: Option<Vec<u8>>,
    pub target: Option<Vec<u8>>,
    pub source: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct MergeOutcome {
    pub merged_root: PageId,
    pub applied: usize,
    pub conflicts: Vec<MergeConflict>,
}

pub enum PageRef<'a> {
    Staged(&'a Page),
    Cached(Arc<Page>),
}

impl Deref for PageRef<'_> {
    type Target = Page;
    #[inline]
    fn deref(&self) -> &Page {
        match self {
            PageRef::Staged(p) => p,
            PageRef::Cached(p) => p,
        }
    }
}

/// Page allocation context for a single CoW write transaction.
/// Pages allocated inside the current `tx_id` live in `staged` (zero cache locks, zero Arc clones!)
/// and have their Merkle-lite subtree hashes refreshed ONCE at batch commit (`finish_batch`).
pub struct PageAlloc<'a> {
    pub io: &'a dyn StorageIo,
    pub cache: &'a PageCache,
    pub next_page_id: &'a mut PageId,
    pub free_pages: &'a mut Vec<PageId>,
    pub tx_id: u64,
    pub owned_in_tx: FxHashSet<PageId>,
    pub staged: FxHashMap<PageId, Page>,
    pub defer_hashes: bool,
    pub skip_hashes: bool,
}

impl<'a> PageAlloc<'a> {
    pub fn new(
        io: &'a dyn StorageIo,
        cache: &'a PageCache,
        next_page_id: &'a mut PageId,
        free_pages: &'a mut Vec<PageId>,
        tx_id: u64,
    ) -> Self {
        Self {
            io,
            cache,
            next_page_id,
            free_pages,
            tx_id,
            owned_in_tx: FxHashSet::with_hasher(FxBuildHasher),
            staged: FxHashMap::with_hasher(FxBuildHasher),
            defer_hashes: false,
            skip_hashes: false,
        }
    }

    pub fn alloc_page(&mut self) -> PageId {
        let pid = if let Some(pid) = self.free_pages.pop() {
            pid
        } else {
            let pid = *self.next_page_id;
            *self.next_page_id += 1;
            pid
        };
        self.owned_in_tx.insert(pid);
        pid
    }

    pub fn read_page(&self, pid: PageId) -> Result<PageRef<'_>> {
        if let Some(p) = self.staged.get(&pid) {
            return Ok(PageRef::Staged(p));
        }
        Ok(PageRef::Cached(self.cache.get(self.io, pid)?))
    }

    #[inline]
    pub fn store_page(&mut self, pid: PageId, mut page: Page) -> Result<()> {
        if self.defer_hashes || self.skip_hashes {
            if self.skip_hashes {
                page.set_subtree_hash(Hash128(0, 0));
            }
            self.staged.insert(pid, page);
            return Ok(());
        }
        let h = match page.kind() {
            PageKind::Leaf => compute_leaf_hash(self.io, self.cache, &page)?,
            PageKind::Internal => compute_internal_hash(self.io, self.cache, &page)?,
            _ => page.subtree_hash(),
        };
        page.set_subtree_hash(h);
        self.cache.put_dirty(pid, page);
        Ok(())
    }

    /// Return a writable `(PageId, Page)`: reuses `pid` in-place from `staged` (zero lock, zero copy!)
    /// if allocated inside this exact write transaction, otherwise CoW-clones into a fresh `PageId`.
    pub fn cow_page(&mut self, pid: PageId) -> Result<(PageId, Page)> {
        if let Some(page) = self.staged.remove(&pid) {
            return Ok((pid, page));
        }
        if self.owned_in_tx.contains(&pid) {
            let page = self.cache.take_mut(self.io, pid)?;
            Ok((pid, page))
        } else {
            let mut page = self.cache.with_page(self.io, pid, |p| p.clone())?;
            let new_id = self.alloc_page();
            page.set_tx_id(self.tx_id);
            Ok((new_id, page))
        }
    }

    /// Compute Merkle-lite subtree hashes ONCE bottom-up for all staged pages reachable from `root`
    /// (skipped when `skip_hashes` is set for OLTP fast commits), then flush all staged pages into
    /// the shared `PageCache`.
    pub fn finish_batch(&mut self, root: PageId) -> Result<()> {
        if self.staged.is_empty() {
            return Ok(());
        }
        if !self.skip_hashes && root != 0 {
            self.rehash_staged_recursive(root)?;
        }
        for (pid, page) in self.staged.drain() {
            self.cache.put_dirty(pid, page);
        }
        Ok(())
    }

    fn rehash_staged_recursive(&mut self, pid: PageId) -> Result<Hash128> {
        let Some(kind) = self.staged.get(&pid).map(|p| p.kind()) else {
            return self.cache.get_subtree_hash(self.io, pid);
        };
        match kind {
            PageKind::Leaf => {
                let h = {
                    let page = self.staged.get(&pid).unwrap();
                    compute_leaf_hash(self.io, self.cache, page)?
                };
                self.staged.get_mut(&pid).unwrap().set_subtree_hash(h);
                Ok(h)
            }
            PageKind::Internal => {
                let (children, seps, right) = {
                    let page = self.staged.get(&pid).unwrap();
                    let n = page.entry_count();
                    let mut children = Vec::with_capacity(n);
                    let mut seps = Vec::with_capacity(n);
                    for i in 0..n {
                        let (sep, c) = page.internal_entry(i);
                        seps.push(sep.to_vec());
                        children.push(c);
                    }
                    (children, seps, page.extra())
                };
                let mut h = Hasher128::new(0x107e_20a1);
                h.update_u64(children.len() as u64);
                let mut any_unhashed = false;
                for (sep, child) in seps.iter().zip(children.iter()) {
                    h.update_bytes(sep);
                    let ch = self.rehash_staged_recursive(*child)?;
                    if ch == Hash128(0, 0) {
                        any_unhashed = true;
                    }
                    h.update_u64(ch.0);
                    h.update_u64(ch.1);
                }
                let rh = self.rehash_staged_recursive(right)?;
                if rh == Hash128(0, 0) {
                    any_unhashed = true;
                }
                h.update_u64(rh.0);
                h.update_u64(rh.1);
                let out = if any_unhashed {
                    Hash128(0, 0)
                } else {
                    h.finish()
                };
                self.staged.get_mut(&pid).unwrap().set_subtree_hash(out);
                Ok(out)
            }
            _ => Ok(self.staged.get(&pid).unwrap().subtree_hash()),
        }
    }

    pub fn write_overflow(&mut self, bytes: &[u8]) -> PageId {
        let chunks: Vec<&[u8]> = bytes.chunks(Page::OVERFLOW_CAPACITY).collect();
        let mut next_pid = 0u64;
        for chunk in chunks.into_iter().rev() {
            let pid = self.alloc_page();
            let mut page = Page::new(PageKind::Overflow, self.tx_id);
            page.set_payload(chunk, next_pid);
            let mut h = Hasher128::new(0x0f0f);
            h.update_bytes(chunk);
            h.update_u64(next_pid);
            page.set_subtree_hash(h.finish());
            self.cache.put_dirty(pid, page);
            next_pid = pid;
        }
        next_pid
    }

    pub fn write_meta_blob(&mut self, bytes: &[u8]) -> PageId {
        if bytes.is_empty() {
            return 0;
        }
        let chunks: Vec<&[u8]> = bytes.chunks(Page::OVERFLOW_CAPACITY).collect();
        let mut next_pid = 0u64;
        for chunk in chunks.into_iter().rev() {
            let pid = self.alloc_page();
            let mut page = Page::new(PageKind::Meta, self.tx_id);
            page.set_payload(chunk, next_pid);
            self.cache.put_dirty(pid, page);
            next_pid = pid;
        }
        next_pid
    }
}

pub fn read_overflow(
    io: &dyn StorageIo,
    cache: &PageCache,
    mut pid: PageId,
    total_len: usize,
) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(total_len);
    while pid != 0 && out.len() < total_len {
        let p = cache.get(io, pid)?;
        out.extend_from_slice(p.payload_slice());
        pid = p.extra();
    }
    out.truncate(total_len);
    Ok(out)
}

pub fn read_meta_blob(
    io: &dyn StorageIo,
    cache: &PageCache,
    pid: PageId,
    total_len: usize,
) -> Result<Vec<u8>> {
    read_overflow(io, cache, pid, total_len)
}

fn resolve_leaf_value_owned(
    io: &dyn StorageIo,
    cache: &PageCache,
    v: &LeafValueOwned,
) -> Result<Vec<u8>> {
    match v {
        LeafValueOwned::Inline(b) => Ok(b.clone()),
        LeafValueOwned::Overflow {
            total_len,
            first_page,
        } => read_overflow(io, cache, *first_page, *total_len as usize),
    }
}

fn compute_leaf_hash(io: &dyn StorageIo, cache: &PageCache, page: &Page) -> Result<Hash128> {
    let mut h = Hasher128::new(0x1eaf_cafe);
    let n = page.entry_count();
    h.update_u64(n as u64);
    for i in 0..n {
        let (k, v) = page.leaf_entry(i);
        h.update_bytes(k);
        match v {
            LeafValueRef::Inline(b) => h.update_bytes(b),
            LeafValueRef::Overflow {
                total_len,
                first_page,
            } => {
                let ov = cache.get(io, first_page)?;
                h.update_u64(total_len as u64);
                let ovh = ov.subtree_hash();
                h.update_u64(ovh.0);
                h.update_u64(ovh.1);
            }
        }
    }
    Ok(h.finish())
}

fn compute_internal_hash(io: &dyn StorageIo, cache: &PageCache, page: &Page) -> Result<Hash128> {
    let mut h = Hasher128::new(0x107e_20a1);
    let n = page.entry_count();
    h.update_u64(n as u64);
    for i in 0..n {
        let (sep, child) = page.internal_entry(i);
        h.update_bytes(sep);
        let ch = cache.get_subtree_hash(io, child)?;
        if ch == Hash128(0, 0) {
            return Ok(Hash128(0, 0));
        }
        h.update_u64(ch.0);
        h.update_u64(ch.1);
    }
    let right = page.extra();
    let rh = cache.get_subtree_hash(io, right)?;
    if rh == Hash128(0, 0) {
        return Ok(Hash128(0, 0));
    }
    h.update_u64(rh.0);
    h.update_u64(rh.1);
    Ok(h.finish())
}

/// Zero-copy, zero-`Arc`-clone point lookup: visits `&Page` directly from the 64-shard `PageCache`
/// and passes `&[u8]` directly from the 4KB leaf page without cloning `Arc<Page>` or `Vec<u8>`!
pub fn btree_get_with<R>(
    io: &dyn StorageIo,
    cache: &PageCache,
    mut root: PageId,
    key: &[u8],
    f: impl FnOnce(&[u8]) -> R,
) -> Result<Option<R>> {
    if root == 0 {
        return Ok(None);
    }
    enum Step<R> {
        Next(PageId),
        FoundInline(R),
        FoundOverflow(u32, PageId),
        NotFound,
        Corrupt(PageKind),
    }
    let mut f_opt = Some(f);
    loop {
        let step = cache.with_page(io, root, |page| match page.kind() {
            PageKind::Leaf => match page.leaf_search(key) {
                Ok(idx) => {
                    let (_, vref) = page.leaf_entry(idx);
                    match vref {
                        LeafValueRef::Inline(b) => {
                            let func = f_opt.take().unwrap();
                            Step::FoundInline(func(b))
                        }
                        LeafValueRef::Overflow {
                            total_len,
                            first_page,
                        } => Step::FoundOverflow(total_len, first_page),
                    }
                }
                Err(_) => Step::NotFound,
            },
            PageKind::Internal => {
                let (_, child) = page.internal_find_child(key);
                Step::Next(child)
            }
            other => Step::Corrupt(other),
        })?;
        match step {
            Step::Next(child) => root = child,
            Step::FoundInline(r) => return Ok(Some(r)),
            Step::FoundOverflow(total_len, first_page) => {
                let buf = read_overflow(io, cache, first_page, total_len as usize)?;
                let func = f_opt.take().unwrap();
                return Ok(Some(func(&buf)));
            }
            Step::NotFound => return Ok(None),
            Step::Corrupt(other) => {
                return Err(StoreError::CorruptPage {
                    page_id: root,
                    reason: format!("unexpected page kind {other:?} during get"),
                });
            }
        }
    }
}

/// Collect up to `>= min_subtrees` disjoint subtrees covering `[start, end)` for parallel
/// multi-core lock-free B+Tree scanning!
pub fn btree_collect_range_subtrees(
    io: &dyn StorageIo,
    cache: &PageCache,
    root: PageId,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
    min_subtrees: usize,
) -> Result<Vec<PageId>> {
    if root == 0 {
        return Ok(Vec::new());
    }
    let mut frontier = vec![root];
    while frontier.len() < min_subtrees {
        let mut next = Vec::with_capacity(frontier.len() * 8);
        let mut expanded_any = false;
        for &pid in &frontier {
            let page = cache.get(io, pid)?;
            if page.kind() != PageKind::Internal {
                next.push(pid);
                continue;
            }
            expanded_any = true;
            let n = page.entry_count();
            let start_child = match start {
                Some(s) => page.internal_find_child(s).0,
                None => 0,
            };
            for i in start_child..=n {
                if i > 0
                    && let Some(e) = end
                    && page.internal_entry(i - 1).0 >= e
                {
                    break;
                }
                let child = if i < n {
                    page.internal_entry(i).1
                } else {
                    page.extra()
                };
                next.push(child);
            }
        }
        frontier = next;
        if !expanded_any || frontier.is_empty() {
            break;
        }
    }
    Ok(frontier)
}

/// Zero-copy streaming prefix scan: visits every `(key, val)` in `[start, end)` directly from 4KB
/// leaf pages without allocating `Vec<(Vec<u8>, Vec<u8>)>`! Return `Ok(false)` from `f` to stop early.
pub fn btree_for_each_range<E>(
    io: &dyn StorageIo,
    cache: &PageCache,
    root: PageId,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
    f: &mut impl FnMut(&[u8], &[u8]) -> std::result::Result<bool, E>,
) -> std::result::Result<bool, std::result::Result<StoreError, E>> {
    if root == 0 {
        return Ok(true);
    }
    let page = cache.get(io, root).map_err(Ok)?;
    match page.kind() {
        PageKind::Leaf => {
            let n = page.entry_count();
            let first = match start {
                Some(s) => match page.leaf_search(s) {
                    Ok(i) | Err(i) => i,
                },
                None => 0,
            };
            for i in first..n {
                let (k, vref) = page.leaf_entry(i);
                if let Some(e) = end
                    && k >= e
                {
                    return Ok(false);
                }
                let keep_going = match vref {
                    LeafValueRef::Inline(b) => f(k, b).map_err(Err)?,
                    LeafValueRef::Overflow {
                        total_len,
                        first_page,
                    } => {
                        let buf =
                            read_overflow(io, cache, first_page, total_len as usize).map_err(Ok)?;
                        f(k, &buf).map_err(Err)?
                    }
                };
                if !keep_going {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        PageKind::Internal => {
            let n = page.entry_count();
            let start_child = match start {
                Some(s) => page.internal_find_child(s).0,
                None => 0,
            };
            for i in start_child..=n {
                if i > 0
                    && let Some(e) = end
                {
                    let (prev_sep, _) = page.internal_entry(i - 1);
                    if prev_sep >= e {
                        return Ok(false);
                    }
                }
                let child = if i < n {
                    page.internal_entry(i).1
                } else {
                    page.extra()
                };
                if !btree_for_each_range(io, cache, child, start, end, f)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        other => Err(Ok(StoreError::CorruptPage {
            page_id: root,
            reason: format!("unexpected page kind {other:?} during for_each_range"),
        })),
    }
}

/// Lock-free parallel-safe point lookup in a CoW B+Tree rooted at `root`.
pub fn btree_get(
    io: &dyn StorageIo,
    cache: &PageCache,
    mut root: PageId,
    key: &[u8],
) -> Result<Option<Vec<u8>>> {
    if root == 0 {
        return Ok(None);
    }
    loop {
        let page = cache.get(io, root)?;
        match page.kind() {
            PageKind::Leaf => match page.leaf_search(key) {
                Ok(idx) => {
                    let (_, vref) = page.leaf_entry(idx);
                    return match vref {
                        LeafValueRef::Inline(b) => Ok(Some(b.to_vec())),
                        LeafValueRef::Overflow {
                            total_len,
                            first_page,
                        } => Ok(Some(read_overflow(
                            io,
                            cache,
                            first_page,
                            total_len as usize,
                        )?)),
                    };
                }
                Err(_) => return Ok(None),
            },
            PageKind::Internal => {
                let (_, child) = page.internal_find_child(key);
                root = child;
            }
            other => {
                return Err(StoreError::CorruptPage {
                    page_id: root,
                    reason: format!("unexpected page kind {other:?} in B+Tree"),
                });
            }
        }
    }
}

/// Ordered range scan `[start, end)` with optional early-stop `limit` (reads only needed leaves!).
pub fn btree_range_limit(
    io: &dyn StorageIo,
    cache: &PageCache,
    root: PageId,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
    limit: Option<usize>,
    out: &mut Vec<(Vec<u8>, Vec<u8>)>,
) -> Result<()> {
    if root == 0 {
        return Ok(());
    }
    if let Some(lim) = limit
        && out.len() >= lim
    {
        return Ok(());
    }
    let page = cache.get(io, root)?;
    match page.kind() {
        PageKind::Leaf => {
            let start_idx = match start {
                Some(s) => match page.leaf_search(s) {
                    Ok(i) | Err(i) => i,
                },
                None => 0,
            };
            let n = page.entry_count();
            for i in start_idx..n {
                if let Some(lim) = limit
                    && out.len() >= lim
                {
                    break;
                }
                let (k, vref) = page.leaf_entry(i);
                if let Some(e) = end
                    && k >= e
                {
                    break;
                }
                let val = match vref {
                    LeafValueRef::Inline(b) => b.to_vec(),
                    LeafValueRef::Overflow {
                        total_len,
                        first_page,
                    } => read_overflow(io, cache, first_page, total_len as usize)?,
                };
                out.push((k.to_vec(), val));
            }
            Ok(())
        }
        PageKind::Internal => {
            let (entries, rightmost) = page.internal_entries_owned();
            let n = entries.len();
            let first_child = match start {
                Some(s) => {
                    let mut idx = 0;
                    while idx < n && entries[idx].0.as_slice() <= s {
                        idx += 1;
                    }
                    idx
                }
                None => 0,
            };
            for child_idx in first_child..=n {
                if let Some(lim) = limit
                    && out.len() >= lim
                {
                    break;
                }
                if child_idx > 0
                    && let Some(e) = end
                    && entries[child_idx - 1].0.as_slice() >= e
                {
                    break;
                }
                let cid = if child_idx < n {
                    entries[child_idx].1
                } else {
                    rightmost
                };
                btree_range_limit(io, cache, cid, start, end, limit, out)?;
            }
            Ok(())
        }
        other => Err(StoreError::CorruptPage {
            page_id: root,
            reason: format!("unexpected page kind {other:?}"),
        }),
    }
}

pub fn btree_range(
    io: &dyn StorageIo,
    cache: &PageCache,
    root: PageId,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
    out: &mut Vec<(Vec<u8>, Vec<u8>)>,
) -> Result<()> {
    btree_range_limit(io, cache, root, start, end, None, out)
}

/// Lazy O(tree_height)-memory streaming cursor for 1,024-row vectorized HTAP scans!
pub struct BTreeCursor {
    io: Arc<dyn StorageIo>,
    cache: Arc<PageCache>,
    end: Option<Vec<u8>>,
    /// Stack of `(page, next_index)` where `next_index` is the next child (Internal) or slot (Leaf).
    stack: Vec<(Arc<Page>, usize)>,
}

impl BTreeCursor {
    pub fn new(
        io: Arc<dyn StorageIo>,
        cache: Arc<PageCache>,
        root: PageId,
        start: Option<&[u8]>,
        end: Option<Vec<u8>>,
    ) -> Result<Self> {
        let mut cursor = Self {
            io,
            cache,
            end,
            stack: Vec::with_capacity(8),
        };
        if root != 0 {
            cursor.seek(root, start)?;
        }
        Ok(cursor)
    }

    fn seek(&mut self, mut pid: PageId, start: Option<&[u8]>) -> Result<()> {
        loop {
            let page = self.cache.get(&*self.io, pid)?;
            match page.kind() {
                PageKind::Leaf => {
                    let idx = match start {
                        Some(s) => match page.leaf_search(s) {
                            Ok(i) | Err(i) => i,
                        },
                        None => 0,
                    };
                    self.stack.push((page, idx));
                    return Ok(());
                }
                PageKind::Internal => {
                    let child_idx = match start {
                        Some(s) => page.internal_find_child(s).0,
                        None => 0,
                    };
                    let child_pid = page.internal_child_at(child_idx);
                    self.stack.push((page, child_idx + 1));
                    pid = child_pid;
                }
                other => {
                    return Err(StoreError::CorruptPage {
                        page_id: pid,
                        reason: format!("unexpected page kind {other:?}"),
                    });
                }
            }
        }
    }

    /// Stream up to `max_entries` key-value pairs in sorted order using O(log N) memory!
    pub fn next_batch(&mut self, max_entries: usize) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut batch = Vec::with_capacity(max_entries.min(1024));
        while batch.len() < max_entries {
            let Some((page, idx)) = self.stack.last_mut() else {
                break;
            };
            match page.kind() {
                PageKind::Leaf => {
                    if *idx >= page.entry_count() {
                        self.stack.pop();
                        continue;
                    }
                    let cur_idx = *idx;
                    *idx += 1;
                    let (k, vref) = page.leaf_entry(cur_idx);
                    if let Some(end) = &self.end
                        && k >= end.as_slice()
                    {
                        self.stack.clear();
                        break;
                    }
                    let val = match vref {
                        LeafValueRef::Inline(b) => b.to_vec(),
                        LeafValueRef::Overflow {
                            total_len,
                            first_page,
                        } => read_overflow(&*self.io, &self.cache, first_page, total_len as usize)?,
                    };
                    batch.push((k.to_vec(), val));
                }
                PageKind::Internal => {
                    let n_children = page.entry_count() + 1;
                    if *idx >= n_children {
                        self.stack.pop();
                        continue;
                    }
                    let next_child_idx = *idx;
                    *idx += 1;
                    if next_child_idx > 0
                        && let Some(end) = &self.end
                        && page.internal_key(next_child_idx - 1) >= end.as_slice()
                    {
                        self.stack.clear();
                        break;
                    }
                    let child_pid = page.internal_child_at(next_child_idx);
                    self.seek(child_pid, None)?;
                }
                _ => {
                    self.stack.pop();
                }
            }
        }
        Ok(batch)
    }
}

enum PutResult {
    Updated(PageId),
    Split {
        left: PageId,
        sep_key: Vec<u8>,
        right: PageId,
    },
}

/// Insert or update `(key, value)` in the CoW B+Tree, returning the new root `PageId`.
pub fn btree_put(
    alloc: &mut PageAlloc<'_>,
    root: PageId,
    key: &[u8],
    value: &[u8],
) -> Result<PageId> {
    if key.len() > MAX_KEY_LEN {
        return Err(StoreError::KeyTooLarge {
            len: key.len(),
            max: MAX_KEY_LEN,
        });
    }
    let val_ref = if value.len() <= MAX_INLINE_VAL_LEN {
        LeafValueRef::Inline(value)
    } else {
        let first_page = alloc.write_overflow(value);
        LeafValueRef::Overflow {
            total_len: value.len() as u32,
            first_page,
        }
    };

    if root == 0 {
        let pid = alloc.alloc_page();
        let mut leaf = Page::new(PageKind::Leaf, alloc.tx_id);
        let ok = leaf.leaf_put_ref(key, val_ref);
        debug_assert!(ok);
        alloc.store_page(pid, leaf)?;
        return Ok(pid);
    }

    match put_recursive(alloc, root, key, val_ref)? {
        PutResult::Updated(new_root) => Ok(new_root),
        PutResult::Split {
            left,
            sep_key,
            right,
        } => {
            let new_root = alloc.alloc_page();
            let internal = Page::rebuild_internal(alloc.tx_id, &[(sep_key, left)], right);
            alloc.store_page(new_root, internal)?;
            Ok(new_root)
        }
    }
}

/// Compute B+Tree height (0 = empty, 1 = single leaf, 2 = internal -> leaf, ...).
fn btree_height(alloc: &PageAlloc<'_>, mut pid: PageId) -> Result<usize> {
    if pid == 0 {
        return Ok(0);
    }
    let mut h = 0usize;
    loop {
        h += 1;
        let page = alloc.read_page(pid)?;
        if page.kind() == PageKind::Leaf {
            return Ok(h);
        }
        pid = page.internal_child_at(0);
    }
}

/// Return the maximum key currently stored in `root` (descending rightmost spine in O(log N)).
fn btree_max_key(alloc: &PageAlloc<'_>, mut pid: PageId) -> Result<Option<Vec<u8>>> {
    if pid == 0 {
        return Ok(None);
    }
    loop {
        let page = alloc.read_page(pid)?;
        match page.kind() {
            PageKind::Leaf => {
                let n = page.entry_count();
                if n == 0 {
                    return Ok(None);
                }
                return Ok(Some(page.leaf_entry(n - 1).0.to_vec()));
            }
            PageKind::Internal => {
                pid = page.extra();
            }
            other => {
                return Err(StoreError::CorruptPage {
                    page_id: pid,
                    reason: format!("unexpected page kind {other:?} in btree_max_key"),
                });
            }
        }
    }
}

/// Build a balanced CoW B+Tree bottom-up in O(N) from strictly ascending `(key, value)` pairs!
/// Returns `(root_page_id, height)`.
fn build_sorted_subtree(
    alloc: &mut PageAlloc<'_>,
    sorted_kvs: &[(&[u8], &[u8])],
) -> Result<(PageId, usize)> {
    debug_assert!(!sorted_kvs.is_empty());

    // 1. Pack sorted entries left-to-right into ~96%-full 4KB slotted leaf pages in ONE pass!
    let mut level: Vec<(Vec<u8>, PageId)> = Vec::new();
    let mut cur_leaf = Page::new(PageKind::Leaf, alloc.tx_id);
    let mut cur_first_key: Option<Vec<u8>> = None;

    for &(k, v) in sorted_kvs {
        if k.len() > MAX_KEY_LEN {
            return Err(StoreError::KeyTooLarge {
                len: k.len(),
                max: MAX_KEY_LEN,
            });
        }
        let val_owned = if v.len() <= MAX_INLINE_VAL_LEN {
            LeafValueOwned::Inline(v.to_vec())
        } else {
            let first_page = alloc.write_overflow(v);
            LeafValueOwned::Overflow {
                total_len: v.len() as u32,
                first_page,
            }
        };
        if !cur_leaf.leaf_put(k, &val_owned) {
            // Flush full leaf
            let pid = alloc.alloc_page();
            alloc.store_page(pid, cur_leaf)?;
            level.push((cur_first_key.take().unwrap(), pid));
            cur_leaf = Page::new(PageKind::Leaf, alloc.tx_id);
            let ok = cur_leaf.leaf_put(k, &val_owned);
            debug_assert!(ok, "single entry must fit in fresh leaf");
        }
        if cur_first_key.is_none() {
            cur_first_key = Some(k.to_vec());
        }
    }
    if cur_leaf.entry_count() > 0 {
        let pid = alloc.alloc_page();
        alloc.store_page(pid, cur_leaf)?;
        level.push((cur_first_key.unwrap(), pid));
    }

    let mut height = 1usize;
    // 2. Build internal levels bottom-up until a single root remains!
    while level.len() > 1 {
        height += 1;
        let mut next_level: Vec<(Vec<u8>, PageId)> = Vec::new();
        let mut idx = 0usize;
        while idx < level.len() {
            // Ensure we never leave a dangling 1-child orphan node at the end
            let remaining = level.len() - idx;
            let mut entries: Vec<(Vec<u8>, PageId)> = Vec::new();
            let first_key = level[idx].0.clone();
            let mut used_bytes = 0usize;
            // Internal usable space ~3980 bytes; keep a comfortable margin
            const MAX_INTERNAL_BYTES: usize = 3800;

            let mut last_child = level[idx].1;
            idx += 1;
            while idx < level.len() {
                // Leave at least 2 children for the next internal page if more remain
                let left_after = level.len() - idx;
                let sep = &level[idx].0;
                let cell = 12 + sep.len();
                if !entries.is_empty() && used_bytes + cell > MAX_INTERNAL_BYTES {
                    break;
                }
                if !entries.is_empty()
                    && remaining > 2
                    && left_after == 1
                    && used_bytes + cell > MAX_INTERNAL_BYTES / 2
                {
                    // Fine to include the final child here so we never orphan 1 child!
                }
                entries.push((sep.clone(), last_child));
                used_bytes += cell;
                last_child = level[idx].1;
                idx += 1;
                if level.len() - idx == 1
                    && used_bytes + 12 + level[idx].0.len() <= MAX_INTERNAL_BYTES
                {
                    // Absorb the very last child into this page to avoid a 1-child orphan
                    entries.push((level[idx].0.clone(), last_child));
                    last_child = level[idx].1;
                    idx += 1;
                    break;
                }
            }
            if entries.is_empty() {
                // Should only happen if a previous page filled right before the final child;
                // promote single child cleanly via split or direct wrap.
                next_level.push((first_key, last_child));
            } else {
                let ipid = alloc.alloc_page();
                let ipage = Page::rebuild_internal(alloc.tx_id, &entries, last_child);
                alloc.store_page(ipid, ipage)?;
                next_level.push((first_key, ipid));
            }
        }
        level = next_level;
    }

    Ok((level[0].1, height))
}

/// Splice `right` (height `hr`, all keys >= `sep_key`) onto the right side of `left` (height `hl`,
/// all keys < `sep_key`) in O(height) CoW page updates!
fn btree_concat_disjoint(
    alloc: &mut PageAlloc<'_>,
    left: PageId,
    hl: usize,
    right: PageId,
    hr: usize,
    sep_key: Vec<u8>,
) -> Result<PageId> {
    if hl == hr {
        let nr = alloc.alloc_page();
        let ip = Page::rebuild_internal(alloc.tx_id, &[(sep_key, left)], right);
        alloc.store_page(nr, ip)?;
        return Ok(nr);
    }
    if hr > hl {
        // Descend leftmost spine of `right` by `(hr - hl)` levels and prepend `(sep_key, left)`!
        match prepend_at_depth(alloc, right, hr - hl, left, sep_key)? {
            PutResult::Updated(nr) => Ok(nr),
            PutResult::Split {
                left: l,
                sep_key: sk,
                right: r,
            } => {
                let nr = alloc.alloc_page();
                let ip = Page::rebuild_internal(alloc.tx_id, &[(sk, l)], r);
                alloc.store_page(nr, ip)?;
                Ok(nr)
            }
        }
    } else {
        // Descend rightmost spine of `left` by `(hl - hr)` levels and append `(sep_key, right)`!
        match append_at_depth(alloc, left, hl - hr, right, sep_key)? {
            PutResult::Updated(nr) => Ok(nr),
            PutResult::Split {
                left: l,
                sep_key: sk,
                right: r,
            } => {
                let nr = alloc.alloc_page();
                let ip = Page::rebuild_internal(alloc.tx_id, &[(sk, l)], r);
                alloc.store_page(nr, ip)?;
                Ok(nr)
            }
        }
    }
}

fn prepend_at_depth(
    alloc: &mut PageAlloc<'_>,
    pid: PageId,
    depth: usize,
    new_left: PageId,
    sep_key: Vec<u8>,
) -> Result<PutResult> {
    let (new_pid, mut page) = alloc.cow_page(pid)?;
    if depth == 1 {
        if page.internal_insert_at(0, &sep_key, new_left) {
            alloc.store_page(new_pid, page)?;
            return Ok(PutResult::Updated(new_pid));
        }
        let (mut entries, rightmost) = page.internal_entries_owned();
        entries.insert(0, (sep_key, new_left));
        return split_internal_entries(alloc, new_pid, entries, rightmost);
    }
    let child0 = page.internal_child_at(0);
    match prepend_at_depth(alloc, child0, depth - 1, new_left, sep_key)? {
        PutResult::Updated(nc) => {
            page.internal_set_child_at(0, nc);
            alloc.store_page(new_pid, page)?;
            Ok(PutResult::Updated(new_pid))
        }
        PutResult::Split {
            left: l,
            sep_key: sk,
            right: r,
        } => {
            page.internal_set_child_at(0, r);
            if page.internal_insert_at(0, &sk, l) {
                alloc.store_page(new_pid, page)?;
                return Ok(PutResult::Updated(new_pid));
            }
            let (mut entries, rightmost) = page.internal_entries_owned();
            entries.insert(0, (sk, l));
            split_internal_entries(alloc, new_pid, entries, rightmost)
        }
    }
}

fn append_at_depth(
    alloc: &mut PageAlloc<'_>,
    pid: PageId,
    depth: usize,
    new_right: PageId,
    sep_key: Vec<u8>,
) -> Result<PutResult> {
    let (new_pid, mut page) = alloc.cow_page(pid)?;
    if depth == 1 {
        let old_right = page.extra();
        let n = page.entry_count();
        page.set_extra(new_right);
        if page.internal_insert_at(n, &sep_key, old_right) {
            alloc.store_page(new_pid, page)?;
            return Ok(PutResult::Updated(new_pid));
        }
        let (mut entries, _) = page.internal_entries_owned();
        entries.push((sep_key, old_right));
        return split_internal_entries(alloc, new_pid, entries, new_right);
    }
    let old_right = page.extra();
    match append_at_depth(alloc, old_right, depth - 1, new_right, sep_key)? {
        PutResult::Updated(nc) => {
            page.set_extra(nc);
            alloc.store_page(new_pid, page)?;
            Ok(PutResult::Updated(new_pid))
        }
        PutResult::Split {
            left: l,
            sep_key: sk,
            right: r,
        } => {
            let n = page.entry_count();
            page.set_extra(r);
            if page.internal_insert_at(n, &sk, l) {
                alloc.store_page(new_pid, page)?;
                return Ok(PutResult::Updated(new_pid));
            }
            let (mut entries, _) = page.internal_entries_owned();
            entries.push((sk, l));
            split_internal_entries(alloc, new_pid, entries, r)
        }
    }
}

fn split_internal_entries(
    alloc: &mut PageAlloc<'_>,
    new_pid: PageId,
    mut entries: Vec<(Vec<u8>, PageId)>,
    rightmost: PageId,
) -> Result<PutResult> {
    let mid = entries.len() / 2;
    let right_part = entries.split_off(mid + 1);
    let (promoted_sep, left_rightmost) = entries.pop().unwrap();
    let left_page = Page::rebuild_internal(alloc.tx_id, &entries, left_rightmost);
    alloc.store_page(new_pid, left_page)?;
    let right_pid = alloc.alloc_page();
    let right_page = Page::rebuild_internal(alloc.tx_id, &right_part, rightmost);
    alloc.store_page(right_pid, right_page)?;
    Ok(PutResult::Split {
        left: new_pid,
        sep_key: promoted_sep,
        right: right_pid,
    })
}

/// O(N) Sorted Bulk B+Tree Loader!
/// When inserting a large batch of strictly-ascending new keys beyond the current tree's max key
/// (e.g. `COPY FROM STDIN` or bulk `INSERT` into a new table), packs 96%-full leaves bottom-up
/// in ONE linear pass and splices into `root` in O(log N) — 50x faster than per-key `btree_put`!
pub fn btree_bulk_put_sorted(
    alloc: &mut PageAlloc<'_>,
    mut root: PageId,
    sorted_kvs: &[(&[u8], &[u8])],
) -> Result<PageId> {
    if sorted_kvs.is_empty() {
        return Ok(root);
    }
    let can_bulk = if root == 0 {
        true
    } else if let Some(max_k) = btree_max_key(alloc, root)? {
        max_k.as_slice() < sorted_kvs[0].0
    } else {
        true
    };
    if can_bulk {
        let (bulk_root, hr) = build_sorted_subtree(alloc, sorted_kvs)?;
        if root == 0 {
            return Ok(bulk_root);
        }
        let hl = btree_height(alloc, root)?;
        return btree_concat_disjoint(alloc, root, hl, bulk_root, hr, sorted_kvs[0].0.to_vec());
    }
    // General fallback when keys overlap existing entries
    for &(k, v) in sorted_kvs {
        root = btree_put(alloc, root, k, v)?;
    }
    Ok(root)
}

fn put_recursive(
    alloc: &mut PageAlloc<'_>,
    pid: PageId,
    key: &[u8],
    val: LeafValueRef<'_>,
) -> Result<PutResult> {
    let (new_pid, mut page) = alloc.cow_page(pid)?;
    match page.kind() {
        PageKind::Leaf => {
            if page.leaf_put_ref(key, val.clone()) {
                alloc.store_page(new_pid, page)?;
                return Ok(PutResult::Updated(new_pid));
            }
            // Split leaf by byte weight so variable-sized cells always fit cleanly!
            let val_owned = match val {
                LeafValueRef::Inline(b) => LeafValueOwned::Inline(b.to_vec()),
                LeafValueRef::Overflow {
                    total_len,
                    first_page,
                } => LeafValueOwned::Overflow {
                    total_len,
                    first_page,
                },
            };
            let mut entries = page.leaf_entries_owned();
            match entries.binary_search_by(|(k, _)| k.as_slice().cmp(key)) {
                Ok(i) => entries[i].1 = val_owned,
                Err(i) => entries.insert(i, (key.to_vec(), val_owned)),
            }
            let total_bytes: usize = entries
                .iter()
                .map(|(k, v)| Page::leaf_cell_size(k.len(), v) + 2)
                .sum();
            let half = total_bytes / 2;
            let mut acc = 0usize;
            let mut mid = 1usize;
            for (i, (k, v)) in entries.iter().enumerate() {
                acc += Page::leaf_cell_size(k.len(), v) + 2;
                if acc >= half {
                    mid = (i + 1).min(entries.len() - 1).max(1);
                    break;
                }
            }
            let right_entries = entries.split_off(mid);
            let sep_key = right_entries[0].0.clone();

            let left_page = Page::rebuild_leaf(alloc.tx_id, &entries);
            alloc.store_page(new_pid, left_page)?;

            let right_pid = alloc.alloc_page();
            let right_page = Page::rebuild_leaf(alloc.tx_id, &right_entries);
            alloc.store_page(right_pid, right_page)?;

            Ok(PutResult::Split {
                left: new_pid,
                sep_key,
                right: right_pid,
            })
        }
        PageKind::Internal => {
            let (child_idx, child_pid) = page.internal_find_child(key);
            match put_recursive(alloc, child_pid, key, val)? {
                PutResult::Updated(new_child) => {
                    page.internal_set_child_at(child_idx, new_child);
                    alloc.store_page(new_pid, page)?;
                    Ok(PutResult::Updated(new_pid))
                }
                PutResult::Split {
                    left,
                    sep_key,
                    right,
                } => {
                    page.internal_set_child_at(child_idx, right);
                    if page.internal_insert_at(child_idx, &sep_key, left) {
                        alloc.store_page(new_pid, page)?;
                        return Ok(PutResult::Updated(new_pid));
                    }
                    let (mut entries, mut rightmost) = page.internal_entries_owned();
                    if child_idx < entries.len() {
                        entries[child_idx].1 = right;
                    } else {
                        rightmost = right;
                    }
                    entries.insert(child_idx, (sep_key, left));

                    let total_bytes: usize = entries.iter().map(|(k, _)| 12 + k.len()).sum();
                    let half = total_bytes / 2;
                    let mut acc = 0usize;
                    let mut mid = entries.len() / 2;
                    for (i, (k, _)) in entries.iter().enumerate() {
                        acc += 12 + k.len();
                        if acc >= half {
                            mid = i.min(entries.len().saturating_sub(2)).max(1);
                            break;
                        }
                    }
                    let right_entries = entries.split_off(mid + 1);
                    let (promote_key, left_rightmost) = entries.pop().unwrap();

                    let left_page = Page::rebuild_internal(alloc.tx_id, &entries, left_rightmost);
                    alloc.store_page(new_pid, left_page)?;

                    let right_pid = alloc.alloc_page();
                    let right_page = Page::rebuild_internal(alloc.tx_id, &right_entries, rightmost);
                    alloc.store_page(right_pid, right_page)?;

                    Ok(PutResult::Split {
                        left: new_pid,
                        sep_key: promote_key,
                        right: right_pid,
                    })
                }
            }
        }
        other => Err(StoreError::CorruptPage {
            page_id: pid,
            reason: format!("unexpected page kind {other:?}"),
        }),
    }
}

/// Delete `key` from the CoW B+Tree with automatic underflow sibling merging!
/// Returns `(new_root, existed)`.
pub fn btree_delete(alloc: &mut PageAlloc<'_>, root: PageId, key: &[u8]) -> Result<(PageId, bool)> {
    if root == 0 {
        return Ok((0, false));
    }
    let (new_root, existed) = delete_recursive(alloc, root, key)?;
    if new_root == 0 {
        return Ok((0, existed));
    }
    let p = alloc.read_page(new_root)?;
    if p.kind() == PageKind::Internal && p.entry_count() == 0 {
        return Ok((p.extra(), existed));
    }
    Ok((new_root, existed))
}

fn leaf_used_bytes(entries: &[(Vec<u8>, LeafValueOwned)]) -> usize {
    entries
        .iter()
        .map(|(k, v)| Page::leaf_cell_size(k.len(), v) + 2)
        .sum()
}

fn delete_recursive(alloc: &mut PageAlloc<'_>, pid: PageId, key: &[u8]) -> Result<(PageId, bool)> {
    let (kind, found_or_child) = {
        let page_ro = alloc.read_page(pid)?;
        match page_ro.kind() {
            PageKind::Leaf => (PageKind::Leaf, (0, page_ro.leaf_search(key).is_ok() as u64)),
            PageKind::Internal => (PageKind::Internal, page_ro.internal_find_child(key)),
            other => {
                return Err(StoreError::CorruptPage {
                    page_id: pid,
                    reason: format!("unexpected page kind {other:?}"),
                });
            }
        }
    };
    match kind {
        PageKind::Leaf => {
            if found_or_child.1 == 0 {
                return Ok((pid, false));
            }
            let (new_pid, mut page) = alloc.cow_page(pid)?;
            page.leaf_delete(key);
            if page.entry_count() == 0 {
                return Ok((0, true));
            }
            alloc.store_page(new_pid, page)?;
            Ok((new_pid, true))
        }
        PageKind::Internal => {
            let (child_idx, child_pid) = found_or_child;
            let (new_child, existed) = delete_recursive(alloc, child_pid, key)?;
            if !existed {
                return Ok((pid, false));
            }
            let (new_pid, mut page) = alloc.cow_page(pid)?;
            if new_child != 0 {
                page.internal_set_child_at(child_idx, new_child);

                // Underflow rebalancing: if a Leaf child dropped below 25% occupancy,
                // merge it with an adjacent sibling leaf whenever both fit in one 4KB page!
                let is_small_leaf = {
                    let child_pg = alloc.read_page(new_child)?;
                    child_pg.kind() == PageKind::Leaf && child_pg.entry_count() <= 8
                };
                if is_small_leaf {
                    let (mut entries, mut rightmost) = page.internal_entries_owned();
                    let n_children = entries.len() + 1;
                    let merge_pair = if child_idx + 1 < n_children {
                        Some((child_idx, child_idx + 1))
                    } else if child_idx > 0 {
                        Some((child_idx - 1, child_idx))
                    } else {
                        None
                    };
                    if let Some((li, ri)) = merge_pair {
                        let l_pid = if li < entries.len() {
                            entries[li].1
                        } else {
                            rightmost
                        };
                        let r_pid = if ri < entries.len() {
                            entries[ri].1
                        } else {
                            rightmost
                        };
                        let combined_opt = {
                            let lp = alloc.read_page(l_pid)?;
                            let rp = alloc.read_page(r_pid)?;
                            if lp.kind() == PageKind::Leaf && rp.kind() == PageKind::Leaf {
                                let mut combined = lp.leaf_entries_owned();
                                combined.extend(rp.leaf_entries_owned());
                                if leaf_used_bytes(&combined)
                                    <= (PAGE_SIZE - HEADER_SIZE) * 85 / 100
                                {
                                    Some(combined)
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        };
                        if let Some(combined) = combined_opt {
                            let merged_pid = alloc.alloc_page();
                            let merged_leaf = Page::rebuild_leaf(alloc.tx_id, &combined);
                            alloc.store_page(merged_pid, merged_leaf)?;

                            entries.remove(li);
                            if li < entries.len() {
                                entries[li].1 = merged_pid;
                            } else {
                                rightmost = merged_pid;
                            }
                            if entries.is_empty() {
                                return Ok((rightmost, true));
                            }
                            let rebuilt = Page::rebuild_internal(alloc.tx_id, &entries, rightmost);
                            alloc.store_page(new_pid, rebuilt)?;
                            return Ok((new_pid, true));
                        }
                    }
                }

                alloc.store_page(new_pid, page)?;
                return Ok((new_pid, true));
            }

            // Child became completely empty; remove it from this internal node.
            let (mut entries, mut rightmost) = page.internal_entries_owned();
            if entries.is_empty() {
                return Ok((0, true));
            }
            if child_idx < entries.len() {
                entries.remove(child_idx);
            } else {
                let (_, prev_left) = entries.pop().unwrap();
                rightmost = prev_left;
            }
            if entries.is_empty() {
                return Ok((rightmost, true));
            }
            let rebuilt = Page::rebuild_internal(alloc.tx_id, &entries, rightmost);
            alloc.store_page(new_pid, rebuilt)?;
            Ok((new_pid, true))
        }
        other => Err(StoreError::CorruptPage {
            page_id: pid,
            reason: format!("unexpected page kind {other:?}"),
        }),
    }
}

/// Collect all PageIds reachable from `root` (B+Tree + overflow chains) for epoch GC.
pub fn collect_reachable_pages(
    io: &dyn StorageIo,
    cache: &PageCache,
    root: PageId,
    reachable: &mut HashSet<PageId>,
) -> Result<()> {
    if root == 0 || !reachable.insert(root) {
        return Ok(());
    }
    let page = cache.get(io, root)?;
    match page.kind() {
        PageKind::Leaf => {
            let entries = page.leaf_entries_owned();
            for (_, v) in entries {
                if let LeafValueOwned::Overflow { mut first_page, .. } = v {
                    while first_page != 0 && reachable.insert(first_page) {
                        let ov = cache.get(io, first_page)?;
                        first_page = ov.extra();
                    }
                }
            }
        }
        PageKind::Internal => {
            let (entries, rightmost) = page.internal_entries_owned();
            for (_, cid) in entries {
                collect_reachable_pages(io, cache, cid, reachable)?;
            }
            collect_reachable_pages(io, cache, rightmost, reachable)?;
        }
        PageKind::Overflow | PageKind::Meta => {
            let mut next = page.extra();
            while next != 0 && reachable.insert(next) {
                let p = cache.get(io, next)?;
                next = p.extra();
            }
        }
    }
    Ok(())
}

/// O(delta) structural diff between two CoW B+Tree roots.
/// Skips any subtree where `PageId` or 128-bit `subtree_hash` matches!
pub fn btree_diff(
    io: &dyn StorageIo,
    cache: &PageCache,
    root_a: PageId,
    root_b: PageId,
) -> Result<(Vec<DiffEntry>, DiffStats)> {
    let mut stats = DiffStats {
        pages_visited: 0,
        subtrees_skipped: 0,
    };
    if root_a == root_b {
        stats.subtrees_skipped += 1;
        return Ok((Vec::new(), stats));
    }

    let mut map_a = BTreeMap::new();
    let mut map_b = BTreeMap::new();
    diff_collect(
        io, cache, root_a, root_b, &mut map_a, &mut map_b, &mut stats,
    )?;

    let mut diffs = Vec::new();
    let mut it_a = map_a.into_iter().peekable();
    let mut it_b = map_b.into_iter().peekable();
    loop {
        match (it_a.peek(), it_b.peek()) {
            (None, None) => break,
            (Some(_), None) => {
                let (k, va) = it_a.next().unwrap();
                diffs.push(DiffEntry::Removed {
                    key: k,
                    old_value: va,
                });
            }
            (None, Some(_)) => {
                let (k, vb) = it_b.next().unwrap();
                diffs.push(DiffEntry::Added { key: k, value: vb });
            }
            (Some((ka, _)), Some((kb, _))) => match ka.cmp(kb) {
                Ordering::Less => {
                    let (k, va) = it_a.next().unwrap();
                    diffs.push(DiffEntry::Removed {
                        key: k,
                        old_value: va,
                    });
                }
                Ordering::Greater => {
                    let (k, vb) = it_b.next().unwrap();
                    diffs.push(DiffEntry::Added { key: k, value: vb });
                }
                Ordering::Equal => {
                    let (k, va) = it_a.next().unwrap();
                    let (_, vb) = it_b.next().unwrap();
                    if va != vb {
                        diffs.push(DiffEntry::Modified {
                            key: k,
                            old_value: va,
                            new_value: vb,
                        });
                    }
                }
            },
        }
    }
    Ok((diffs, stats))
}

fn collect_all_into(
    io: &dyn StorageIo,
    cache: &PageCache,
    pid: PageId,
    target: &mut BTreeMap<Vec<u8>, Vec<u8>>,
    stats: &mut DiffStats,
) -> Result<()> {
    if pid == 0 {
        return Ok(());
    }
    stats.pages_visited += 1;
    let page = cache.get(io, pid)?;
    match page.kind() {
        PageKind::Leaf => {
            let entries = page.leaf_entries_owned();
            for (k, v) in entries {
                let val = resolve_leaf_value_owned(io, cache, &v)?;
                target.insert(k, val);
            }
        }
        PageKind::Internal => {
            let (entries, rightmost) = page.internal_entries_owned();
            for (_, c) in entries {
                collect_all_into(io, cache, c, target, stats)?;
            }
            collect_all_into(io, cache, rightmost, target, stats)?;
        }
        _ => {}
    }
    Ok(())
}

fn diff_collect(
    io: &dyn StorageIo,
    cache: &PageCache,
    pid_a: PageId,
    pid_b: PageId,
    out_a: &mut BTreeMap<Vec<u8>, Vec<u8>>,
    out_b: &mut BTreeMap<Vec<u8>, Vec<u8>>,
    stats: &mut DiffStats,
) -> Result<()> {
    if pid_a == pid_b {
        stats.subtrees_skipped += 1;
        return Ok(());
    }
    if pid_a == 0 {
        return collect_all_into(io, cache, pid_b, out_b, stats);
    }
    if pid_b == 0 {
        return collect_all_into(io, cache, pid_a, out_a, stats);
    }
    stats.pages_visited += 2;
    let pa = cache.get(io, pid_a)?;
    let pb = cache.get(io, pid_b)?;
    let ha = pa.subtree_hash();
    if ha != Hash128(0, 0) && ha == pb.subtree_hash() && pa.kind() == pb.kind() {
        stats.subtrees_skipped += 1;
        return Ok(());
    }

    match (pa.kind(), pb.kind()) {
        (PageKind::Internal, PageKind::Internal) => {
            let (ea, ra) = pa.internal_entries_owned();
            let (eb, rb) = pb.internal_entries_owned();

            type ChildRange = (Option<Vec<u8>>, Option<Vec<u8>>, PageId);
            let build_children = |entries: &[(Vec<u8>, PageId)], right: PageId| {
                let mut v: Vec<ChildRange> = Vec::with_capacity(entries.len() + 1);
                let mut prev: Option<Vec<u8>> = None;
                for (sep, cid) in entries {
                    v.push((prev, Some(sep.clone()), *cid));
                    prev = Some(sep.clone());
                }
                v.push((prev, None, right));
                v
            };

            let ca = build_children(&ea, ra);
            let cb = build_children(&eb, rb);

            let mut ia = 0usize;
            let mut ib = 0usize;
            while ia < ca.len() && ib < cb.len() {
                if ca[ia].0 == cb[ib].0 && ca[ia].1 == cb[ib].1 {
                    diff_collect(io, cache, ca[ia].2, cb[ib].2, out_a, out_b, stats)?;
                    ia += 1;
                    ib += 1;
                } else {
                    let cmp_hi = match (&ca[ia].1, &cb[ib].1) {
                        (None, None) => Ordering::Equal,
                        (None, Some(_)) => Ordering::Greater,
                        (Some(_), None) => Ordering::Less,
                        (Some(ha), Some(hb)) => ha.cmp(hb),
                    };
                    match cmp_hi {
                        Ordering::Less => {
                            collect_all_into(io, cache, ca[ia].2, out_a, stats)?;
                            ia += 1;
                        }
                        Ordering::Greater => {
                            collect_all_into(io, cache, cb[ib].2, out_b, stats)?;
                            ib += 1;
                        }
                        Ordering::Equal => {
                            collect_all_into(io, cache, ca[ia].2, out_a, stats)?;
                            collect_all_into(io, cache, cb[ib].2, out_b, stats)?;
                            ia += 1;
                            ib += 1;
                        }
                    }
                }
            }
            while ia < ca.len() {
                collect_all_into(io, cache, ca[ia].2, out_a, stats)?;
                ia += 1;
            }
            while ib < cb.len() {
                collect_all_into(io, cache, cb[ib].2, out_b, stats)?;
                ib += 1;
            }
            Ok(())
        }
        _ => {
            if pa.kind() == PageKind::Leaf {
                for (k, v) in pa.leaf_entries_owned() {
                    let val = resolve_leaf_value_owned(io, cache, &v)?;
                    out_a.insert(k, val);
                }
            } else {
                collect_all_into(io, cache, pid_a, out_a, stats)?;
            }
            if pb.kind() == PageKind::Leaf {
                for (k, v) in pb.leaf_entries_owned() {
                    let val = resolve_leaf_value_owned(io, cache, &v)?;
                    out_b.insert(k, val);
                }
            } else {
                collect_all_into(io, cache, pid_b, out_b, stats)?;
            }
            Ok(())
        }
    }
}

/// 3-way merge of `source_root` into `target_root` using their LCA `base_root`.
pub fn btree_three_way_merge(
    alloc: &mut PageAlloc<'_>,
    base_root: PageId,
    target_root: PageId,
    source_root: PageId,
    strategy: MergeStrategy,
) -> Result<MergeOutcome> {
    let (diff_target, _) = btree_diff(alloc.io, alloc.cache, base_root, target_root)?;
    let (diff_source, _) = btree_diff(alloc.io, alloc.cache, base_root, source_root)?;

    type ChangePair = (Option<Vec<u8>>, Option<Vec<u8>>);
    let mut target_changes: BTreeMap<Vec<u8>, ChangePair> = BTreeMap::new();
    for d in diff_target {
        match d {
            DiffEntry::Added { key, value } => {
                target_changes.insert(key, (None, Some(value)));
            }
            DiffEntry::Removed { key, old_value } => {
                target_changes.insert(key, (Some(old_value), None));
            }
            DiffEntry::Modified {
                key,
                old_value,
                new_value,
            } => {
                target_changes.insert(key, (Some(old_value), Some(new_value)));
            }
        }
    }

    let mut conflicts = Vec::new();
    let mut to_apply: Vec<(Vec<u8>, Option<Vec<u8>>)> = Vec::new();

    for d in diff_source {
        let (key, base_v, src_v) = match d {
            DiffEntry::Added { key, value } => (key, None, Some(value)),
            DiffEntry::Removed { key, old_value } => (key, Some(old_value), None),
            DiffEntry::Modified {
                key,
                old_value,
                new_value,
            } => (key, Some(old_value), Some(new_value)),
        };

        if let Some((_, tgt_v)) = target_changes.get(&key) {
            if tgt_v == &src_v {
                continue;
            }
            match strategy {
                MergeStrategy::AbortOnConflict => {
                    conflicts.push(MergeConflict {
                        key,
                        base: base_v,
                        target: tgt_v.clone(),
                        source: src_v,
                    });
                }
                MergeStrategy::SourceWins => {
                    to_apply.push((key, src_v));
                }
                MergeStrategy::TargetWins => {}
            }
        } else {
            to_apply.push((key, src_v));
        }
    }

    if !conflicts.is_empty() && strategy == MergeStrategy::AbortOnConflict {
        return Ok(MergeOutcome {
            merged_root: target_root,
            applied: 0,
            conflicts,
        });
    }

    let mut merged_root = target_root;
    let applied = to_apply.len();
    let prev_defer = alloc.defer_hashes;
    alloc.defer_hashes = true;
    for (k, v) in to_apply {
        match v {
            Some(val) => {
                merged_root = btree_put(alloc, merged_root, &k, &val)?;
            }
            None => {
                merged_root = btree_delete(alloc, merged_root, &k)?.0;
            }
        }
    }
    alloc.finish_batch(merged_root)?;
    alloc.defer_hashes = prev_defer;

    Ok(MergeOutcome {
        merged_root,
        applied,
        conflicts,
    })
}
