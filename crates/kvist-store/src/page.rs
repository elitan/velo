use crate::error::{Result, StoreError};
use crate::superblock::FIRST_DATA_PAGE;

pub const PAGE_SIZE: usize = 4096;
pub const HEADER_SIZE: usize = 64;
pub const PAGE_MAGIC: [u8; 4] = *b"VLPG";

/// Maximum key size in bytes (fits at least 3 keys per 4KB internal/leaf page).
pub const MAX_KEY_LEN: usize = 1024;
/// Values larger than this are stored in linked overflow pages.
pub const MAX_INLINE_VAL_LEN: usize = 900;

pub type PageId = u64;

/// Offsets in the data file have to fit into an `i64`.
pub const MAX_PAGE_ID: PageId = i64::MAX as u64 / PAGE_SIZE as u64 - 1;

/// Can this page belong to a tree or to a chain of overflow or metadata pages?
#[inline]
pub(crate) fn is_data_page(pid: PageId) -> bool {
    (FIRST_DATA_PAGE..=MAX_PAGE_ID).contains(&pid)
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageKind {
    Leaf = 1,
    Internal = 2,
    Overflow = 3,
    Meta = 4,
}

impl PageKind {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Leaf),
            2 => Some(Self::Internal),
            3 => Some(Self::Overflow),
            4 => Some(Self::Meta),
            _ => None,
        }
    }
}

/// 128-bit fast content hash (SplitMix64-hardened dual lane) for Merkle-lite O(delta) diffing
/// and page integrity checksumming.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Hash128(pub u64, pub u64);

pub struct Hasher128 {
    h1: u64,
    h2: u64,
}

impl Hasher128 {
    pub fn new(seed: u64) -> Self {
        Self {
            h1: 0x9e37_79b9_7f4a_7c15 ^ seed,
            h2: 0xbf58_476d_1ce4_e5b9 ^ seed.rotate_left(31),
        }
    }

    #[inline]
    pub fn update_u64(&mut self, v: u64) {
        self.h1 = mix64(self.h1 ^ v.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        self.h2 = mix64(self.h2.rotate_left(17) ^ v.wrapping_mul(0x94d0_49bb_1331_11eb));
    }

    #[inline]
    pub fn update_bytes(&mut self, bytes: &[u8]) {
        self.update_u64(bytes.len() as u64);
        let (chunks, rem) = bytes.as_chunks::<8>();
        for &c in chunks {
            self.update_u64(u64::from_le_bytes(c));
        }
        if !rem.is_empty() {
            let mut tail = [0u8; 8];
            tail[..rem.len()].copy_from_slice(rem);
            self.update_u64(u64::from_le_bytes(tail));
        }
    }

    #[inline]
    pub fn finish(self) -> Hash128 {
        Hash128(
            mix64(self.h1 ^ self.h2.rotate_left(23)),
            mix64(self.h2 ^ self.h1.rotate_right(19)),
        )
    }
}

#[inline]
pub fn mix64(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

pub fn checksum64(bytes: &[u8]) -> u64 {
    let mut h = Hasher128::new(0x4b56_5354_4348_4b31);
    h.update_bytes(bytes);
    let Hash128(a, b) = h.finish();
    a ^ b.rotate_left(13)
}

/// Zero-copy checksum over two contiguous byte slices (exact match with `checksum64(&[a, b].concat())`
/// when `a.len()` is a multiple of 8, such as the 16-byte WAL header prefix!).
#[inline]
pub fn checksum64_prefix16(hdr16: &[u8; 16], payload: &[u8]) -> u64 {
    let mut h = Hasher128::new(0x4b56_5354_4348_4b31);
    h.update_u64((16 + payload.len()) as u64);
    h.update_u64(u64::from_le_bytes(hdr16[0..8].try_into().unwrap()));
    h.update_u64(u64::from_le_bytes(hdr16[8..16].try_into().unwrap()));
    let (chunks, rem) = payload.as_chunks::<8>();
    for &c in chunks {
        h.update_u64(u64::from_le_bytes(c));
    }
    if !rem.is_empty() {
        let mut tail = [0u8; 8];
        tail[..rem.len()].copy_from_slice(rem);
        h.update_u64(u64::from_le_bytes(tail));
    }
    let Hash128(a, b) = h.finish();
    a ^ b.rotate_left(13)
}

/// Raw 4KB slotted CoW page.
///
/// Header layout (64 bytes):
/// - `[0..4]`:   magic `b"VLPG"`
/// - `[4]`:      `PageKind`
/// - `[5]`:      flags
/// - `[6..8]`:   `entry_count: u16`
/// - `[8..10]`:  `free_start: u16` (end of slot array)
/// - `[10..12]`: `free_end: u16` (start of cell heap)
/// - `[12..16]`: reserved
/// - `[16..24]`: `tx_id: u64` (for transient CoW within one write tx)
/// - `[24..32]`: `subtree_hash_lo: u64`
/// - `[32..40]`: `subtree_hash_hi: u64`
/// - `[40..48]`: `extra: u64` (`rightmost_child` for Internal, `next_page` for Overflow/Meta)
/// - `[48..56]`: `payload_len: u64` (byte len for Overflow/Meta pages)
/// - `[56..64]`: `checksum: u64` (covers bytes `[0..56]` and `[64..4096]`)
#[derive(Clone)]
pub struct Page {
    pub data: Box<[u8; PAGE_SIZE]>,
}

/// Decoded leaf value reference stored inside a leaf cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeafValueRef<'a> {
    Inline(&'a [u8]),
    Overflow { total_len: u32, first_page: PageId },
}

/// Owned value representation for page insertion / splitting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeafValueOwned {
    Inline(Vec<u8>),
    Overflow { total_len: u32, first_page: PageId },
}

impl Page {
    pub fn new(kind: PageKind, tx_id: u64) -> Self {
        let mut p = Self {
            data: Box::new([0u8; PAGE_SIZE]),
        };
        p.data[0..4].copy_from_slice(&PAGE_MAGIC);
        p.data[4] = kind as u8;
        p.set_entry_count(0);
        p.set_free_start(HEADER_SIZE as u16);
        p.set_free_end(PAGE_SIZE as u16);
        p.set_tx_id(tx_id);
        p
    }

    pub fn from_bytes(page_id: PageId, bytes: [u8; PAGE_SIZE]) -> Result<Self> {
        let p = Self {
            data: Box::new(bytes),
        };
        p.verify(page_id)?;
        Ok(p)
    }

    pub fn verify(&self, page_id: PageId) -> Result<()> {
        if self.data[0..4] != PAGE_MAGIC {
            return Err(StoreError::CorruptPage {
                page_id,
                reason: "invalid page magic".into(),
            });
        }
        if PageKind::from_u8(self.data[4]).is_none() {
            return Err(StoreError::CorruptPage {
                page_id,
                reason: format!("unknown page kind {}", self.data[4]),
            });
        }
        let stored = self.stored_checksum();
        let computed = self.compute_checksum();
        if stored != computed {
            return Err(StoreError::CorruptPage {
                page_id,
                reason: format!("checksum mismatch (stored={stored:#x}, computed={computed:#x})"),
            });
        }
        self.check_layout()
            .map_err(|reason| StoreError::CorruptPage {
                page_id,
                reason: reason.into(),
            })
    }

    /// Check everything that reading and changing the page relies on. The checksum only says that
    /// the page is what was written, not that it makes sense.
    pub fn check_layout(&self) -> std::result::Result<(), &'static str> {
        let kind = self.kind();
        let next_ok = |pid: PageId| pid == 0 || is_data_page(pid);
        if matches!(kind, PageKind::Overflow | PageKind::Meta) {
            if self.payload_len() == 0 || self.payload_len() > Self::OVERFLOW_CAPACITY {
                return Err("bad payload length");
            }
            return if next_ok(self.extra()) {
                Ok(())
            } else {
                Err("bad next page")
            };
        }

        let n = self.entry_count();
        let heap = self.free_end() as usize;
        if self.free_start() as usize != HEADER_SIZE + n * 2
            || heap < HEADER_SIZE + n * 2
            || heap > PAGE_SIZE
        {
            return Err("bad entry count or free space");
        }
        if kind == PageKind::Leaf && n == 0 {
            return Err("empty leaf");
        }
        if kind == PageKind::Internal && !is_data_page(self.extra()) {
            return Err("bad child page");
        }
        // One bit for each byte that belongs to a cell.
        let mut used = [0u64; PAGE_SIZE / 64];
        let mut prev: Option<&[u8]> = None;
        for i in 0..n {
            let off = self.slot_offset(i);
            let key_at = off + if kind == PageKind::Leaf { 7 } else { 10 };
            if off < heap || key_at > PAGE_SIZE {
                return Err("cell out of bounds");
            }
            let key_len = u16::from_le_bytes([self.data[off], self.data[off + 1]]) as usize;
            let key_end = key_at + key_len;
            if key_len > MAX_KEY_LEN || key_end > PAGE_SIZE {
                return Err("bad key length");
            }
            let key = &self.data[key_at..key_end];
            if prev.is_some_and(|p| Self::cmp_key_fast(p, key) != std::cmp::Ordering::Less) {
                return Err("keys out of order");
            }
            prev = Some(key);

            let mut end = key_end;
            if kind == PageKind::Leaf {
                let val_len = u32::from_le_bytes(self.data[off + 2..off + 6].try_into().unwrap());
                match self.data[off + 6] {
                    0 if val_len as usize <= MAX_INLINE_VAL_LEN => end += val_len as usize,
                    1 if val_len > 0 => end += 8,
                    _ => return Err("bad value length or flags"),
                }
            }
            if end > PAGE_SIZE {
                return Err("value out of bounds");
            }
            let child = match kind {
                PageKind::Internal => Some(off + 2),
                _ => (self.data[off + 6] == 1).then_some(key_end),
            };
            if let Some(at) = child
                && !is_data_page(u64::from_le_bytes(
                    self.data[at..at + 8].try_into().unwrap(),
                ))
            {
                return Err("bad child or overflow page");
            }
            let mut at = off;
            while at < end {
                let len = (64 - at % 64).min(end - at);
                let mask = (u64::MAX >> (64 - len)) << (at % 64);
                if used[at / 64] & mask != 0 {
                    return Err("cells overlap");
                }
                used[at / 64] |= mask;
                at += len;
            }
        }
        Ok(())
    }

    pub fn compute_checksum(&self) -> u64 {
        let mut h = Hasher128::new(0x4b56_5354_5041_4745);
        h.update_bytes(&self.data[0..56]);
        h.update_bytes(&self.data[64..PAGE_SIZE]);
        let Hash128(a, b) = h.finish();
        a ^ b.rotate_left(13)
    }

    /// Append the page to `out`, with its checksum.
    pub fn write_sealed(&self, out: &mut Vec<u8>) {
        let at = out.len();
        out.extend_from_slice(&*self.data);
        out[at + 56..at + 64].copy_from_slice(&self.compute_checksum().to_le_bytes());
    }

    #[inline]
    pub fn stored_checksum(&self) -> u64 {
        u64::from_le_bytes(self.data[56..64].try_into().unwrap())
    }

    #[inline]
    pub fn kind(&self) -> PageKind {
        PageKind::from_u8(self.data[4]).expect("verified page kind")
    }

    #[inline]
    pub fn entry_count(&self) -> usize {
        u16::from_le_bytes(self.data[6..8].try_into().unwrap()) as usize
    }

    #[inline]
    pub fn set_entry_count(&mut self, n: u16) {
        self.data[6..8].copy_from_slice(&n.to_le_bytes());
    }

    #[inline]
    pub fn free_start(&self) -> u16 {
        u16::from_le_bytes(self.data[8..10].try_into().unwrap())
    }

    #[inline]
    pub fn set_free_start(&mut self, v: u16) {
        self.data[8..10].copy_from_slice(&v.to_le_bytes());
    }

    #[inline]
    pub fn free_end(&self) -> u16 {
        u16::from_le_bytes(self.data[10..12].try_into().unwrap())
    }

    #[inline]
    pub fn set_free_end(&mut self, v: u16) {
        self.data[10..12].copy_from_slice(&v.to_le_bytes());
    }

    #[inline]
    pub fn free_space(&self) -> usize {
        self.free_end().saturating_sub(self.free_start()) as usize
    }

    #[inline]
    pub fn tx_id(&self) -> u64 {
        u64::from_le_bytes(self.data[16..24].try_into().unwrap())
    }

    #[inline]
    pub fn set_tx_id(&mut self, tx_id: u64) {
        self.data[16..24].copy_from_slice(&tx_id.to_le_bytes());
    }

    #[inline]
    pub fn subtree_hash(&self) -> Hash128 {
        Hash128(
            u64::from_le_bytes(self.data[24..32].try_into().unwrap()),
            u64::from_le_bytes(self.data[32..40].try_into().unwrap()),
        )
    }

    #[inline]
    pub fn set_subtree_hash(&mut self, h: Hash128) {
        self.data[24..32].copy_from_slice(&h.0.to_le_bytes());
        self.data[32..40].copy_from_slice(&h.1.to_le_bytes());
    }

    #[inline]
    pub fn extra(&self) -> u64 {
        u64::from_le_bytes(self.data[40..48].try_into().unwrap())
    }

    #[inline]
    pub fn set_extra(&mut self, v: u64) {
        self.data[40..48].copy_from_slice(&v.to_le_bytes());
    }

    #[inline]
    pub fn payload_len(&self) -> usize {
        u64::from_le_bytes(self.data[48..56].try_into().unwrap()) as usize
    }

    #[inline]
    pub fn set_payload_len(&mut self, len: usize) {
        self.data[48..56].copy_from_slice(&(len as u64).to_le_bytes());
    }

    #[inline]
    pub fn slot_offset(&self, idx: usize) -> usize {
        let pos = HEADER_SIZE + idx * 2;
        u16::from_le_bytes(self.data[pos..pos + 2].try_into().unwrap()) as usize
    }

    #[inline]
    fn set_slot_offset(&mut self, idx: usize, off: u16) {
        let pos = HEADER_SIZE + idx * 2;
        self.data[pos..pos + 2].copy_from_slice(&off.to_le_bytes());
    }

    // ---- Leaf cell layout ----
    // [0..2]: key_len (u16)
    // [2..6]: val_len (u32)  (total value length, even for overflow)
    // [6]:    flags (0 = inline, 1 = overflow)
    // [7..7+key_len]: key bytes
    // [7+key_len..]: inline val bytes OR 8-byte first_overflow_page_id

    pub fn leaf_entry(&self, idx: usize) -> (&[u8], LeafValueRef<'_>) {
        debug_assert_eq!(self.kind(), PageKind::Leaf);
        let off = self.slot_offset(idx);
        let key_len = u16::from_le_bytes(self.data[off..off + 2].try_into().unwrap()) as usize;
        let val_len = u32::from_le_bytes(self.data[off + 2..off + 6].try_into().unwrap());
        let flags = self.data[off + 6];
        let kstart = off + 7;
        let kend = kstart + key_len;
        let key = &self.data[kstart..kend];
        if flags == 0 {
            let val = &self.data[kend..kend + val_len as usize];
            (key, LeafValueRef::Inline(val))
        } else {
            let first_page = u64::from_le_bytes(self.data[kend..kend + 8].try_into().unwrap());
            (
                key,
                LeafValueRef::Overflow {
                    total_len: val_len,
                    first_page,
                },
            )
        }
    }

    pub fn leaf_key(&self, idx: usize) -> &[u8] {
        let off = self.slot_offset(idx);
        let key_len = u16::from_le_bytes(self.data[off..off + 2].try_into().unwrap()) as usize;
        &self.data[off + 7..off + 7 + key_len]
    }

    /// Fast inline lexicographical key comparison avoiding `libc::memcmp` dylib calls for common
    /// 14-byte single-column integer row keys (`[prefix:1][table_id:4][tag:1][pk:8]`).
    #[inline(always)]
    fn cmp_key_fast(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
        if a.len() == 14 && b.len() == 14 {
            let a_hi = u64::from_be_bytes(a[0..8].try_into().unwrap());
            let b_hi = u64::from_be_bytes(b[0..8].try_into().unwrap());
            if a_hi != b_hi {
                return a_hi.cmp(&b_hi);
            }
            let a_lo = u64::from_be_bytes(a[6..14].try_into().unwrap());
            let b_lo = u64::from_be_bytes(b[6..14].try_into().unwrap());
            return a_lo.cmp(&b_lo);
        }
        a.cmp(b)
    }

    pub fn leaf_search(&self, key: &[u8]) -> std::result::Result<usize, usize> {
        let mut lo = 0usize;
        let mut hi = self.entry_count();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match Self::cmp_key_fast(self.leaf_key(mid), key) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Ok(mid),
            }
        }
        Err(lo)
    }

    pub fn leaf_cell_size(key_len: usize, val: &LeafValueOwned) -> usize {
        let vbytes = match val {
            LeafValueOwned::Inline(v) => v.len(),
            LeafValueOwned::Overflow { .. } => 8,
        };
        7 + key_len + vbytes
    }

    pub fn leaf_cell_size_ref(key_len: usize, val: &LeafValueRef<'_>) -> usize {
        let vbytes = match val {
            LeafValueRef::Inline(v) => v.len(),
            LeafValueRef::Overflow { .. } => 8,
        };
        7 + key_len + vbytes
    }

    /// Try inserting or updating a key in a leaf page using a borrowed value (zero allocation!).
    /// Overwrites an existing cell in-place when `new_vbytes <= old_vbytes`, avoiding compaction
    /// and unnecessary splits on 96%-full bulk-loaded leaves!
    pub fn leaf_put_ref(&mut self, key: &[u8], val: LeafValueRef<'_>) -> bool {
        let search = self.leaf_search(key);

        if let Ok(idx) = search {
            let off = self.slot_offset(idx);
            let old_val_len =
                u32::from_le_bytes(self.data[off + 2..off + 6].try_into().unwrap()) as usize;
            let old_flags = self.data[off + 6];
            let old_vbytes = if old_flags == 0 { old_val_len } else { 8 };
            let new_vbytes = match val {
                LeafValueRef::Inline(v) => v.len(),
                LeafValueRef::Overflow { .. } => 8,
            };
            if new_vbytes <= old_vbytes {
                let vstart = off + 7 + key.len();
                match val {
                    LeafValueRef::Inline(v) => {
                        self.data[off + 2..off + 6]
                            .copy_from_slice(&(v.len() as u32).to_le_bytes());
                        self.data[off + 6] = 0;
                        self.data[vstart..vstart + v.len()].copy_from_slice(v);
                    }
                    LeafValueRef::Overflow {
                        total_len,
                        first_page,
                    } => {
                        self.data[off + 2..off + 6].copy_from_slice(&total_len.to_le_bytes());
                        self.data[off + 6] = 1;
                        self.data[vstart..vstart + 8].copy_from_slice(&first_page.to_le_bytes());
                    }
                }
                return true;
            }
        }

        let needed_cell = Self::leaf_cell_size_ref(key.len(), &val);
        let slot_needed = if search.is_ok() { 0 } else { 2 };

        if self.free_space() < needed_cell + slot_needed {
            self.compact_leaf();
            if self.free_space() < needed_cell + slot_needed {
                return false;
            }
        }

        let new_end = self.free_end() - needed_cell as u16;
        self.set_free_end(new_end);
        let off = new_end as usize;
        self.data[off..off + 2].copy_from_slice(&(key.len() as u16).to_le_bytes());
        match val {
            LeafValueRef::Inline(v) => {
                self.data[off + 2..off + 6].copy_from_slice(&(v.len() as u32).to_le_bytes());
                self.data[off + 6] = 0;
                self.data[off + 7..off + 7 + key.len()].copy_from_slice(key);
                self.data[off + 7 + key.len()..off + 7 + key.len() + v.len()].copy_from_slice(v);
            }
            LeafValueRef::Overflow {
                total_len,
                first_page,
            } => {
                self.data[off + 2..off + 6].copy_from_slice(&total_len.to_le_bytes());
                self.data[off + 6] = 1;
                self.data[off + 7..off + 7 + key.len()].copy_from_slice(key);
                self.data[off + 7 + key.len()..off + 7 + key.len() + 8]
                    .copy_from_slice(&first_page.to_le_bytes());
            }
        }

        match search {
            Ok(idx) => {
                self.set_slot_offset(idx, new_end);
            }
            Err(idx) => {
                let n = self.entry_count();
                for i in (idx..n).rev() {
                    let s = self.slot_offset(i) as u16;
                    self.set_slot_offset(i + 1, s);
                }
                self.set_slot_offset(idx, new_end);
                self.set_entry_count((n + 1) as u16);
                self.set_free_start((HEADER_SIZE + (n + 1) * 2) as u16);
            }
        }
        true
    }

    /// Try inserting or updating a key in a leaf page. Returns `false` if the page must split.
    pub fn leaf_put(&mut self, key: &[u8], val: &LeafValueOwned) -> bool {
        let vref = match val {
            LeafValueOwned::Inline(v) => LeafValueRef::Inline(v.as_slice()),
            LeafValueOwned::Overflow {
                total_len,
                first_page,
            } => LeafValueRef::Overflow {
                total_len: *total_len,
                first_page: *first_page,
            },
        };
        self.leaf_put_ref(key, vref)
    }

    pub fn leaf_delete(&mut self, key: &[u8]) -> Option<LeafValueOwned> {
        let idx = self.leaf_search(key).ok()?;
        let (_, vref) = self.leaf_entry(idx);
        let removed = match vref {
            LeafValueRef::Inline(b) => LeafValueOwned::Inline(b.to_vec()),
            LeafValueRef::Overflow {
                total_len,
                first_page,
            } => LeafValueOwned::Overflow {
                total_len,
                first_page,
            },
        };
        let n = self.entry_count();
        for i in idx..n - 1 {
            let s = self.slot_offset(i + 1) as u16;
            self.set_slot_offset(i, s);
        }
        self.set_entry_count((n - 1) as u16);
        self.set_free_start((HEADER_SIZE + (n - 1) * 2) as u16);
        Some(removed)
    }

    pub fn leaf_entries_owned(&self) -> Vec<(Vec<u8>, LeafValueOwned)> {
        let n = self.entry_count();
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let (k, v) = self.leaf_entry(i);
            let vo = match v {
                LeafValueRef::Inline(b) => LeafValueOwned::Inline(b.to_vec()),
                LeafValueRef::Overflow {
                    total_len,
                    first_page,
                } => LeafValueOwned::Overflow {
                    total_len,
                    first_page,
                },
            };
            out.push((k.to_vec(), vo));
        }
        out
    }

    pub fn compact_leaf(&mut self) {
        let entries = self.leaf_entries_owned();
        let tx = self.tx_id();
        let mut fresh = Page::new(PageKind::Leaf, tx);
        for (k, v) in &entries {
            let ok = fresh.leaf_put(k, v);
            assert!(ok, "compacted leaf must fit existing entries");
        }
        self.data = fresh.data;
    }

    pub fn rebuild_leaf(tx_id: u64, entries: &[(Vec<u8>, LeafValueOwned)]) -> Self {
        let mut p = Page::new(PageKind::Leaf, tx_id);
        for (k, v) in entries {
            let ok = p.leaf_put(k, v);
            assert!(ok, "rebuild_leaf overflow");
        }
        p
    }

    // ---- Internal cell layout ----
    // [0..2]: key_len (u16)
    // [2..10]: left_child (PageId)
    // [10..10+key_len]: separator key bytes
    // `extra` header field = `rightmost_child` (PageId)

    pub fn internal_entry(&self, idx: usize) -> (&[u8], PageId) {
        debug_assert_eq!(self.kind(), PageKind::Internal);
        let off = self.slot_offset(idx);
        let key_len = u16::from_le_bytes(self.data[off..off + 2].try_into().unwrap()) as usize;
        let child = u64::from_le_bytes(self.data[off + 2..off + 10].try_into().unwrap());
        (&self.data[off + 10..off + 10 + key_len], child)
    }

    pub fn internal_key(&self, idx: usize) -> &[u8] {
        let off = self.slot_offset(idx);
        let key_len = u16::from_le_bytes(self.data[off..off + 2].try_into().unwrap()) as usize;
        &self.data[off + 10..off + 10 + key_len]
    }

    /// Returns child index in `0..=entry_count()` and its `PageId`.
    /// Child `i` contains keys `< key[i]`; child `entry_count()` (`extra`) contains keys `>= key[last]`.
    pub fn internal_find_child(&self, key: &[u8]) -> (usize, PageId) {
        let n = self.entry_count();
        let mut lo = 0usize;
        let mut hi = n;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if Self::cmp_key_fast(key, self.internal_key(mid)) == std::cmp::Ordering::Less {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        (lo, self.internal_child_at(lo))
    }

    pub fn internal_child_at(&self, child_idx: usize) -> PageId {
        let n = self.entry_count();
        if child_idx < n {
            self.internal_entry(child_idx).1
        } else {
            self.extra()
        }
    }

    pub fn internal_set_child_at(&mut self, child_idx: usize, child: PageId) {
        let n = self.entry_count();
        if child_idx < n {
            let off = self.slot_offset(child_idx);
            self.data[off + 2..off + 10].copy_from_slice(&child.to_le_bytes());
        } else {
            self.set_extra(child);
        }
    }

    /// Remove a child and one of the separators next to it.
    pub fn internal_remove_child(&mut self, child_idx: usize) {
        let n = self.entry_count();
        let slot = child_idx.min(n - 1);
        if child_idx == n {
            self.set_extra(self.internal_child_at(slot));
        }
        for i in slot..n - 1 {
            let s = self.slot_offset(i + 1) as u16;
            self.set_slot_offset(i, s);
        }
        self.set_entry_count((n - 1) as u16);
        self.set_free_start((HEADER_SIZE + (n - 1) * 2) as u16);
    }

    /// Bytes taken by the entries of a leaf or internal page, without what [`Self::compact_leaf`]
    /// and [`Self::compact_internal`] get back.
    pub fn used_bytes(&self) -> usize {
        let is_leaf = self.kind() == PageKind::Leaf;
        (0..self.entry_count())
            .map(|i| {
                2 + if is_leaf {
                    let (key, val) = self.leaf_entry(i);
                    Self::leaf_cell_size_ref(key.len(), &val)
                } else {
                    10 + self.internal_key(i).len()
                }
            })
            .sum()
    }

    pub fn internal_entries_owned(&self) -> (Vec<(Vec<u8>, PageId)>, PageId) {
        let n = self.entry_count();
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let (k, c) = self.internal_entry(i);
            out.push((k.to_vec(), c));
        }
        (out, self.extra())
    }

    pub fn internal_insert_at(&mut self, idx: usize, sep_key: &[u8], left_child: PageId) -> bool {
        let cell_size = 10 + sep_key.len();
        if self.free_space() < cell_size + 2 {
            self.compact_internal();
            if self.free_space() < cell_size + 2 {
                return false;
            }
        }
        let new_end = self.free_end() - cell_size as u16;
        self.set_free_end(new_end);
        let off = new_end as usize;
        self.data[off..off + 2].copy_from_slice(&(sep_key.len() as u16).to_le_bytes());
        self.data[off + 2..off + 10].copy_from_slice(&left_child.to_le_bytes());
        self.data[off + 10..off + 10 + sep_key.len()].copy_from_slice(sep_key);

        let n = self.entry_count();
        for i in (idx..n).rev() {
            let s = self.slot_offset(i) as u16;
            self.set_slot_offset(i + 1, s);
        }
        self.set_slot_offset(idx, new_end);
        self.set_entry_count((n + 1) as u16);
        self.set_free_start((HEADER_SIZE + (n + 1) * 2) as u16);
        true
    }

    pub fn compact_internal(&mut self) {
        let (entries, right) = self.internal_entries_owned();
        let tx = self.tx_id();
        let fresh = Page::rebuild_internal(tx, &entries, right);
        self.data = fresh.data;
    }

    pub fn rebuild_internal(tx_id: u64, entries: &[(Vec<u8>, PageId)], rightmost: PageId) -> Self {
        let mut p = Page::new(PageKind::Internal, tx_id);
        p.set_extra(rightmost);
        for (i, (k, c)) in entries.iter().enumerate() {
            let ok = p.internal_insert_at(i, k, *c);
            assert!(ok, "rebuild_internal overflow");
        }
        p
    }

    // ---- Overflow / Meta raw payload pages ----
    pub const OVERFLOW_CAPACITY: usize = PAGE_SIZE - HEADER_SIZE;

    pub fn payload_slice(&self) -> &[u8] {
        let len = self.payload_len().min(Self::OVERFLOW_CAPACITY);
        &self.data[HEADER_SIZE..HEADER_SIZE + len]
    }

    pub fn set_payload(&mut self, bytes: &[u8], next_page: PageId) {
        assert!(bytes.len() <= Self::OVERFLOW_CAPACITY);
        self.set_payload_len(bytes.len());
        self.set_extra(next_page);
        self.data[HEADER_SIZE..HEADER_SIZE + bytes.len()].copy_from_slice(bytes);
    }
}
