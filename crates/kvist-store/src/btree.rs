use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::convert::Infallible;
use std::ops::Deref;
use std::sync::Arc;

use crate::cache::{FxBuildHasher, FxHashMap, FxHashSet, PageCache};
use crate::dag::MergeStrategy;
use crate::error::{Result, StoreError};
use crate::io::StorageIo;
use crate::page::{
    HEADER_SIZE, Hash128, Hasher128, LeafValueOwned, LeafValueRef, MAX_INLINE_VAL_LEN, MAX_KEY_LEN,
    PAGE_SIZE, Page, PageId, PageKind, mix64,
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

/// How deep functions recurse into a tree. A tree has less than ten levels, but older versions could
/// add hundreds: see [`merge_small_child`]. Threads have enough stack for this many. Reading works
/// for higher trees too, and writers call [`btree_flatten_if_high`].
const MAX_HEIGHT: usize = 400;

/// Following a damaged tree can lead in circles. No tree has this many levels.
const MAX_DEPTH: usize = 1 << 16;

fn check_height(pid: PageId, height: usize) -> Result<()> {
    check_below(pid, height, MAX_HEIGHT)
}

fn check_depth(pid: PageId, depth: usize) -> Result<()> {
    check_below(pid, depth, MAX_DEPTH)
}

fn check_below(pid: PageId, height: usize, max: usize) -> Result<()> {
    if height < max {
        Ok(())
    } else {
        Err(corrupt(pid, "the tree is too high"))
    }
}

/// Makes sure that each leaf only has keys after those of the leaf before. Otherwise a damaged tree
/// could return rows twice, or the same few pages over and over.
#[derive(Default)]
struct LeafOrder(Option<Vec<u8>>);

impl LeafOrder {
    fn check(&mut self, pid: PageId, leaf: &Page) -> Result<()> {
        let n = leaf.entry_count();
        if n == 0 {
            return Err(corrupt(pid, "empty leaf"));
        }
        if self
            .0
            .as_deref()
            .is_some_and(|last| last >= leaf.leaf_key(0))
        {
            return Err(corrupt(pid, "keys out of order"));
        }
        let last = self.0.get_or_insert_default();
        last.clear();
        last.extend_from_slice(leaf.leaf_key(n - 1));
        Ok(())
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
    /// Whether values may need [`Self::release_overflow`].
    wrote_overflow: bool,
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
            wrote_overflow: false,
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

    /// Make a page reusable that this transaction allocated and does not need after all. Does
    /// nothing for pages of earlier commits: others still read them, until GC frees them.
    fn release(&mut self, pid: PageId) -> bool {
        let owned = self.owned_in_tx.remove(&pid);
        if owned {
            if self.staged.remove(&pid).is_none() {
                self.cache.remove(pid);
            }
            self.free_pages.push(pid);
        }
        owned
    }

    /// Call this before the value at `idx` of `leaf` goes away.
    fn release_overflow(&mut self, leaf: &Page, idx: usize) -> Result<()> {
        if self.wrote_overflow
            && let LeafValueRef::Overflow { mut first_page, .. } = leaf.leaf_entry(idx).1
        {
            while self.owned_in_tx.contains(&first_page) {
                let next = self.cache.get(self.io, first_page)?.extra();
                self.release(first_page);
                first_page = next;
            }
        }
        Ok(())
    }

    /// Give back everything after a failure. Nothing may refer to pages of this transaction.
    pub fn rollback(&mut self) {
        for pid in std::mem::take(&mut self.owned_in_tx) {
            self.cache.remove(pid);
            self.free_pages.push(pid);
        }
        self.staged.clear();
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
            self.rehash_staged_recursive(root, 0)?;
        }
        for (pid, page) in self.staged.drain() {
            self.cache.put_dirty(pid, page);
        }
        Ok(())
    }

    fn rehash_staged_recursive(&mut self, pid: PageId, height: usize) -> Result<Hash128> {
        check_height(pid, height)?;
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
                    let ch = self.rehash_staged_recursive(*child, height + 1)?;
                    if ch == Hash128(0, 0) {
                        any_unhashed = true;
                    }
                    h.update_u64(ch.0);
                    h.update_u64(ch.1);
                }
                let rh = self.rehash_staged_recursive(right, height + 1)?;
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
        self.wrote_overflow = true;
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

fn corrupt(page_id: PageId, reason: impl Into<String>) -> StoreError {
    StoreError::CorruptPage {
        page_id,
        reason: reason.into(),
    }
}

/// The pages of a large value. A chain that does not have exactly as many bytes as expected is an
/// error, and never a value that is cut off.
struct PageChain<'a> {
    io: &'a dyn StorageIo,
    cache: &'a PageCache,
    kind: PageKind,
    first: PageId,
    next: PageId,
    /// Bytes in the pages from `next` on.
    left: usize,
    // Brent's algorithm: `seen` moves on at each power of two, so that a cycle leads back to it.
    seen: PageId,
    count: usize,
}

impl<'a> PageChain<'a> {
    fn new(
        io: &'a dyn StorageIo,
        cache: &'a PageCache,
        first: PageId,
        total_len: usize,
        kind: PageKind,
    ) -> Self {
        Self {
            io,
            cache,
            kind,
            first,
            next: first,
            left: total_len,
            seen: 0,
            count: 0,
        }
    }

    fn next_page(&mut self) -> Result<Arc<Page>> {
        let pid = self.next;
        if pid == 0 || pid == self.seen {
            return Err(corrupt(self.first, "the chain of pages is broken"));
        }
        self.count += 1;
        if self.count.is_power_of_two() {
            self.seen = pid;
        }
        let page = self.cache.get(self.io, pid)?;
        let len = self.left.min(Page::OVERFLOW_CAPACITY);
        let is_last = len == self.left;
        if page.kind() != self.kind || page.payload_len() != len || (page.extra() == 0) != is_last {
            return Err(corrupt(pid, "does not belong into this chain of pages"));
        }
        self.left -= len;
        self.next = page.extra();
        Ok(page)
    }
}

/// Read the `total_len` bytes stored in the pages from `first` on.
fn read_chain(
    io: &dyn StorageIo,
    cache: &PageCache,
    first: PageId,
    total_len: usize,
    kind: PageKind,
) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(total_len.min(1 << 20));
    let mut chain = PageChain::new(io, cache, first, total_len, kind);
    while chain.left > 0 {
        out.extend_from_slice(chain.next_page()?.payload_slice());
    }
    Ok(out)
}

pub fn read_overflow(
    io: &dyn StorageIo,
    cache: &PageCache,
    pid: PageId,
    total_len: usize,
) -> Result<Vec<u8>> {
    read_chain(io, cache, pid, total_len, PageKind::Overflow)
}

/// Reads a stored value from front to back. The pages of a large value are only read when it gets
/// to them.
pub struct ValueReader<'a> {
    value: LeafValueRef<'a>,
    /// The value itself if it is stored in the leaf.
    inline: &'a [u8],
    chain: PageChain<'a>,
    page: Option<Arc<Page>>,
    /// Position in `page`, or in `inline` if there is no page.
    pos: usize,
    left: usize,
}

/// Builds a shorter version of a stored value for a reader that needs only a part of it. `None`
/// reads the whole value instead.
pub type Shorten<'a> = dyn Fn(&mut ValueReader<'_>) -> Result<Option<Vec<u8>>> + Sync + 'a;

impl<'a> ValueReader<'a> {
    fn new(io: &'a dyn StorageIo, cache: &'a PageCache, value: &LeafValueRef<'a>) -> Self {
        let (inline, first_page, chain_len) = match *value {
            LeafValueRef::Inline(b) => (b, 0, 0),
            LeafValueRef::Overflow {
                total_len,
                first_page,
            } => (&[][..], first_page, total_len as usize),
        };
        Self {
            value: value.clone(),
            inline,
            chain: PageChain::new(io, cache, first_page, chain_len, PageKind::Overflow),
            page: None,
            pos: 0,
            left: inline.len() + chain_len,
        }
    }

    /// Whether the value is stored in pages of its own.
    pub fn is_large(&self) -> bool {
        matches!(self.value, LeafValueRef::Overflow { .. })
    }

    /// Start again with the first byte.
    pub fn rewind(&mut self) {
        *self = Self::new(self.chain.io, self.chain.cache, &self.value.clone());
    }

    /// The next bytes, as far as they can be read without another page.
    pub fn buffered(&self) -> &[u8] {
        let chunk = (self.page.as_deref()).map_or(self.inline, Page::payload_slice);
        let rest = &chunk[self.pos..];
        &rest[..rest.len().min(self.left)]
    }

    /// `false` if the value has fewer than `n` bytes left.
    fn advance(&mut self, mut n: usize, mut keep: impl FnMut(&[u8])) -> Result<bool> {
        if n > self.left {
            return Ok(false);
        }
        self.left -= n;
        while n > 0 {
            let chunk = (self.page.as_deref()).map_or(self.inline, Page::payload_slice);
            let rest = &chunk[self.pos..];
            if rest.is_empty() {
                self.page = Some(self.chain.next_page()?);
                self.pos = 0;
                continue;
            }
            let part = &rest[..n.min(rest.len())];
            keep(part);
            self.pos += part.len();
            n -= part.len();
        }
        Ok(true)
    }

    /// Append the next `n` bytes to `out`. `false` if there are not that many.
    pub fn read(&mut self, n: usize, out: &mut Vec<u8>) -> Result<bool> {
        out.reserve(n.min(self.left));
        self.advance(n, |part| out.extend_from_slice(part))
    }

    /// The next `N` bytes, or `None` if there are not that many.
    pub fn array<const N: usize>(&mut self) -> Result<Option<[u8; N]>> {
        let mut out = [0; N];
        let mut at = 0;
        let ok = self.advance(N, |part| {
            out[at..at + part.len()].copy_from_slice(part);
            at += part.len();
        })?;
        Ok(ok.then_some(out))
    }

    /// Move past the next `n` bytes without copying them. `false` if there are not that many.
    pub fn skip(&mut self, n: usize) -> Result<bool> {
        self.advance(n, |_| {})
    }
}

fn read_value(
    io: &dyn StorageIo,
    cache: &PageCache,
    value: &LeafValueRef<'_>,
    shorten: Option<&Shorten<'_>>,
) -> Result<Vec<u8>> {
    if let Some(shorten) = shorten
        && let Some(short) = shorten(&mut ValueReader::new(io, cache, value))?
    {
        return Ok(short);
    }
    match *value {
        LeafValueRef::Inline(b) => Ok(b.to_vec()),
        LeafValueRef::Overflow {
            total_len,
            first_page,
        } => read_overflow(io, cache, first_page, total_len as usize),
    }
}

pub fn read_meta_blob(
    io: &dyn StorageIo,
    cache: &PageCache,
    pid: PageId,
    total_len: usize,
) -> Result<Vec<u8>> {
    read_chain(io, cache, pid, total_len, PageKind::Meta)
}

fn resolve_leaf_value_owned(
    io: &dyn StorageIo,
    cache: &PageCache,
    v: LeafValueOwned,
) -> Result<Vec<u8>> {
    match v {
        LeafValueOwned::Inline(b) => Ok(b),
        LeafValueOwned::Overflow {
            total_len,
            first_page,
        } => read_overflow(io, cache, first_page, total_len as usize),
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
    for height in 0.. {
        check_depth(root, height)?;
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
    unreachable!()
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
    let mut height = 0;
    while frontier.len() < min_subtrees {
        check_depth(root, height)?;
        height += 1;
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

/// Whether scanning `subtrees` takes less time than starting threads for it. Counts rows, because
/// the pages of wide rows are read much faster than those of narrow ones.
pub fn btree_is_short_scan(
    io: &dyn StorageIo,
    cache: &PageCache,
    subtrees: &[PageId],
    shorten: Option<&Shorten<'_>>,
) -> Result<bool> {
    // Tests have small tables, and should use threads too.
    const FEW_ROWS: usize = if cfg!(debug_assertions) { 100 } else { 2000 };
    // Copying this much of a value that has its own pages takes about as long as a row.
    const OVERFLOW_BYTES_PER_ROW: usize = 1024;
    // How far `shorten` reads into a value. The first one with its own pages stands for the others.
    let mut read_up_to = shorten.is_none().then_some(usize::MAX);
    let mut rows = 0;
    for &pid in subtrees {
        let page = cache.get(io, pid)?;
        // Below an internal page there are many rows.
        if page.kind() != PageKind::Leaf {
            return Ok(false);
        }
        for i in 0..page.entry_count() {
            let value = page.leaf_entry(i).1;
            rows += 1;
            if let LeafValueRef::Overflow { total_len, .. } = value {
                let end = match (read_up_to, shorten) {
                    (Some(end), _) => end,
                    (None, Some(shorten)) => {
                        let mut reader = ValueReader::new(io, cache, &value);
                        let is_shortened = shorten(&mut reader)?.is_some();
                        let end = total_len as usize - reader.left;
                        *read_up_to.insert(if is_shortened { end } else { usize::MAX })
                    }
                    (None, None) => usize::MAX,
                };
                rows += end.min(total_len as usize) / OVERFLOW_BYTES_PER_ROW;
            }
        }
        if rows >= FEW_ROWS {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Roughly how many entries `[start, end)` holds, for choosing a plan for each query. Reads about one
/// page per tree level, while [`btree_estimate_range`] is closer but may read hundreds: the fan-out of
/// one node stands for that of its siblings.
pub fn btree_rough_range_size(
    io: &dyn StorageIo,
    cache: &PageCache,
    root: PageId,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
) -> Result<u64> {
    if root == 0 {
        return Ok(0);
    }
    let mut nodes = vec![root];
    let mut total = 0u64;
    let mut scale = 1u64;
    let mut depth = 0;
    loop {
        check_depth(nodes[0], depth)?;
        depth += 1;
        let mut entries = 0u64;
        let mut children = Vec::new();
        for &pid in &nodes {
            let page = cache.get(io, pid)?;
            let n = page.entry_count();
            match page.kind() {
                PageKind::Leaf => {
                    let at = |key: &[u8]| match page.leaf_search(key) {
                        Ok(i) | Err(i) => i,
                    };
                    let last = end.map_or(n, at);
                    entries += last.saturating_sub(start.map_or(0, at)) as u64;
                }
                PageKind::Internal => {
                    let first = start.map_or(0, |s| page.internal_find_child(s).0);
                    let last = end.map_or(n, |e| page.internal_find_child(e).0);
                    children.extend((first..=last).map(|i| page.internal_child_at(i)));
                }
                other => return Err(corrupt(pid, format!("unexpected page kind {other:?}"))),
            }
        }
        // In trees written by older versions, a level can hold both leaves and internal pages.
        total = total.saturating_add(entries.saturating_mul(scale));
        if children.is_empty() {
            return Ok(total);
        }
        // The outer nodes may lie mostly outside the range, those between them never do.
        if children.len() > 2 {
            scale = scale.saturating_mul(children.len() as u64 - 1);
            children = vec![children[children.len() / 2]];
        }
        nodes = children;
    }
}

/// Zero-copy streaming prefix scan: visits every `(key, val)` in `[start, end)` directly from 4KB
/// leaf pages without allocating `Vec<(Vec<u8>, Vec<u8>)>`! Return `Ok(false)` from `f` to stop early.
/// `shorten` applies to values outside of the leaf only.
pub fn btree_for_each_range<E>(
    io: &dyn StorageIo,
    cache: &PageCache,
    root: PageId,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
    shorten: Option<&Shorten<'_>>,
    f: &mut impl FnMut(&[u8], &[u8]) -> std::result::Result<bool, E>,
) -> std::result::Result<bool, std::result::Result<StoreError, E>> {
    btree_visit_range(io, cache, root, start, end, &mut |k, value| match value {
        LeafValueRef::Inline(b) => f(k, b).map_err(Err),
        LeafValueRef::Overflow { .. } => {
            let buf = read_value(io, cache, &value, shorten).map_err(Ok)?;
            f(k, &buf).map_err(Err)
        }
    })
}

/// [`btree_for_each_range`] from the other end, in descending key order.
pub fn btree_for_each_range_rev<E>(
    io: &dyn StorageIo,
    cache: &PageCache,
    root: PageId,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
    shorten: Option<&Shorten<'_>>,
    f: &mut impl FnMut(&[u8], &[u8]) -> std::result::Result<bool, E>,
) -> std::result::Result<bool, std::result::Result<StoreError, E>> {
    btree_visit_range_rev(io, cache, root, start, end, &mut |k, value| match value {
        LeafValueRef::Inline(b) => f(k, b).map_err(Err),
        LeafValueRef::Overflow { .. } => {
            let buf = read_value(io, cache, &value, shorten).map_err(Ok)?;
            f(k, &buf).map_err(Err)
        }
    })
}

/// Like [`btree_for_each_range`], without reading values that are not in the leaf.
fn btree_visit_range<E>(
    io: &dyn StorageIo,
    cache: &PageCache,
    root: PageId,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
    f: &mut impl FnMut(
        &[u8],
        LeafValueRef<'_>,
    ) -> std::result::Result<bool, std::result::Result<StoreError, E>>,
) -> std::result::Result<bool, std::result::Result<StoreError, E>> {
    if root == 0 {
        return Ok(true);
    }
    let mut order = LeafOrder::default();
    // The internal pages above the next one, each with the index of its next child.
    let mut stack: Vec<(Arc<Page>, usize)> = Vec::with_capacity(8);
    let mut pid = root;
    loop {
        check_depth(pid, stack.len()).map_err(Ok)?;
        let page = cache.get(io, pid).map_err(Ok)?;
        match page.kind() {
            PageKind::Leaf => {
                order.check(pid, &page).map_err(Ok)?;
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
                    if !f(k, vref)? {
                        return Ok(false);
                    }
                }
            }
            PageKind::Internal => {
                let first = start.map_or(0, |s| page.internal_find_child(s).0);
                stack.push((page, first));
            }
            other => {
                return Err(Ok(corrupt(pid, format!("unexpected page kind {other:?}"))));
            }
        }
        pid = loop {
            let Some((page, next)) = stack.last_mut() else {
                return Ok(true);
            };
            let i = *next;
            if i > page.entry_count() {
                stack.pop();
                continue;
            }
            if i > 0
                && let Some(e) = end
                && page.internal_key(i - 1) >= e
            {
                return Ok(false);
            }
            *next += 1;
            break page.internal_child_at(i);
        };
    }
}

/// Lock-free parallel-safe point lookup in a CoW B+Tree rooted at `root`.
pub fn btree_get(
    io: &dyn StorageIo,
    cache: &PageCache,
    mut root: PageId,
    key: &[u8],
    shorten: Option<&Shorten<'_>>,
) -> Result<Option<Vec<u8>>> {
    if root == 0 {
        return Ok(None);
    }
    for height in 0.. {
        check_depth(root, height)?;
        let page = cache.get(io, root)?;
        match page.kind() {
            PageKind::Leaf => match page.leaf_search(key) {
                Ok(idx) => {
                    let (_, vref) = page.leaf_entry(idx);
                    return read_value(io, cache, &vref, shorten).map(Some);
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
    unreachable!()
}

/// Ordered range scan `[start, end)` with optional early-stop `limit` (reads only needed leaves!).
#[allow(clippy::too_many_arguments)]
pub fn btree_range_limit(
    io: &dyn StorageIo,
    cache: &PageCache,
    root: PageId,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
    limit: Option<usize>,
    shorten: Option<&Shorten<'_>>,
    out: &mut Vec<(Vec<u8>, Vec<u8>)>,
) -> Result<()> {
    let limit = limit.unwrap_or(usize::MAX);
    if out.len() >= limit {
        return Ok(());
    }
    let mut push = |k: &[u8], value: LeafValueRef<'_>| {
        let value = read_value(io, cache, &value, shorten).map_err(Ok)?;
        out.push((k.to_vec(), value));
        Ok(out.len() < limit)
    };
    match btree_visit_range::<Infallible>(io, cache, root, start, end, &mut push) {
        Ok(_) => Ok(()),
        Err(Ok(e)) => Err(e),
        Err(Err(never)) => match never {},
    }
}

/// Like [`btree_range_limit`] from the other end: the last `limit` entries of `[start, end)`, in
/// descending key order.
#[allow(clippy::too_many_arguments)]
pub fn btree_range_rev_limit(
    io: &dyn StorageIo,
    cache: &PageCache,
    root: PageId,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
    limit: usize,
    shorten: Option<&Shorten<'_>>,
    out: &mut Vec<(Vec<u8>, Vec<u8>)>,
) -> Result<()> {
    if out.len() >= limit {
        return Ok(());
    }
    let mut push = |k: &[u8], value: LeafValueRef<'_>| {
        out.push((
            k.to_vec(),
            read_value(io, cache, &value, shorten).map_err(Ok)?,
        ));
        Ok(out.len() < limit)
    };
    match btree_visit_range_rev::<Infallible>(io, cache, root, start, end, &mut push) {
        Ok(_) => Ok(()),
        Err(Ok(e)) => Err(e),
        Err(Err(never)) => match never {},
    }
}

/// [`btree_visit_range`] from the other end.
fn btree_visit_range_rev<E>(
    io: &dyn StorageIo,
    cache: &PageCache,
    root: PageId,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
    f: &mut impl FnMut(
        &[u8],
        LeafValueRef<'_>,
    ) -> std::result::Result<bool, std::result::Result<StoreError, E>>,
) -> std::result::Result<bool, std::result::Result<StoreError, E>> {
    if root == 0 {
        return Ok(true);
    }
    // As in `btree_visit_range`, but with the number of children that are left, and the first
    // key of the leaf before.
    let mut stack: Vec<(Arc<Page>, usize)> = Vec::with_capacity(8);
    let mut above: Option<Vec<u8>> = None;
    let mut pid = root;
    loop {
        check_depth(pid, stack.len()).map_err(Ok)?;
        let page = cache.get(io, pid).map_err(Ok)?;
        match page.kind() {
            PageKind::Leaf => {
                let n = page.entry_count();
                if n == 0 {
                    return Err(Ok(corrupt(pid, "empty leaf")));
                }
                if (above.as_deref()).is_some_and(|k| page.leaf_key(n - 1) >= k) {
                    return Err(Ok(corrupt(pid, "keys out of order")));
                }
                above = Some(page.leaf_key(0).to_vec());
                let n = match end {
                    Some(e) => match page.leaf_search(e) {
                        Ok(i) | Err(i) => i,
                    },
                    None => n,
                };
                for i in (0..n).rev() {
                    let (k, vref) = page.leaf_entry(i);
                    if start.is_some_and(|s| k < s) || !f(k, vref)? {
                        return Ok(false);
                    }
                }
            }
            PageKind::Internal => {
                let last = end.map_or(page.entry_count(), |e| page.internal_find_child(e).0);
                stack.push((page, last + 1));
            }
            other => {
                return Err(Ok(corrupt(pid, format!("unexpected page kind {other:?}"))));
            }
        }
        pid = loop {
            let Some((page, left)) = stack.last_mut() else {
                return Ok(true);
            };
            if *left == 0 {
                stack.pop();
                continue;
            }
            *left -= 1;
            let i = *left;
            if i < page.entry_count() && start.is_some_and(|s| page.internal_key(i) <= s) {
                return Ok(false);
            }
            break page.internal_child_at(i);
        };
    }
}

/// Pages `btree_estimate_range` reads per tree level at most.
const ESTIMATE_PAGES_PER_LEVEL: usize = 256;
/// Pages it reads of a larger level that holds only leaves. They differ far less in size than
/// subtrees do, so a small sample is enough.
const ESTIMATE_LEAF_SAMPLE: usize = 32;

/// `count` positions in `0..len`, one in each of `count` equal slices. Where in the slice is
/// scattered, so that a repeating pattern in the data does not line up with the sample.
pub fn sample_positions(len: usize, count: usize) -> impl Iterator<Item = usize> {
    (0..count).map(move |i| {
        let (from, to) = (i * len / count, (i + 1) * len / count);
        from + mix64(i as u64) as usize % (to - from).max(1)
    })
}

/// Number of entries in `[start, end)`, without reading values. Exact while no tree level has more
/// than `ESTIMATE_PAGES_PER_LEVEL` pages in the range. Above that, a sample of the pages stands in
/// for the rest of their level, so the cost depends on the height of the tree and not on its size.
pub fn btree_estimate_range(
    io: &dyn StorageIo,
    cache: &PageCache,
    root: PageId,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
) -> Result<u64> {
    if root == 0 {
        return Ok(0);
    }
    let mut level = vec![root];
    // How many pages each page in `level` stands for.
    let mut scale = 1.0_f64;
    let mut total = 0.0_f64;
    // Following a damaged tree can lead in circles.
    let mut seen = FxHashSet::default();
    while !level.is_empty() {
        let most = level.len().min(ESTIMATE_PAGES_PER_LEVEL);
        let mut visit = most;
        if level.len() > ESTIMATE_PAGES_PER_LEVEL {
            visit = ESTIMATE_LEAF_SAMPLE;
        }
        let (mut entries, mut children) = read_level_sample(io, cache, &level, visit, start, end)?;
        if visit < most && !children.is_empty() {
            // Subtrees can differ a lot in size.
            visit = most;
            (entries, children) = read_level_sample(io, cache, &level, visit, start, end)?;
        }
        for pid in sample_positions(level.len(), visit).map(|i| level[i]) {
            if !seen.insert(pid) {
                return Err(corrupt(pid, "the tree uses this page twice"));
            }
        }
        scale *= level.len() as f64 / visit as f64;
        // Subtrees can differ in height, so one level can hold both leaves and internal pages.
        total += entries as f64 * scale;
        level = children;
    }
    Ok(total.round() as u64)
}

/// Entries and child pages in `[start, end)` of `visit` pages of `level`.
fn read_level_sample(
    io: &dyn StorageIo,
    cache: &PageCache,
    level: &[PageId],
    visit: usize,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
) -> Result<(usize, Vec<PageId>)> {
    let mut entries = 0usize;
    let mut children = Vec::new();
    for pid in sample_positions(level.len(), visit).map(|i| level[i]) {
        cache.with_page(io, pid, |page| match page.kind() {
            PageKind::Leaf => {
                let bound = |key: Option<&[u8]>, open: usize| match key {
                    Some(k) => page.leaf_search(k).unwrap_or_else(|i| i),
                    None => open,
                };
                let first = bound(start, 0);
                entries += bound(end, page.entry_count()).saturating_sub(first);
                Ok(())
            }
            PageKind::Internal => {
                let first = start.map_or(0, |s| page.internal_find_child(s).0);
                // The child that `end` falls in may still hold smaller keys.
                let last = end.map_or(page.entry_count(), |e| page.internal_find_child(e).0);
                children.extend((first..=last).map(|c| page.internal_child_at(c)));
                Ok(())
            }
            other => Err(corrupt(pid, format!("unexpected page kind {other:?}"))),
        })??;
    }
    Ok((entries, children))
}

pub fn btree_range(
    io: &dyn StorageIo,
    cache: &PageCache,
    root: PageId,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
    out: &mut Vec<(Vec<u8>, Vec<u8>)>,
) -> Result<()> {
    btree_range_limit(io, cache, root, start, end, None, None, out)
}

/// Lazy O(tree_height)-memory streaming cursor for 1,024-row vectorized HTAP scans!
pub struct BTreeCursor {
    io: Arc<dyn StorageIo>,
    cache: Arc<PageCache>,
    end: Option<Vec<u8>>,
    order: LeafOrder,
    /// Stack of `(page, next_index)` where `next_index` is the next child (Internal) or slot (Leaf).
    stack: Vec<(Arc<Page>, usize)>,
    /// Keeps the originating MVCC snapshot pinned so GC cannot recycle pages mid-scan.
    _pin: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

impl BTreeCursor {
    pub fn new(
        io: Arc<dyn StorageIo>,
        cache: Arc<PageCache>,
        root: PageId,
        start: Option<&[u8]>,
        end: Option<Vec<u8>>,
    ) -> Result<Self> {
        Self::with_pin(io, cache, root, start, end, None)
    }

    pub(crate) fn with_pin(
        io: Arc<dyn StorageIo>,
        cache: Arc<PageCache>,
        root: PageId,
        start: Option<&[u8]>,
        end: Option<Vec<u8>>,
        pin: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<Self> {
        let mut cursor = Self {
            io,
            cache,
            end,
            order: LeafOrder::default(),
            stack: Vec::with_capacity(8),
            _pin: pin,
        };
        if root != 0 {
            cursor.seek(root, start)?;
        }
        Ok(cursor)
    }

    fn seek(&mut self, mut pid: PageId, start: Option<&[u8]>) -> Result<()> {
        loop {
            check_depth(pid, self.stack.len())?;
            let page = self.cache.get(&*self.io, pid)?;
            match page.kind() {
                PageKind::Leaf => {
                    self.order.check(pid, &page)?;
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
        assert!(ok, "single entry must fit in fresh leaf");
        alloc.store_page(pid, leaf)?;
        return Ok(pid);
    }

    match put_recursive(alloc, (root, 0), key, val_ref)? {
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

/// Height of the *rightmost* spine (0 = empty, 1 = single leaf, 2 = internal -> leaf, ...).
/// In trees written by older versions, subtrees can have different heights, and `append_at_depth`
/// walks the rightmost one.
fn btree_height(alloc: &PageAlloc<'_>, mut pid: PageId) -> Result<usize> {
    if pid == 0 {
        return Ok(0);
    }
    for height in 1.. {
        check_height(pid, height)?;
        let page = alloc.read_page(pid)?;
        match page.kind() {
            PageKind::Leaf => return Ok(height),
            PageKind::Internal => pid = page.extra(),
            other => return Err(corrupt(pid, format!("unexpected page kind {other:?}"))),
        }
    }
    unreachable!()
}

/// Return the maximum key currently stored in `root` (descending rightmost spine in O(log N)).
fn btree_max_key(alloc: &PageAlloc<'_>, mut pid: PageId) -> Result<Option<Vec<u8>>> {
    if pid == 0 {
        return Ok(None);
    }
    for height in 0.. {
        check_height(pid, height)?;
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
    unreachable!()
}

/// Build a balanced CoW B+Tree bottom-up in O(N) from strictly ascending `(key, value)` pairs!
/// Returns `(root_page_id, height)`.
fn build_sorted_subtree(
    alloc: &mut PageAlloc<'_>,
    sorted_kvs: &[(&[u8], &[u8])],
) -> Result<(PageId, usize)> {
    debug_assert!(!sorted_kvs.is_empty());

    // Pack sorted entries left-to-right into ~96%-full 4KB slotted leaf pages in ONE pass!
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
            assert!(ok, "single entry must fit in fresh leaf");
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
    build_internal_levels(alloc, level)
}

/// Build a tree on top of `level`, which has the first key and the id of each leaf. Returns the
/// root and the height.
fn build_internal_levels(
    alloc: &mut PageAlloc<'_>,
    mut level: Vec<(Vec<u8>, PageId)>,
) -> Result<(PageId, usize)> {
    // Internal usable space ~4030 bytes; keep a comfortable margin
    const MAX_INTERNAL_BYTES: usize = 3800;
    let mut height = 1usize;
    while level.len() > 1 {
        height += 1;
        // The children of each page, with their first keys. The first key is not stored.
        let mut groups: Vec<Vec<(Vec<u8>, PageId)>> = Vec::new();
        let mut used_bytes = 0usize;
        for child in level {
            let cell = 12 + child.0.len();
            match groups.last_mut() {
                Some(group) if used_bytes + cell <= MAX_INTERNAL_BYTES => {
                    group.push(child);
                    used_bytes += cell;
                }
                _ => {
                    groups.push(vec![child]);
                    used_bytes = 0;
                }
            }
        }
        // A page needs two children. A full one has at least four, so it can give one away.
        if let [.., full, last] = &mut groups[..]
            && last.len() == 1
        {
            last.splice(..0, full.pop());
        }
        level = Vec::with_capacity(groups.len());
        for group in groups {
            let mut children = group.into_iter();
            let (first_key, mut last_child) = children.next().unwrap();
            let entries: Vec<_> = children
                .map(|(sep, child)| (sep, std::mem::replace(&mut last_child, child)))
                .collect();
            let pid = alloc.alloc_page();
            let page = Page::rebuild_internal(alloc.tx_id, &entries, last_child);
            alloc.store_page(pid, page)?;
            level.push((first_key, pid));
        }
    }

    Ok((level[0].1, height))
}

/// Older versions could write trees that are too high to change. If the path to one of `keys` is that
/// long, build the internal pages again and return the new root. Leaves stay as they are.
///
/// Call this before the transaction changes the tree.
pub fn btree_flatten_if_high<'k>(
    alloc: &mut PageAlloc<'_>,
    root: PageId,
    keys: impl Iterator<Item = &'k [u8]>,
) -> Result<PageId> {
    // Leaves room for the levels that this transaction adds.
    const HIGH: usize = MAX_HEIGHT / 2;
    let mut is_high = false;
    for key in keys {
        let (mut pid, mut height) = (root, 0);
        while pid != 0 && height < HIGH {
            let page = alloc.read_page(pid)?;
            if page.kind() != PageKind::Internal {
                break;
            }
            pid = page.internal_find_child(key).1;
            height += 1;
        }
        if height == HIGH {
            is_high = true;
            break;
        }
    }
    if !is_high {
        return Ok(root);
    }

    let mut leaves = Vec::new();
    let mut order = LeafOrder::default();
    let mut seen = HashSet::new();
    let mut todo = vec![root];
    while let Some(pid) = todo.pop() {
        if !seen.insert(pid) {
            return Err(corrupt(pid, "the tree uses this page twice"));
        }
        let page = alloc.read_page(pid)?;
        match page.kind() {
            PageKind::Leaf => {
                order.check(pid, &page)?;
                leaves.push((page.leaf_key(0).to_vec(), pid));
            }
            PageKind::Internal => {
                let children = (0..=page.entry_count()).rev();
                todo.extend(children.map(|i| page.internal_child_at(i)));
            }
            other => return Err(corrupt(pid, format!("unexpected page kind {other:?}"))),
        }
    }
    Ok(build_internal_levels(alloc, leaves)?.0)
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

/// Pick how many cells go left so that the fuller half is as small as possible.
/// `promoted` cells (0 for leaves, 1 for internal nodes) right after the cut go to the parent.
fn split_point(cells: impl Iterator<Item = usize>, promoted: usize) -> usize {
    let cells: Vec<usize> = cells.collect();
    let total: usize = cells.iter().sum();
    let mut best = (usize::MAX, 1);
    let mut left = 0;
    for mid in 1..cells.len().saturating_sub(promoted) {
        left += cells[mid - 1];
        let up: usize = cells[mid..mid + promoted].iter().sum();
        best = best.min((left.max(total - left - up), mid));
    }
    best.1
}

fn split_internal_entries(
    alloc: &mut PageAlloc<'_>,
    new_pid: PageId,
    mut entries: Vec<(Vec<u8>, PageId)>,
    rightmost: PageId,
) -> Result<PutResult> {
    let mid = split_point(entries.iter().map(|(k, _)| 12 + k.len()), 1);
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
    (pid, height): (PageId, usize),
    key: &[u8],
    val: LeafValueRef<'_>,
) -> Result<PutResult> {
    check_height(pid, height)?;
    let (new_pid, mut page) = alloc.cow_page(pid)?;
    match page.kind() {
        PageKind::Leaf => {
            if alloc.wrote_overflow
                && let Ok(idx) = page.leaf_search(key)
            {
                alloc.release_overflow(&page, idx)?;
            }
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
            let mid = split_point(
                entries
                    .iter()
                    .map(|(k, v)| Page::leaf_cell_size(k.len(), v) + 2),
                0,
            );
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
            match put_recursive(alloc, (child_pid, height + 1), key, val)? {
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

                    split_internal_entries(alloc, new_pid, entries, rightmost)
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
    let (mut root, existed) = delete_recursive(alloc, (root, 0), key)?;
    while existed && root != 0 {
        let page = alloc.read_page(root)?;
        if page.kind() != PageKind::Internal || page.entry_count() > 0 {
            break;
        }
        let only_child = page.extra();
        alloc.release(root);
        root = only_child;
    }
    Ok((root, existed))
}

/// Merge the child of `page` at `idx` with one next to it if it has few entries and both fit into
/// one page.
///
/// Leaves always stay at the same depth: a page keeps its place in the tree even if it only has a
/// single child left. Moving that child up instead made some subtrees lower than others, and each
/// later bulk load could then add a level to the tree.
fn merge_small_child(alloc: &mut PageAlloc<'_>, page: &mut Page, idx: usize) -> Result<()> {
    const MAX_MERGED_BYTES: usize = (PAGE_SIZE - HEADER_SIZE) * 85 / 100;
    if alloc.read_page(page.internal_child_at(idx))?.entry_count() > 8 {
        return Ok(());
    }
    for left in [Some(idx), idx.checked_sub(1)].into_iter().flatten() {
        if left >= page.entry_count() {
            continue;
        }
        let (l, r) = (
            page.internal_child_at(left),
            page.internal_child_at(left + 1),
        );
        let merged = {
            let (lp, rp) = (alloc.read_page(l)?, alloc.read_page(r)?);
            // Trees written by older versions can have leaves next to internal pages.
            if lp.kind() != rp.kind() {
                continue;
            }
            let used = lp.used_bytes() + rp.used_bytes();
            if lp.kind() == PageKind::Leaf {
                if used > MAX_MERGED_BYTES {
                    continue;
                }
                let mut entries = lp.leaf_entries_owned();
                entries.extend(rp.leaf_entries_owned());
                Page::rebuild_leaf(alloc.tx_id, &entries)
            } else {
                let sep = page.internal_key(left);
                if used + 12 + sep.len() > MAX_MERGED_BYTES {
                    continue;
                }
                let (mut entries, middle) = lp.internal_entries_owned();
                let (right_entries, rightmost) = rp.internal_entries_owned();
                entries.push((sep.to_vec(), middle));
                entries.extend(right_entries);
                Page::rebuild_internal(alloc.tx_id, &entries, rightmost)
            }
        };
        alloc.release(l);
        alloc.release(r);
        let pid = alloc.alloc_page();
        alloc.store_page(pid, merged)?;
        page.internal_set_child_at(left + 1, pid);
        page.internal_remove_child(left);
        return Ok(());
    }
    Ok(())
}

fn delete_recursive(
    alloc: &mut PageAlloc<'_>,
    (pid, height): (PageId, usize),
    key: &[u8],
) -> Result<(PageId, bool)> {
    check_height(pid, height)?;
    let page_ro = alloc.read_page(pid)?;
    match page_ro.kind() {
        PageKind::Leaf => {
            let Ok(idx) = page_ro.leaf_search(key) else {
                return Ok((pid, false));
            };
            let (new_pid, mut page) = alloc.cow_page(pid)?;
            alloc.release_overflow(&page, idx)?;
            page.leaf_delete(key);
            if page.entry_count() == 0 {
                alloc.release(new_pid);
                return Ok((0, true));
            }
            alloc.store_page(new_pid, page)?;
            Ok((new_pid, true))
        }
        PageKind::Internal => {
            let (child_idx, child_pid) = page_ro.internal_find_child(key);
            let (new_child, existed) = delete_recursive(alloc, (child_pid, height + 1), key)?;
            if !existed {
                return Ok((pid, false));
            }
            let (new_pid, mut page) = alloc.cow_page(pid)?;
            if new_child != 0 {
                page.internal_set_child_at(child_idx, new_child);
                merge_small_child(alloc, &mut page, child_idx)?;
            } else if page.entry_count() > 0 {
                page.internal_remove_child(child_idx);
            } else {
                alloc.release(new_pid);
                return Ok((0, true));
            }
            alloc.store_page(new_pid, page)?;
            Ok((new_pid, true))
        }
        other => Err(corrupt(pid, format!("unexpected page kind {other:?}"))),
    }
}

/// Collect all PageIds reachable from `root` (B+Tree + overflow chains) for epoch GC.
pub fn collect_reachable_pages(
    io: &dyn StorageIo,
    cache: &PageCache,
    root: PageId,
    reachable: &mut HashSet<PageId>,
) -> Result<()> {
    let mut todo = vec![root];
    while let Some(pid) = todo.pop() {
        if pid == 0 || !reachable.insert(pid) {
            continue;
        }
        linked_pages(&*cache.get(io, pid)?, |p| todo.push(p));
    }
    Ok(())
}

/// Call `f` for every page that `page` refers to, and maybe for 0, which is none.
pub(crate) fn linked_pages(page: &Page, mut f: impl FnMut(PageId)) {
    let n = page.entry_count();
    match page.kind() {
        PageKind::Leaf => {
            for i in 0..n {
                if let LeafValueRef::Overflow { first_page, .. } = page.leaf_entry(i).1 {
                    f(first_page);
                }
            }
        }
        PageKind::Internal => (0..=n).for_each(|i| f(page.internal_child_at(i))),
        PageKind::Overflow | PageKind::Meta => f(page.extra()),
    }
}

/// Check every rule that the tree rooted at `root` must follow, and return the pages it uses.
/// Reads the whole tree: this is for tests and for looking into damaged databases.
pub fn btree_verify(
    io: &dyn StorageIo,
    cache: &PageCache,
    root: PageId,
) -> Result<HashSet<PageId>> {
    type Bound = Option<Vec<u8>>;
    let mut pages = HashSet::new();
    let mut leaf_depth = None;
    let mut todo: Vec<(PageId, Bound, Bound, usize)> = Vec::new();
    if root != 0 {
        todo.push((root, None, None, 0));
    }
    while let Some((pid, lo, hi, depth)) = todo.pop() {
        let bad = |reason: &str| Err(corrupt(pid, format!("{reason} (depth {depth})")));
        if !pages.insert(pid) {
            return bad("the tree uses this page twice");
        }
        let page = cache.get(io, pid)?;
        page.check_layout().map_err(|e| corrupt(pid, e))?;
        let n = page.entry_count();
        let keys: Vec<&[u8]> = match page.kind() {
            PageKind::Leaf => (0..n).map(|i| page.leaf_key(i)).collect(),
            PageKind::Internal => (0..n).map(|i| page.internal_key(i)).collect(),
            _ => return bad("not a tree page"),
        };
        if let (Some(lo), Some(first)) = (&lo, keys.first())
            && *first < lo.as_slice()
        {
            return bad("a key is too small for its parent");
        }
        if let (Some(hi), Some(last)) = (&hi, keys.last())
            && *last >= hi.as_slice()
        {
            return bad("a key is too large for its parent");
        }
        if page.kind() == PageKind::Leaf {
            if *leaf_depth.get_or_insert(depth) != depth {
                return bad("leaves are not at the same depth");
            }
            for i in 0..n {
                if let LeafValueRef::Overflow {
                    total_len,
                    first_page,
                } = page.leaf_entry(i).1
                {
                    read_overflow(io, cache, first_page, total_len as usize)?;
                    let mut next = first_page;
                    while next != 0 {
                        if !pages.insert(next) {
                            return bad("two values share an overflow page");
                        }
                        next = cache.get(io, next)?.extra();
                    }
                }
            }
            continue;
        }
        if depth == 0 && n == 0 {
            return bad("the root has a single child");
        }
        for i in 0..=n {
            let lo = i.checked_sub(1).map(|i| keys[i].to_vec()).or(lo.clone());
            let hi = keys.get(i).map(|k| k.to_vec()).or(hi.clone());
            todo.push((page.internal_child_at(i), lo, hi, depth + 1));
        }
    }
    Ok(pages)
}

/// Keys from `start` (inclusive) to `end` (exclusive). `None` leaves that side open.
#[derive(Clone, Copy, Default)]
pub struct DiffRange<'a> {
    pub start: Option<&'a [u8]>,
    pub end: Option<&'a [u8]>,
}

impl DiffRange<'_> {
    fn contains(&self, key: &[u8]) -> bool {
        self.start.is_none_or(|s| key >= s) && self.end.is_none_or(|e| key < e)
    }

    /// Can a subtree with keys from `lo` (inclusive) to `hi` (exclusive) hold keys of this range?
    fn overlaps(&self, lo: Option<&[u8]>, hi: Option<&[u8]>) -> bool {
        (self.start.zip(hi)).is_none_or(|(s, hi)| s < hi)
            && (self.end.zip(lo)).is_none_or(|(e, lo)| lo < e)
    }

    /// The children of `page` that can hold keys of this range, with the keys before and after
    /// them. Bounds outside of this range are `None`.
    fn children<'p>(&self, page: &'p Page) -> Vec<ChildRange<'p>> {
        let n = page.entry_count();
        (0..=n)
            .map(|i| {
                let lo = i.checked_sub(1).map(|i| page.internal_key(i));
                let hi = (i < n).then(|| page.internal_key(i));
                (lo, hi, page.internal_child_at(i))
            })
            .filter(|(lo, hi, _)| self.overlaps(*lo, *hi))
            .map(|(lo, hi, child)| {
                let lo = lo.filter(|lo| self.start.is_none_or(|s| *lo > s));
                let hi = hi.filter(|hi| self.end.is_none_or(|e| *hi < e));
                (lo, hi, child)
            })
            .collect()
    }
}

type ChildRange<'p> = (Option<&'p [u8]>, Option<&'p [u8]>, PageId);

/// O(delta) structural diff between two CoW B+Tree roots, limited to the keys in `range`.
/// Skips any subtree outside `range`, or where `PageId` or 128-bit `subtree_hash` matches!
pub fn btree_diff(
    io: &dyn StorageIo,
    cache: &PageCache,
    root_a: PageId,
    root_b: PageId,
    range: DiffRange<'_>,
) -> Result<(Vec<DiffEntry>, DiffStats)> {
    let mut diff = Diff {
        io,
        cache,
        range,
        a: DiffSide::default(),
        b: DiffSide::default(),
        stats: DiffStats {
            pages_visited: 0,
            subtrees_skipped: 0,
        },
    };
    diff.compare(root_a, root_b, 0)?;
    let Diff { a, b, stats, .. } = diff;
    let (map_a, map_b) = (a.rows, b.rows);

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

/// The part of a tree that differs from the other one.
#[derive(Default)]
struct DiffSide {
    rows: BTreeMap<Vec<u8>, Vec<u8>>,
    /// Damaged trees can lead to the same page over and over.
    seen: HashSet<PageId>,
}

struct Diff<'a> {
    io: &'a dyn StorageIo,
    cache: &'a PageCache,
    range: DiffRange<'a>,
    a: DiffSide,
    b: DiffSide,
    stats: DiffStats,
}

impl Diff<'_> {
    /// Add all rows of the tree at `pid` that are in the range to one side.
    fn collect(&mut self, pid: PageId, side: impl Fn(&mut Self) -> &mut DiffSide) -> Result<()> {
        let mut todo = vec![pid];
        while let Some(pid) = todo.pop() {
            if pid == 0 {
                continue;
            }
            if !side(self).seen.insert(pid) {
                return Err(corrupt(pid, "the tree uses this page twice"));
            }
            self.stats.pages_visited += 1;
            let page = self.cache.get(self.io, pid)?;
            match page.kind() {
                PageKind::Leaf => {
                    for (k, v) in page.leaf_entries_owned() {
                        if self.range.contains(&k) {
                            let val = resolve_leaf_value_owned(self.io, self.cache, v)?;
                            side(self).rows.insert(k, val);
                        }
                    }
                }
                PageKind::Internal => {
                    todo.extend(
                        self.range
                            .children(&page)
                            .into_iter()
                            .map(|(.., child)| child),
                    );
                }
                other => return Err(corrupt(pid, format!("unexpected page kind {other:?}"))),
            }
        }
        Ok(())
    }

    fn collect_a(&mut self, pid: PageId) -> Result<()> {
        self.collect(pid, |d| &mut d.a)
    }

    fn collect_b(&mut self, pid: PageId) -> Result<()> {
        self.collect(pid, |d| &mut d.b)
    }

    /// Compare two trees that cover the same range of keys.
    fn compare(&mut self, pid_a: PageId, pid_b: PageId, height: usize) -> Result<()> {
        if pid_a == pid_b {
            self.stats.subtrees_skipped += 1;
            return Ok(());
        }
        // Trees written by older versions can be too high to recurse into.
        if pid_a == 0 || pid_b == 0 || height >= MAX_HEIGHT {
            self.collect_a(pid_a)?;
            return self.collect_b(pid_b);
        }
        let pa = self.cache.get(self.io, pid_a)?;
        let pb = self.cache.get(self.io, pid_b)?;
        let ha = pa.subtree_hash();
        if ha != Hash128(0, 0) && ha == pb.subtree_hash() && pa.kind() == pb.kind() {
            self.stats.pages_visited += 2;
            self.stats.subtrees_skipped += 1;
            return Ok(());
        }
        if (pa.kind(), pb.kind()) != (PageKind::Internal, PageKind::Internal) {
            self.collect_a(pid_a)?;
            return self.collect_b(pid_b);
        }
        self.stats.pages_visited += 2;
        if !self.a.seen.insert(pid_a) || !self.b.seen.insert(pid_b) {
            return Err(corrupt(pid_a, "a tree uses the same page twice"));
        }

        let (ca, cb) = (self.range.children(&pa), self.range.children(&pb));
        let (mut ia, mut ib) = (0, 0);
        while ia < ca.len() && ib < cb.len() {
            let ((lo_a, hi_a, child_a), (lo_b, hi_b, child_b)) = (ca[ia], cb[ib]);
            // `None` comes last.
            let order = match (hi_a, hi_b) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => a.cmp(b),
            };
            if order == Ordering::Equal && lo_a == lo_b {
                self.compare(child_a, child_b, height + 1)?;
            } else {
                if order != Ordering::Greater {
                    self.collect_a(child_a)?;
                }
                if order != Ordering::Less {
                    self.collect_b(child_b)?;
                }
            }
            ia += usize::from(order != Ordering::Greater);
            ib += usize::from(order != Ordering::Less);
        }
        // The last children both end at `None`, so both sides are done.
        debug_assert!(ia == ca.len() && ib == cb.len());
        Ok(())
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
    let (diff_target, _) = btree_diff(
        alloc.io,
        alloc.cache,
        base_root,
        target_root,
        DiffRange::default(),
    )?;
    let (diff_source, _) = btree_diff(
        alloc.io,
        alloc.cache,
        base_root,
        source_root,
        DiffRange::default(),
    )?;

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

    let keys = to_apply.iter().map(|(key, _)| key.as_slice());
    let mut merged_root = btree_flatten_if_high(alloc, target_root, keys)?;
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
