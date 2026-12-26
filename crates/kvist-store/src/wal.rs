use serde::{Deserialize, Serialize};

use crate::dag::{CommitId, MergeStrategy};
use crate::error::{Result, StoreError};
use crate::io::StorageIo;
use crate::page::checksum64_prefix16;

pub const WAL_MAGIC: [u8; 4] = *b"VLWL";
pub const WAL_HEADER_SIZE: usize = 24;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum KvOp {
    Put { key: Vec<u8>, value: Vec<u8> },
    Delete { key: Vec<u8> },
}

impl KvOp {
    pub fn key(&self) -> &[u8] {
        match self {
            Self::Put { key, .. } | Self::Delete { key } => key,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WalOp {
    CommitBatch {
        branch: String,
        ops: Vec<KvOp>,
        timestamp_ms: u64,
        message: String,
    },
    CreateBranch {
        name: String,
        from_commit: CommitId,
        timestamp_ms: u64,
    },
    DeleteBranch {
        name: String,
    },
    ResetBranch {
        name: String,
        to_commit: CommitId,
    },
    CreateSnapshot {
        name: String,
        commit: CommitId,
        timestamp_ms: u64,
    },
    DeleteSnapshot {
        name: String,
    },
    RestoreSnapshot {
        snapshot: String,
        target_branch: String,
    },
    MergeBranch {
        source: String,
        target: String,
        strategy: MergeStrategy,
        timestamp_ms: u64,
    },
    CommitMergeBatch {
        branch: String,
        second_parent: CommitId,
        ops: Vec<KvOp>,
        timestamp_ms: u64,
        message: String,
    },
    PublishBranchRoot {
        target: String,
        source: String,
        create_target: bool,
        keep_parent: bool,
        timestamp_ms: u64,
        message: String,
    },
    /// Give a branch the content that `commit` has, as a new commit on top of its history.
    RestoreCommit {
        branch: String,
        commit: CommitId,
        timestamp_ms: u64,
        message: String,
    },
}

#[derive(Debug, Clone)]
pub struct WalRecord {
    pub lsn: u64,
    pub op: WalOp,
}

/// Binary codec for `WalOp` (compact, zero external serializer needed beyond our own framing).
fn encode_bytes(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
    out.extend_from_slice(b);
}

fn encode_str(out: &mut Vec<u8>, s: &str) {
    encode_bytes(out, s.as_bytes());
}

fn decode_u8(src: &[u8], pos: &mut usize) -> Result<u8> {
    if *pos + 1 > src.len() {
        return Err(StoreError::Serialization(
            "unexpected EOF reading u8".into(),
        ));
    }
    let v = src[*pos];
    *pos += 1;
    Ok(v)
}

fn decode_u32(src: &[u8], pos: &mut usize) -> Result<u32> {
    if *pos + 4 > src.len() {
        return Err(StoreError::Serialization(
            "unexpected EOF reading u32".into(),
        ));
    }
    let v = u32::from_le_bytes(src[*pos..*pos + 4].try_into().unwrap());
    *pos += 4;
    Ok(v)
}

fn decode_u64(src: &[u8], pos: &mut usize) -> Result<u64> {
    if *pos + 8 > src.len() {
        return Err(StoreError::Serialization(
            "unexpected EOF reading u64".into(),
        ));
    }
    let v = u64::from_le_bytes(src[*pos..*pos + 8].try_into().unwrap());
    *pos += 8;
    Ok(v)
}

fn decode_bytes(src: &[u8], pos: &mut usize) -> Result<Vec<u8>> {
    let len = decode_u32(src, pos)? as usize;
    if *pos + len > src.len() {
        return Err(StoreError::Serialization(
            "unexpected EOF reading bytes".into(),
        ));
    }
    let v = src[*pos..*pos + len].to_vec();
    *pos += len;
    Ok(v)
}

fn decode_str(src: &[u8], pos: &mut usize) -> Result<String> {
    let b = decode_bytes(src, pos)?;
    String::from_utf8(b).map_err(|e| StoreError::Serialization(e.to_string()))
}

pub fn encode_wal_op_into(op: &WalOp, out: &mut Vec<u8>) {
    match op {
        WalOp::CommitBatch {
            branch,
            ops,
            timestamp_ms,
            message,
        } => {
            out.push(1);
            encode_str(out, branch);
            out.extend_from_slice(&timestamp_ms.to_le_bytes());
            encode_str(out, message);
            out.extend_from_slice(&(ops.len() as u32).to_le_bytes());
            for kv in ops {
                match kv {
                    KvOp::Put { key, value } => {
                        out.push(1);
                        encode_bytes(out, key);
                        encode_bytes(out, value);
                    }
                    KvOp::Delete { key } => {
                        out.push(2);
                        encode_bytes(out, key);
                    }
                }
            }
        }
        WalOp::CreateBranch {
            name,
            from_commit,
            timestamp_ms,
        } => {
            out.push(2);
            encode_str(out, name);
            out.extend_from_slice(&from_commit.0.to_le_bytes());
            out.extend_from_slice(&timestamp_ms.to_le_bytes());
        }
        WalOp::DeleteBranch { name } => {
            out.push(3);
            encode_str(out, name);
        }
        WalOp::ResetBranch { name, to_commit } => {
            out.push(4);
            encode_str(out, name);
            out.extend_from_slice(&to_commit.0.to_le_bytes());
        }
        WalOp::CreateSnapshot {
            name,
            commit,
            timestamp_ms,
        } => {
            out.push(5);
            encode_str(out, name);
            out.extend_from_slice(&commit.0.to_le_bytes());
            out.extend_from_slice(&timestamp_ms.to_le_bytes());
        }
        WalOp::DeleteSnapshot { name } => {
            out.push(6);
            encode_str(out, name);
        }
        WalOp::RestoreSnapshot {
            snapshot,
            target_branch,
        } => {
            out.push(7);
            encode_str(out, snapshot);
            encode_str(out, target_branch);
        }
        WalOp::MergeBranch {
            source,
            target,
            strategy,
            timestamp_ms,
        } => {
            out.push(8);
            encode_str(out, source);
            encode_str(out, target);
            let s = match strategy {
                MergeStrategy::AbortOnConflict => 0u8,
                MergeStrategy::SourceWins => 1u8,
                MergeStrategy::TargetWins => 2u8,
            };
            out.push(s);
            out.extend_from_slice(&timestamp_ms.to_le_bytes());
        }
        WalOp::CommitMergeBatch {
            branch,
            second_parent,
            ops,
            timestamp_ms,
            message,
        } => {
            out.push(9);
            encode_str(out, branch);
            out.extend_from_slice(&second_parent.0.to_le_bytes());
            out.extend_from_slice(&timestamp_ms.to_le_bytes());
            encode_str(out, message);
            out.extend_from_slice(&(ops.len() as u32).to_le_bytes());
            for kv in ops {
                match kv {
                    KvOp::Put { key, value } => {
                        out.push(1);
                        encode_bytes(out, key);
                        encode_bytes(out, value);
                    }
                    KvOp::Delete { key } => {
                        out.push(2);
                        encode_bytes(out, key);
                    }
                }
            }
        }
        WalOp::PublishBranchRoot {
            target,
            source,
            create_target,
            keep_parent,
            timestamp_ms,
            message,
        } => {
            out.push(10);
            encode_str(out, target);
            encode_str(out, source);
            out.push(u8::from(*create_target));
            out.push(u8::from(*keep_parent));
            out.extend_from_slice(&timestamp_ms.to_le_bytes());
            encode_str(out, message);
        }
        WalOp::RestoreCommit {
            branch,
            commit,
            timestamp_ms,
            message,
        } => {
            out.push(11);
            encode_str(out, branch);
            out.extend_from_slice(&commit.0.to_le_bytes());
            out.extend_from_slice(&timestamp_ms.to_le_bytes());
            encode_str(out, message);
        }
    }
}

pub fn encode_wal_op(op: &WalOp) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    encode_wal_op_into(op, &mut out);
    out
}

pub fn decode_wal_op(src: &[u8]) -> Result<WalOp> {
    let mut pos = 0;
    let tag = decode_u8(src, &mut pos)?;
    let op = match tag {
        1 => {
            let branch = decode_str(src, &mut pos)?;
            let timestamp_ms = decode_u64(src, &mut pos)?;
            let message = decode_str(src, &mut pos)?;
            let n = decode_u32(src, &mut pos)? as usize;
            let mut ops = Vec::with_capacity(n.min(src.len()));
            for _ in 0..n {
                match decode_u8(src, &mut pos)? {
                    1 => {
                        let key = decode_bytes(src, &mut pos)?;
                        let value = decode_bytes(src, &mut pos)?;
                        ops.push(KvOp::Put { key, value });
                    }
                    2 => {
                        let key = decode_bytes(src, &mut pos)?;
                        ops.push(KvOp::Delete { key });
                    }
                    other => {
                        return Err(StoreError::Serialization(format!(
                            "unknown KvOp tag {other}"
                        )));
                    }
                }
            }
            WalOp::CommitBatch {
                branch,
                ops,
                timestamp_ms,
                message,
            }
        }
        2 => WalOp::CreateBranch {
            name: decode_str(src, &mut pos)?,
            from_commit: CommitId(decode_u64(src, &mut pos)?),
            timestamp_ms: decode_u64(src, &mut pos)?,
        },
        3 => WalOp::DeleteBranch {
            name: decode_str(src, &mut pos)?,
        },
        4 => WalOp::ResetBranch {
            name: decode_str(src, &mut pos)?,
            to_commit: CommitId(decode_u64(src, &mut pos)?),
        },
        5 => WalOp::CreateSnapshot {
            name: decode_str(src, &mut pos)?,
            commit: CommitId(decode_u64(src, &mut pos)?),
            timestamp_ms: decode_u64(src, &mut pos)?,
        },
        6 => WalOp::DeleteSnapshot {
            name: decode_str(src, &mut pos)?,
        },
        7 => WalOp::RestoreSnapshot {
            snapshot: decode_str(src, &mut pos)?,
            target_branch: decode_str(src, &mut pos)?,
        },
        8 => {
            let source = decode_str(src, &mut pos)?;
            let target = decode_str(src, &mut pos)?;
            let strategy = match decode_u8(src, &mut pos)? {
                0 => MergeStrategy::AbortOnConflict,
                1 => MergeStrategy::SourceWins,
                2 => MergeStrategy::TargetWins,
                other => {
                    return Err(StoreError::Serialization(format!(
                        "unknown MergeStrategy {other}"
                    )));
                }
            };
            let timestamp_ms = decode_u64(src, &mut pos)?;
            WalOp::MergeBranch {
                source,
                target,
                strategy,
                timestamp_ms,
            }
        }
        9 => {
            let branch = decode_str(src, &mut pos)?;
            let second_parent = CommitId(decode_u64(src, &mut pos)?);
            let timestamp_ms = decode_u64(src, &mut pos)?;
            let message = decode_str(src, &mut pos)?;
            let n = decode_u32(src, &mut pos)? as usize;
            let mut ops = Vec::with_capacity(n.min(src.len()));
            for _ in 0..n {
                match decode_u8(src, &mut pos)? {
                    1 => {
                        let key = decode_bytes(src, &mut pos)?;
                        let value = decode_bytes(src, &mut pos)?;
                        ops.push(KvOp::Put { key, value });
                    }
                    2 => {
                        let key = decode_bytes(src, &mut pos)?;
                        ops.push(KvOp::Delete { key });
                    }
                    other => {
                        return Err(StoreError::Serialization(format!(
                            "unknown KvOp tag {other}"
                        )));
                    }
                }
            }
            WalOp::CommitMergeBatch {
                branch,
                second_parent,
                ops,
                timestamp_ms,
                message,
            }
        }
        10 => WalOp::PublishBranchRoot {
            target: decode_str(src, &mut pos)?,
            source: decode_str(src, &mut pos)?,
            create_target: decode_u8(src, &mut pos)? != 0,
            keep_parent: decode_u8(src, &mut pos)? != 0,
            timestamp_ms: decode_u64(src, &mut pos)?,
            message: decode_str(src, &mut pos)?,
        },
        11 => WalOp::RestoreCommit {
            branch: decode_str(src, &mut pos)?,
            commit: CommitId(decode_u64(src, &mut pos)?),
            timestamp_ms: decode_u64(src, &mut pos)?,
            message: decode_str(src, &mut pos)?,
        },
        other => {
            return Err(StoreError::Serialization(format!(
                "unknown WalOp tag {other}"
            )));
        }
    };
    if pos < src.len() {
        return Err(StoreError::Serialization(format!(
            "{} unknown bytes after a WalOp",
            src.len() - pos
        )));
    }
    Ok(op)
}

/// The WAL file grows in steps of this size, so that most syncs need not update its size on disk.
pub(crate) const WAL_GROW_BYTES: u64 = 8 * 1024 * 1024;

/// A checkpoint keeps this much of the file for the next records and gives the rest back.
const WAL_RECYCLE_BYTES: u64 = 2 * WAL_GROW_BYTES;

/// Sequential checksummed Write-Ahead Log with batched group-commit writes.
///
/// A checkpoint does not empty the file: the next records overwrite the old ones. LSNs never
/// repeat, so [`WalReader`] can tell what is left of the old ones by their LSN.
pub struct Wal {
    next_lsn: u64,
    write_offset: u64,
    encode_buf: Vec<u8>,
}

impl Wal {
    pub fn new(next_lsn: u64, write_offset: u64) -> Self {
        Self {
            next_lsn,
            write_offset,
            encode_buf: Vec::with_capacity(4096),
        }
    }

    pub fn current_lsn(&self) -> u64 {
        self.next_lsn.saturating_sub(1)
    }

    pub fn write_offset(&self) -> u64 {
        self.write_offset
    }

    /// Verify that `op`'s encoded WAL payload and all length-prefixed fields fit in `u32::MAX`.
    pub fn check_wal_op_size(op: &WalOp) -> Result<()> {
        let add = |acc: u64, n: usize| -> Result<u64> {
            let next = acc.saturating_add(n as u64);
            if next > u32::MAX as u64 {
                return Err(StoreError::Serialization(
                    "WAL commit batch exceeds 4 GiB limit".into(),
                ));
            }
            Ok(next)
        };
        let check_len = |n: usize| -> Result<()> {
            if u32::try_from(n).is_err() {
                return Err(StoreError::Serialization(
                    "WAL field exceeds 4 GiB limit".into(),
                ));
            }
            Ok(())
        };
        let mut len = 1u64; // tag
        match op {
            WalOp::CommitBatch {
                branch,
                ops,
                message,
                ..
            } => {
                check_len(branch.len())?;
                check_len(message.len())?;
                check_len(ops.len())?;
                len = add(len, 4 + branch.len() + 8 + 4 + message.len() + 4)?;
                for kv in ops {
                    match kv {
                        KvOp::Put { key, value } => {
                            check_len(key.len())?;
                            check_len(value.len())?;
                            len = add(len, 1 + 4 + key.len() + 4 + value.len())?;
                        }
                        KvOp::Delete { key } => {
                            check_len(key.len())?;
                            len = add(len, 1 + 4 + key.len())?;
                        }
                    }
                }
            }
            WalOp::CommitMergeBatch {
                branch,
                ops,
                message,
                ..
            } => {
                check_len(branch.len())?;
                check_len(message.len())?;
                check_len(ops.len())?;
                len = add(len, 4 + branch.len() + 8 + 8 + 4 + message.len() + 4)?;
                for kv in ops {
                    match kv {
                        KvOp::Put { key, value } => {
                            check_len(key.len())?;
                            check_len(value.len())?;
                            len = add(len, 1 + 4 + key.len() + 4 + value.len())?;
                        }
                        KvOp::Delete { key } => {
                            check_len(key.len())?;
                            len = add(len, 1 + 4 + key.len())?;
                        }
                    }
                }
            }
            WalOp::CreateBranch { name, .. } | WalOp::CreateSnapshot { name, .. } => {
                check_len(name.len())?;
                let _ = add(len, 4 + name.len() + 16)?;
            }
            WalOp::DeleteBranch { name } | WalOp::DeleteSnapshot { name } => {
                check_len(name.len())?;
                let _ = add(len, 4 + name.len())?;
            }
            WalOp::ResetBranch { name, .. } => {
                check_len(name.len())?;
                let _ = add(len, 4 + name.len() + 8)?;
            }
            WalOp::RestoreSnapshot {
                snapshot,
                target_branch,
            } => {
                check_len(snapshot.len())?;
                check_len(target_branch.len())?;
                let _ = add(len, 4 + snapshot.len() + 4 + target_branch.len())?;
            }
            WalOp::MergeBranch { source, target, .. } => {
                check_len(source.len())?;
                check_len(target.len())?;
                let _ = add(len, 4 + source.len() + 4 + target.len() + 9)?;
            }
            WalOp::PublishBranchRoot {
                target,
                source,
                message,
                ..
            } => {
                check_len(target.len())?;
                check_len(source.len())?;
                check_len(message.len())?;
                let _ = add(
                    len,
                    4 + target.len() + 4 + source.len() + 10 + 4 + message.len(),
                )?;
            }
            WalOp::RestoreCommit {
                branch, message, ..
            } => {
                check_len(branch.len())?;
                check_len(message.len())?;
                let _ = add(len, 4 + branch.len() + 16 + 4 + message.len())?;
            }
        }
        Ok(())
    }

    /// Encode a single `WalOp` frame directly into `out`, advancing `next_lsn` and `write_offset`.
    /// Returns `(lsn, start_offset_in_file)`. Used by pipelined group-commit batching!
    #[inline]
    pub fn encode_op_into(&mut self, op: &WalOp, out: &mut Vec<u8>) -> Result<(u64, u64)> {
        Self::check_wal_op_size(op)?;
        let lsn = self.next_lsn;
        let file_off = self.write_offset;

        let hdr_start = out.len();
        out.resize(hdr_start + WAL_HEADER_SIZE, 0);
        let payload_start = out.len();
        encode_wal_op_into(op, out);
        let payload_len = out.len() - payload_start;
        let Ok(payload_u32) = u32::try_from(payload_len) else {
            out.truncate(hdr_start);
            return Err(StoreError::Serialization(
                "WAL record payload exceeds 4 GiB limit".into(),
            ));
        };

        let mut hdr16 = [0u8; 16];
        hdr16[0..4].copy_from_slice(&WAL_MAGIC);
        hdr16[4..8].copy_from_slice(&payload_u32.to_le_bytes());
        hdr16[8..16].copy_from_slice(&lsn.to_le_bytes());
        let csum = checksum64_prefix16(&hdr16, &out[payload_start..]);

        out[hdr_start..hdr_start + 16].copy_from_slice(&hdr16);
        out[hdr_start + 16..hdr_start + 24].copy_from_slice(&csum.to_le_bytes());

        self.next_lsn += 1;
        self.write_offset += (WAL_HEADER_SIZE + payload_len) as u64;
        Ok((lsn, file_off))
    }

    /// Append a batch of operations (group commit) in a single sequential write + optional sync,
    /// reusing `self.encode_buf` with zero per-commit heap allocations.
    pub fn append_batch(&mut self, io: &dyn StorageIo, ops: &[WalOp], sync: bool) -> Result<u64> {
        if ops.is_empty() {
            return Ok(self.current_lsn());
        }
        self.encode_buf.clear();
        let start_off = self.write_offset;
        let mut last_lsn = self.current_lsn();
        let mut tmp = std::mem::take(&mut self.encode_buf);
        for op in ops {
            let (lsn, _) = self.encode_op_into(op, &mut tmp)?;
            last_lsn = lsn;
        }
        let res = io.write_at(start_off, &tmp);
        self.encode_buf = tmp;
        res?;
        if sync {
            io.sync()?;
        }
        Ok(last_lsn)
    }

    /// Start over at the beginning of the file, after a checkpoint that includes all records.
    pub fn reset_after_checkpoint(&mut self, io: &dyn StorageIo) -> Result<()> {
        if self.write_offset == 0 {
            return Ok(());
        }
        if io.len()? > WAL_RECYCLE_BYTES {
            io.truncate(WAL_RECYCLE_BYTES)?;
        }
        // Only marks the log as empty. If this gets lost, the old records are still recognized as
        // part of the checkpoint.
        io.write_at(0, &[0; WAL_HEADER_SIZE])?;
        io.sync()?;
        self.write_offset = 0;
        Ok(())
    }

    /// No records at the start of the file, i.e. nothing that is missing in the last checkpoint.
    pub fn is_blank(io: &dyn StorageIo) -> Result<bool> {
        let mut magic = [0u8; 4];
        Ok(io.read_at(0, &mut magic)? < magic.len() || magic != WAL_MAGIC)
    }
}

/// Reads this much at a time, or one record if that is larger.
const READ_CHUNK: usize = 256 * 1024;

/// Reads the records of a WAL file in order, without holding more than a chunk of it in memory.
///
/// The log ends at the first record that is torn, damaged, or does not have the expected LSN. The
/// latter is left over from before a checkpoint.
pub struct WalReader<'a> {
    io: &'a dyn StorageIo,
    file_len: u64,
    checkpoint_lsn: u64,
    last_lsn: Option<u64>,
    /// End of the last valid record.
    end: u64,
    /// Part of the file, starting at `buf_at`.
    buf: Vec<u8>,
    buf_at: u64,
}

impl<'a> WalReader<'a> {
    /// `checkpoint_lsn` is the last LSN that the data file includes.
    pub fn new(io: &'a dyn StorageIo, checkpoint_lsn: u64) -> Result<Self> {
        Ok(Self {
            io,
            file_len: io.len()?,
            checkpoint_lsn,
            last_lsn: None,
            end: 0,
            buf: Vec::new(),
            buf_at: 0,
        })
    }

    /// LSN of the last record that was read.
    pub fn last_lsn(&self) -> Option<u64> {
        self.last_lsn
    }

    /// The next record, also if the checkpoint already includes it. `None` at the end of the log.
    ///
    /// A complete record that this version cannot read comes from a newer one. That is an error,
    /// as the log would otherwise be cut off there, unless the checkpoint includes it.
    pub fn next_record(&mut self) -> Result<Option<WalRecord>> {
        loop {
            let Some(hdr) = self.peek(WAL_HEADER_SIZE)? else {
                return Ok(None);
            };
            if hdr[0..4] != WAL_MAGIC {
                return Ok(None);
            }
            let hdr16: [u8; 16] = hdr[0..16].try_into().unwrap();
            let payload_len = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
            let lsn = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
            let stored_csum = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
            if !self.is_next(lsn) {
                return Ok(None);
            }
            let Some(record) = self.peek(WAL_HEADER_SIZE + payload_len)? else {
                return Ok(None);
            };
            let payload = &record[WAL_HEADER_SIZE..];
            if checksum64_prefix16(&hdr16, payload) != stored_csum {
                return Ok(None);
            }
            let op = decode_wal_op(payload);
            let offset = self.end;
            self.end += (WAL_HEADER_SIZE + payload_len) as u64;
            self.last_lsn = Some(lsn);
            match op {
                Ok(op) => return Ok(Some(WalRecord { lsn, op })),
                Err(_) if lsn <= self.checkpoint_lsn => {}
                Err(e) => {
                    return Err(StoreError::CorruptWal {
                        offset,
                        reason: format!("cannot read record {lsn}, maybe of a newer version: {e}"),
                    });
                }
            }
        }
    }

    fn is_next(&self, lsn: u64) -> bool {
        match self.last_lsn {
            None => true,
            // Older versions went on after the old records if they crashed during a checkpoint,
            // even if the last ones before it never got to the disk. So there may be gaps, but only
            // of records that a checkpoint includes.
            Some(last) => lsn == last + 1 || (lsn > last && lsn <= self.checkpoint_lsn + 1),
        }
    }

    /// The `len` bytes after the last valid record. `None` if the file ends before.
    fn peek(&mut self, len: usize) -> Result<Option<&[u8]>> {
        let in_file = self.file_len.saturating_sub(self.end);
        if (len as u64) > in_file {
            return Ok(None);
        }
        let start = ((self.end - self.buf_at) as usize).min(self.buf.len());
        if self.buf.len() - start >= len {
            return Ok(Some(&self.buf[start..start + len]));
        }
        self.buf.drain(..start);
        self.buf_at = self.end;
        let kept = self.buf.len();
        let want = len.max((READ_CHUNK as u64).min(in_file) as usize);
        // Let go of the memory of a huge record.
        self.buf.shrink_to(want);
        self.buf.resize(want, 0);
        let n = self
            .io
            .read_at(self.end + kept as u64, &mut self.buf[kept..])?;
        self.buf.truncate(kept + n);
        Ok(self.buf.get(..len))
    }

    /// The log to continue with once all records were read. Unless the file is `read_only`, cuts
    /// off everything after the last one: a lost record must not come back after new ones.
    pub fn into_wal(mut self, read_only: bool) -> Result<Wal> {
        let last_lsn = self.last_lsn.unwrap_or(0).max(self.checkpoint_lsn);
        // Start over if the checkpoint includes everything.
        let end = if last_lsn > self.checkpoint_lsn {
            self.end
        } else {
            0
        };
        if !read_only && self.file_len > 0 {
            // The last process may have died before it synced these records, or after a sync
            // failed: a later sync does not write such data again. Once clients see the records,
            // they must stay.
            self.buf.resize(READ_CHUNK, 0);
            for at in (0..end).step_by(READ_CHUNK) {
                let chunk = &mut self.buf[..READ_CHUNK.min((end - at) as usize)];
                if self.io.read_at(at, chunk)? < chunk.len() {
                    return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
                }
                self.io.write_at(at, chunk)?;
            }
            if end < self.file_len {
                self.io.truncate(end)?;
            }
            self.io.sync()?;
        }
        Ok(Wal::new(last_lsn + 1, end))
    }
}
