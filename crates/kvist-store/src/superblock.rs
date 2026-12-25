use crate::error::{Result, StoreError};
use crate::io::StorageIo;
use crate::page::{PAGE_SIZE, PageId, checksum64};

pub const SUPERBLOCK_MAGIC: [u8; 8] = *b"KVISTDB1";
pub const SUPERBLOCK_VERSION: u32 = 1;
pub const SUPERBLOCK_A_PAGE: PageId = 1;
pub const SUPERBLOCK_B_PAGE: PageId = 2;
pub const FIRST_DATA_PAGE: PageId = 3;

/// Atomic dual-superblock stored at Page 1 and Page 2.
/// Checkpoints alternate between A and B so a crash mid-write never corrupts the last valid commit.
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
        Ok(Self {
            version,
            generation: u64::from_le_bytes(buf[16..24].try_into().unwrap()),
            next_page_id: u64::from_le_bytes(buf[24..32].try_into().unwrap()),
            commit_seq: u64::from_le_bytes(buf[32..40].try_into().unwrap()),
            dag_meta_page: u64::from_le_bytes(buf[40..48].try_into().unwrap()),
            dag_meta_len: u64::from_le_bytes(buf[48..56].try_into().unwrap()),
            wal_checkpoint_lsn: u64::from_le_bytes(buf[56..64].try_into().unwrap()),
        })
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

    /// Load the highest-generation valid superblock from Page 1 or Page 2.
    /// Returns `Ok(None)` if neither superblock exists (fresh database).
    pub fn load_latest(io: &dyn StorageIo) -> Result<Option<Self>> {
        if io.len()? < (SUPERBLOCK_A_PAGE + 1) * PAGE_SIZE as u64 {
            return Ok(None);
        }
        let mut candidates = Vec::new();
        for pid in [SUPERBLOCK_A_PAGE, SUPERBLOCK_B_PAGE] {
            let mut buf = [0u8; PAGE_SIZE];
            let n = io.read_at(pid * PAGE_SIZE as u64, &mut buf)?;
            if n == PAGE_SIZE
                && let Ok(sb) = Self::decode(&buf)
            {
                candidates.push(sb);
            }
        }
        candidates.sort_by_key(|s| s.generation);
        Ok(candidates.pop())
    }
}
