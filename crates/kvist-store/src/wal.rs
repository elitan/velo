use serde::{Deserialize, Serialize};

use crate::dag::{CommitId, MergeStrategy};
use crate::error::{Result, StoreError};
use crate::io::StorageIo;
use crate::page::{checksum64, checksum64_prefix16};

pub const WAL_MAGIC: [u8; 4] = *b"VLWL";
pub const WAL_HEADER_SIZE: usize = 24;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum KvOp {
    Put { key: Vec<u8>, value: Vec<u8> },
    Delete { key: Vec<u8> },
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
            let mut ops = Vec::with_capacity(n);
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
            let mut ops = Vec::with_capacity(n);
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
        other => {
            return Err(StoreError::Serialization(format!(
                "unknown WalOp tag {other}"
            )));
        }
    };
    Ok(op)
}

/// Sequential checksummed Write-Ahead Log with batched group-commit writes.
pub struct Wal {
    next_lsn: u64,
    write_offset: u64,
    prealloc_len: u64,
    encode_buf: Vec<u8>,
}

const WAL_PREALLOC_CHUNK: u64 = 8 * 1024 * 1024; // 8 MB pre-allocated WAL segments

impl Wal {
    pub fn new(next_lsn: u64, write_offset: u64) -> Self {
        Self {
            next_lsn,
            write_offset,
            prealloc_len: write_offset,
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

    /// Ensure physical extents are pre-allocated up to at least `end_offset` (no-op on `SimIo`).
    #[inline]
    pub fn ensure_prealloc(&mut self, io: &dyn StorageIo, end_offset: u64) -> Result<()> {
        if end_offset > self.prealloc_len {
            let chunks = end_offset.div_ceil(WAL_PREALLOC_CHUNK);
            let target = chunks * WAL_PREALLOC_CHUNK;
            io.preallocate(target)?;
            self.prealloc_len = target;
        }
        Ok(())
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
        if sync {
            let _ = self.ensure_prealloc(io, self.write_offset);
        }
        let res = io.write_at(start_off, &tmp);
        self.encode_buf = tmp;
        res?;
        if sync {
            io.sync()?;
        }
        Ok(last_lsn)
    }

    /// Truncate WAL after a successful dual-superblock checkpoint.
    pub fn reset_after_checkpoint(&mut self, io: &dyn StorageIo) -> Result<()> {
        io.truncate(0)?;
        io.sync()?;
        self.write_offset = 0;
        self.prealloc_len = 0;
        Ok(())
    }

    /// Scan all valid records from offset 0, stopping cleanly at any torn/corrupt tail.
    /// Returns `(valid_records, valid_end_offset)`.
    pub fn recover(io: &dyn StorageIo) -> Result<(Vec<WalRecord>, u64)> {
        Self::recover_mode(io, true)
    }

    /// Scan all valid records from offset 0, stopping cleanly at any torn/corrupt tail.
    /// When `truncate_tail` is false (read-only open), leaves trailing bytes untouched.
    pub fn recover_mode(io: &dyn StorageIo, truncate_tail: bool) -> Result<(Vec<WalRecord>, u64)> {
        let total_len = io.len()?;
        let mut records = Vec::new();
        let mut off = 0u64;
        let mut hdr = [0u8; WAL_HEADER_SIZE];

        while off + WAL_HEADER_SIZE as u64 <= total_len {
            let n = io.read_at(off, &mut hdr)?;
            if n < WAL_HEADER_SIZE || hdr[0..4] != WAL_MAGIC {
                break;
            }
            let payload_len = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
            let lsn = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
            let stored_csum = u64::from_le_bytes(hdr[16..24].try_into().unwrap());

            if off + WAL_HEADER_SIZE as u64 + payload_len as u64 > total_len {
                // Torn tail record — stop cleanly.
                break;
            }
            let mut payload = vec![0u8; payload_len];
            let pn = io.read_at(off + WAL_HEADER_SIZE as u64, &mut payload)?;
            if pn < payload_len {
                break;
            }

            let mut csum_input = Vec::with_capacity(16 + payload_len);
            csum_input.extend_from_slice(&hdr[0..16]);
            csum_input.extend_from_slice(&payload);
            if checksum64(&csum_input) != stored_csum {
                // Corrupt/torn tail record — stop cleanly.
                break;
            }

            let Ok(op) = decode_wal_op(&payload) else {
                break;
            };
            records.push(WalRecord { lsn, op });
            off += WAL_HEADER_SIZE as u64 + payload_len as u64;
        }

        // Truncate any torn bytes beyond the last valid record so future appends stay aligned.
        if truncate_tail && off < total_len {
            io.truncate(off)?;
            io.sync()?;
        }

        Ok((records, off))
    }
}
