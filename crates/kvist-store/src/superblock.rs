use crate::error::{Result, StoreError};
use crate::io::StorageIo;
use crate::page::{MAX_PAGE_ID, PAGE_SIZE, PageId, checksum64};

pub const SUPERBLOCK_MAGIC: [u8; 8] = *b"KVISTDB1";
pub const SUPERBLOCK_VERSION: u32 = 1;
pub const SUPERBLOCK_A_PAGE: PageId = 1;
pub const SUPERBLOCK_B_PAGE: PageId = 2;
pub const FIRST_DATA_PAGE: PageId = 3;

/// Counters never get this high. Leaves room to count on without an overflow.
const MAX_COUNTER: u64 = 1 << 62;

/// Atomic dual-superblock stored at Page 1 and Page 2.
/// Checkpoints alternate between A and B so a crash mid-write never corrupts the last valid commit.
/// Once a checkpoint is durable, it overwrites the other one as well: see [`Self::write_copy_to`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Superblock {
    pub version: u32,
    pub generation: u64,
    pub next_page_id: PageId,
    pub commit_seq: u64,
    pub dag_meta_page: PageId,
    pub dag_meta_len: u64,
    pub wal_checkpoint_lsn: u64,
}

impl Superblock {
    pub fn initial() -> Self {
        Self {
            version: SUPERBLOCK_VERSION,
            generation: 0,
            next_page_id: FIRST_DATA_PAGE,
            commit_seq: 0,
            dag_meta_page: 0,
            dag_meta_len: 0,
            wal_checkpoint_lsn: 0,
        }
    }

    pub fn encode(&self) -> [u8; PAGE_SIZE] {
        let mut buf = [0u8; PAGE_SIZE];
        buf[0..8].copy_from_slice(&SUPERBLOCK_MAGIC);
        buf[8..12].copy_from_slice(&self.version.to_le_bytes());
        buf[16..24].copy_from_slice(&self.generation.to_le_bytes());
        buf[24..32].copy_from_slice(&self.next_page_id.to_le_bytes());
        buf[32..40].copy_from_slice(&self.commit_seq.to_le_bytes());
        buf[40..48].copy_from_slice(&self.dag_meta_page.to_le_bytes());
        buf[48..56].copy_from_slice(&self.dag_meta_len.to_le_bytes());
        buf[56..64].copy_from_slice(&self.wal_checkpoint_lsn.to_le_bytes());
        let csum = checksum64(&buf[0..64]);
        buf[64..72].copy_from_slice(&csum.to_le_bytes());
        buf
    }

    pub fn decode(buf: &[u8; PAGE_SIZE]) -> Result<Self> {
        if buf[0..8] != SUPERBLOCK_MAGIC {
            return Err(StoreError::CorruptSuperblock("invalid magic".into()));
        }
        let version = u32::from_le_bytes(buf[8..12].try_into().unwrap());
        if version != SUPERBLOCK_VERSION {
            return Err(StoreError::CorruptSuperblock(format!(
                "unsupported version {version}"
            )));
        }
        let stored_csum = u64::from_le_bytes(buf[64..72].try_into().unwrap());
        let computed = checksum64(&buf[0..64]);
        if stored_csum != computed {
            return Err(StoreError::CorruptSuperblock("checksum mismatch".into()));
        }
        let sb = Self {
            version,
            generation: u64::from_le_bytes(buf[16..24].try_into().unwrap()),
            next_page_id: u64::from_le_bytes(buf[24..32].try_into().unwrap()),
            commit_seq: u64::from_le_bytes(buf[32..40].try_into().unwrap()),
            dag_meta_page: u64::from_le_bytes(buf[40..48].try_into().unwrap()),
            dag_meta_len: u64::from_le_bytes(buf[48..56].try_into().unwrap()),
            wal_checkpoint_lsn: u64::from_le_bytes(buf[56..64].try_into().unwrap()),
        };
        let pages = FIRST_DATA_PAGE..sb.next_page_id;
        let counters = [sb.generation, sb.commit_seq, sb.wal_checkpoint_lsn];
        if !(FIRST_DATA_PAGE..=MAX_PAGE_ID).contains(&sb.next_page_id)
            || counters.iter().any(|&c| c > MAX_COUNTER)
            || (sb.dag_meta_page != 0 && !pages.contains(&sb.dag_meta_page))
        {
            return Err(StoreError::CorruptSuperblock(format!(
                "impossible values: {sb:?}"
            )));
        }
        Ok(sb)
    }

    pub fn slot_page_id(&self) -> PageId {
        if self.generation.is_multiple_of(2) {
            SUPERBLOCK_A_PAGE
        } else {
            SUPERBLOCK_B_PAGE
        }
    }

    pub fn write_to(&self, io: &dyn StorageIo) -> Result<()> {
        let encoded = self.encode();
        io.write_at(self.slot_page_id() * PAGE_SIZE as u64, &encoded)
    }

    /// Replace the older superblock too. Call this once this one is durable, but before the WAL
    /// starts over: from then on, the older one lacks the commits in between, so falling back to
    /// it if this one gets damaged would lose them.
    pub fn write_copy_to(&self, io: &dyn StorageIo) -> Result<()> {
        let other = SUPERBLOCK_A_PAGE + SUPERBLOCK_B_PAGE - self.slot_page_id();
        io.write_at(other * PAGE_SIZE as u64, &self.encode())
    }

    /// Load the highest-generation valid superblock from Page 1 or Page 2.
    /// Returns `Ok(None)` only for a fresh database. Damaged or newer-format superblocks are an
    /// error: treating them as "fresh" would overwrite existing data.
    pub fn load_latest(io: &dyn StorageIo) -> Result<Option<Self>> {
        if io.len()? < (SUPERBLOCK_A_PAGE + 1) * PAGE_SIZE as u64 {
            return Ok(None);
        }
        let mut candidates = Vec::new();
        let mut slot_a_written = false;
        for pid in [SUPERBLOCK_A_PAGE, SUPERBLOCK_B_PAGE] {
            let mut buf = [0u8; PAGE_SIZE];
            let n = io.read_at(pid * PAGE_SIZE as u64, &mut buf)?;
            // The first checkpoint ever writes slot B, so a torn slot B with an all-zero slot A
            // is still a fresh database.
            if pid == SUPERBLOCK_A_PAGE {
                slot_a_written = buf.iter().any(|&b| b != 0);
            }
            if n < PAGE_SIZE {
                continue;
            }
            match Self::decode(&buf) {
                Ok(sb) => candidates.push(sb),
                Err(e) if Self::is_intact(&buf) => return Err(e),
                Err(_) => {}
            }
        }
        if candidates.is_empty() && slot_a_written {
            return Err(StoreError::CorruptSuperblock(
                "no valid superblock found in a non-empty data file".into(),
            ));
        }
        candidates.sort_by_key(|s| s.generation);
        Ok(candidates.pop())
    }

    /// Magic and checksum match, i.e. the page was fully written (possibly by a newer version).
    fn is_intact(buf: &[u8; PAGE_SIZE]) -> bool {
        buf[0..8] == SUPERBLOCK_MAGIC
            && u64::from_le_bytes(buf[64..72].try_into().unwrap()) == checksum64(&buf[0..64])
    }
}
