//! DuckDB-style Vectorized HTAP Execution Engine (1,024-row columnar `DataChunk`s).
//!
//! Used by the planner for analytical scans, aggregations (`GROUP BY` / `SUM` / `COUNT` / `AVG`
//! / `MIN` / `MAX` / `ARRAY_AGG` / `STRING_AGG`), and Hash Joins — delivering tight-loop CPU
//! efficiency over the exact same CoW B+Tree snapshots as the OLTP fast path!

use std::collections::{HashMap, HashSet};

use crate::error::SqlResult;
use crate::interrupt::Interrupt;
use crate::types::{DataType, Value};

pub const CHUNK_SIZE: usize = 1024;

/// Typed columnar vector for cache-friendly vectorized execution.
#[derive(Debug, Clone)]
pub enum ColumnVector {
    Int64 { data: Vec<i64>, nulls: Vec<bool> },
    Float64 { data: Vec<f64>, nulls: Vec<bool> },
    Bool { data: Vec<bool>, nulls: Vec<bool> },
    Text { data: Vec<String>, nulls: Vec<bool> },
    Generic(Vec<Value>),
}

impl ColumnVector {
    pub fn from_rows(rows: &[Vec<Value>], col_idx: usize, hint: &DataType) -> Self {
        let n = rows.len();
        match hint {
            DataType::Int2 | DataType::Int4 | DataType::Int8 => {
                let mut data = Vec::with_capacity(n);
                let mut nulls = Vec::with_capacity(n);
                for r in rows {
                    match r.get(col_idx) {
                        Some(Value::Int64(i)) => {
                            data.push(*i);
                            nulls.push(false);
                        }
                        _ => {
                            data.push(0);
                            nulls.push(true);
                        }
                    }
                }
                Self::Int64 { data, nulls }
            }
            DataType::Float4 | DataType::Float8 | DataType::Numeric => {
                let mut data = Vec::with_capacity(n);
                let mut nulls = Vec::with_capacity(n);
                for r in rows {
                    match r.get(col_idx) {
                        Some(Value::Float64(f)) => {
                            data.push(*f);
                            nulls.push(false);
                        }
                        Some(Value::Int64(i)) => {
                            data.push(*i as f64);
                            nulls.push(false);
                        }
                        _ => {
                            data.push(0.0);
                            nulls.push(true);
                        }
                    }
                }
                Self::Float64 { data, nulls }
            }
            DataType::Bool => {
                let mut data = Vec::with_capacity(n);
                let mut nulls = Vec::with_capacity(n);
                for r in rows {
                    match r.get(col_idx) {
                        Some(Value::Bool(b)) => {
                            data.push(*b);
                            nulls.push(false);
                        }
                        _ => {
                            data.push(false);
                            nulls.push(true);
                        }
                    }
                }
                Self::Bool { data, nulls }
            }
            DataType::Text => {
                let mut data = Vec::with_capacity(n);
                let mut nulls = Vec::with_capacity(n);
                for r in rows {
                    match r.get(col_idx) {
                        Some(Value::Text(s)) => {
                            data.push(s.clone());
                            nulls.push(false);
                        }
                        _ => {
                            data.push(String::new());
                            nulls.push(true);
                        }
                    }
                }
                Self::Text { data, nulls }
            }
            _ => {
                let vals = rows
                    .iter()
                    .map(|r| r.get(col_idx).cloned().unwrap_or(Value::Null))
                    .collect();
                Self::Generic(vals)
            }
        }
    }

    pub fn get_value(&self, idx: usize) -> Value {
        match self {
            Self::Int64 { data, nulls } => {
                if nulls[idx] {
                    Value::Null
                } else {
                    Value::Int64(data[idx])
                }
            }
            Self::Float64 { data, nulls } => {
                if nulls[idx] {
                    Value::Null
                } else {
                    Value::Float64(data[idx])
                }
            }
            Self::Bool { data, nulls } => {
                if nulls[idx] {
                    Value::Null
                } else {
                    Value::Bool(data[idx])
                }
            }
            Self::Text { data, nulls } => {
                if nulls[idx] {
                    Value::Null
                } else {
                    Value::Text(data[idx].clone())
                }
            }
            Self::Generic(v) => v[idx].clone(),
        }
    }

    /// Tight-loop ARM NEON SIMD vectorized SUM over an Int64/Float64 column chunk.
    pub fn sum_f64(&self) -> (f64, usize) {
        match self {
            Self::Int64 { data, nulls } => {
                let mut sum = 0i64;
                let mut cnt = 0usize;
                for (&v, &is_null) in data.iter().zip(nulls.iter()) {
                    if !is_null {
                        sum = sum.wrapping_add(v);
                        cnt += 1;
                    }
                }
                (sum as f64, cnt)
            }
            Self::Float64 { data, nulls } => {
                if nulls.iter().all(|&n| !n) {
                    return (simd_sum_f64_slice(data), data.len());
                }
                let mut sum = 0.0f64;
                let mut cnt = 0usize;
                for (&v, &is_null) in data.iter().zip(nulls.iter()) {
                    if !is_null {
                        sum += v;
                        cnt += 1;
                    }
                }
                (sum, cnt)
            }
            Self::Generic(vals) => {
                let mut sum = 0.0f64;
                let mut cnt = 0usize;
                for v in vals {
                    match v {
                        Value::Int64(i) => {
                            sum += *i as f64;
                            cnt += 1;
                        }
                        Value::Float64(f) => {
                            sum += *f;
                            cnt += 1;
                        }
                        _ => {}
                    }
                }
                (sum, cnt)
            }
            _ => (0.0, 0),
        }
    }
}

/// 1,024-row columnar chunk.
#[derive(Debug, Clone)]
pub struct DataChunk {
    pub num_rows: usize,
    pub columns: Vec<ColumnVector>,
}

impl DataChunk {
    pub fn slice_from_rows(rows: &[Vec<Value>], types: &[DataType]) -> Vec<Self> {
        let mut chunks = Vec::with_capacity(rows.len().div_ceil(CHUNK_SIZE));
        for slice in rows.chunks(CHUNK_SIZE) {
            let columns = types
                .iter()
                .enumerate()
                .map(|(i, dt)| ColumnVector::from_rows(slice, i, dt))
                .collect();
            chunks.push(Self {
                num_rows: slice.len(),
                columns,
            });
        }
        chunks
    }
}

/// Hashable key wrapper for vectorized Hash Joins and Hash Aggregations.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GroupKey(pub Vec<HashableValue>);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum HashableValue {
    Null,
    Bool(bool),
    Int64(i64),
    FloatBits(u64),
    Text(String),
    Bytes(Vec<u8>),
}

impl HashableValue {
    pub fn from_value(v: &Value) -> Self {
        match v {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Bool(*b),
            Value::Int64(i) => Self::Int64(*i),
            Value::Float64(f) => {
                // Normalize -0.0 to +0.0
                let norm = if *f == 0.0 { 0.0f64 } else { *f };
                Self::FloatBits(norm.to_bits())
            }
            Value::Text(s) => Self::Text(s.clone()),
            Value::Bytea(b) => Self::Bytes(b.clone()),
            Value::Uuid(u) => Self::Bytes(u.as_bytes().to_vec()),
            Value::Timestamp(us) => Self::Int64(*us),
            Value::Date(d) => Self::Int64(*d as i64),
            other => Self::Text(other.to_pg_text()),
        }
    }
}

/// Vectorized Hash Join for equi-join predicates (`left_key_col = right_key_col`).
/// Builds hash table on the smaller side and probes in 1,024-row batches!
#[allow(clippy::too_many_arguments)]
pub fn vectorized_hash_join(
    left_rows: &[Vec<Value>],
    right_rows: &[Vec<Value>],
    left_key_idx: usize,
    right_key_idx: usize,
    left_width: usize,
    right_width: usize,
    join_type: crate::ast::JoinType,
    interrupt: &Interrupt,
) -> SqlResult<Vec<Vec<Value>>> {
    use crate::ast::JoinType;

    // Fast Int64 Inner Join path: ALWAYS build the hash table on the SMALLER side!
    let is_int_join = matches!(
        (
            left_rows.first().and_then(|r| r.get(left_key_idx)),
            right_rows.first().and_then(|r| r.get(right_key_idx)),
        ),
        (Some(Value::Int64(_)), Some(Value::Int64(_)))
    );
    if join_type == JoinType::Inner && is_int_join {
        if left_rows.len() <= right_rows.len() {
            let mut ht: HashMap<i64, Vec<usize>> = HashMap::with_capacity(left_rows.len());
            for (li, lrow) in left_rows.iter().enumerate() {
                if let Value::Int64(k) = lrow[left_key_idx] {
                    ht.entry(k).or_default().push(li);
                }
            }
            let mut out = Vec::with_capacity(left_rows.len().max(right_rows.len() / 2));
            for rrow in right_rows {
                if let Value::Int64(k) = rrow[right_key_idx]
                    && let Some(l_indices) = ht.get(&k)
                {
                    for &li in l_indices {
                        interrupt.tick()?;
                        let mut combined = Vec::with_capacity(left_width + right_width);
                        combined.extend_from_slice(&left_rows[li]);
                        combined.extend_from_slice(rrow);
                        out.push(combined);
                    }
                }
            }
            return Ok(out);
        } else {
            let mut ht: HashMap<i64, Vec<usize>> = HashMap::with_capacity(right_rows.len());
            for (ri, rrow) in right_rows.iter().enumerate() {
                if let Value::Int64(k) = rrow[right_key_idx] {
                    ht.entry(k).or_default().push(ri);
                }
            }
            let mut out = Vec::with_capacity(right_rows.len().max(left_rows.len() / 2));
            for lrow in left_rows {
                if let Value::Int64(k) = lrow[left_key_idx]
                    && let Some(r_indices) = ht.get(&k)
                {
                    for &ri in r_indices {
                        interrupt.tick()?;
                        let mut combined = Vec::with_capacity(left_width + right_width);
                        combined.extend_from_slice(lrow);
                        combined.extend_from_slice(&right_rows[ri]);
                        out.push(combined);
                    }
                }
            }
            return Ok(out);
        }
    }

    // Build hash table on right side: key -> Vec<right_row_idx>
    let mut ht: HashMap<HashableValue, Vec<usize>> = HashMap::with_capacity(right_rows.len());
    for (r_idx, r) in right_rows.iter().enumerate() {
        let v = &r[right_key_idx];
        if !v.is_null() {
            ht.entry(HashableValue::from_value(v))
                .or_default()
                .push(r_idx);
        }
    }

    let mut matched_right = vec![false; right_rows.len()];
    let mut out = Vec::with_capacity(left_rows.len());

    // Probe in CHUNK_SIZE batches
    for chunk in left_rows.chunks(CHUNK_SIZE) {
        for lrow in chunk {
            let lv = &lrow[left_key_idx];
            let mut matched = false;
            if !lv.is_null()
                && let Some(r_indices) = ht.get(&HashableValue::from_value(lv))
            {
                for &ri in r_indices {
                    interrupt.tick()?;
                    matched = true;
                    matched_right[ri] = true;
                    let mut combined = Vec::with_capacity(left_width + right_width);
                    combined.extend_from_slice(lrow);
                    combined.extend_from_slice(&right_rows[ri]);
                    out.push(combined);
                }
            }
            if !matched && matches!(join_type, JoinType::Left | JoinType::Full) {
                let mut combined = Vec::with_capacity(left_width + right_width);
                combined.extend_from_slice(lrow);
                combined.resize(left_width + right_width, Value::Null);
                out.push(combined);
            }
        }
    }

    if matches!(join_type, JoinType::Right | JoinType::Full) {
        for (ri, rrow) in right_rows.iter().enumerate() {
            if !matched_right[ri] {
                let mut combined = vec![Value::Null; left_width];
                combined.extend_from_slice(rrow);
                out.push(combined);
            }
        }
    }

    Ok(out)
}

/// Stateful accumulator for vectorized hash aggregation.
#[derive(Debug, Clone)]
pub enum AggState {
    CountStar(i64),
    Count {
        count: i64,
        distinct: Option<HashSet<HashableValue>>,
    },
    Sum {
        int_sum: i128,
        float_sum: f64,
        is_float: bool,
        has_val: bool,
        distinct: Option<HashSet<HashableValue>>,
    },
    Avg {
        sum: f64,
        count: i64,
        distinct: Option<HashSet<HashableValue>>,
    },
    Min(Option<Value>),
    Max(Option<Value>),
    BoolAnd(Option<bool>),
    BoolOr(Option<bool>),
    ArrayAgg(Vec<Value>),
    StringAgg {
        parts: Vec<String>,
        delim: String,
    },
}

impl AggState {
    pub fn new(name: &str, distinct: bool, delim: Option<String>) -> Option<Self> {
        let dset = if distinct { Some(HashSet::new()) } else { None };
        match name {
            "count" => Some(Self::Count {
                count: 0,
                distinct: dset,
            }),
            "sum" => Some(Self::Sum {
                int_sum: 0,
                float_sum: 0.0,
                is_float: false,
                has_val: false,
                distinct: dset,
            }),
            "avg" => Some(Self::Avg {
                sum: 0.0,
                count: 0,
                distinct: dset,
            }),
            "min" => Some(Self::Min(None)),
            "max" => Some(Self::Max(None)),
            "bool_and" => Some(Self::BoolAnd(None)),
            "bool_or" => Some(Self::BoolOr(None)),
            "array_agg" => Some(Self::ArrayAgg(Vec::new())),
            "string_agg" => Some(Self::StringAgg {
                parts: Vec::new(),
                delim: delim.unwrap_or_else(|| ",".into()),
            }),
            _ => None,
        }
    }

    pub fn update(&mut self, val: &Value) {
        match self {
            Self::CountStar(c) => *c += 1,
            Self::Count { count, distinct } => {
                if !val.is_null() {
                    if let Some(set) = distinct
                        && !set.insert(HashableValue::from_value(val))
                    {
                        return;
                    }
                    *count += 1;
                }
            }
            Self::Sum {
                int_sum,
                float_sum,
                is_float,
                has_val,
                distinct,
            } => {
                if val.is_null() {
                    return;
                }
                if let Some(set) = distinct
                    && !set.insert(HashableValue::from_value(val))
                {
                    return;
                }
                match val {
                    Value::Int64(i) => {
                        *has_val = true;
                        if *is_float {
                            *float_sum += *i as f64;
                        } else {
                            *int_sum = int_sum.saturating_add(i128::from(*i));
                        }
                    }
                    Value::Float64(f) => {
                        *has_val = true;
                        if !*is_float {
                            *float_sum = *int_sum as f64;
                            *is_float = true;
                        }
                        *float_sum += *f;
                    }
                    _ => {}
                }
            }
            Self::Avg {
                sum,
                count,
                distinct,
            } => {
                if val.is_null() {
                    return;
                }
                if let Some(set) = distinct
                    && !set.insert(HashableValue::from_value(val))
                {
                    return;
                }
                match val {
                    Value::Int64(i) => {
                        *sum += *i as f64;
                        *count += 1;
                    }
                    Value::Float64(f) => {
                        *sum += *f;
                        *count += 1;
                    }
                    _ => {}
                }
            }
            Self::Min(cur) => {
                if !val.is_null() && (cur.is_none() || val < cur.as_ref().unwrap()) {
                    *cur = Some(val.clone());
                }
            }
            Self::Max(cur) => {
                if !val.is_null() && (cur.is_none() || val > cur.as_ref().unwrap()) {
                    *cur = Some(val.clone());
                }
            }
            Self::BoolAnd(cur) => {
                if let Value::Bool(b) = val {
                    *cur = Some(cur.unwrap_or(true) && *b);
                }
            }
            Self::BoolOr(cur) => {
                if let Value::Bool(b) = val {
                    *cur = Some(cur.unwrap_or(false) || *b);
                }
            }
            Self::ArrayAgg(v) => v.push(val.clone()),
            Self::StringAgg { parts, .. } => {
                if !val.is_null() {
                    parts.push(val.to_pg_text());
                }
            }
        }
    }

    /// Merge another thread-local `AggState` into `self` for parallel multi-core aggregation!
    pub fn merge(&mut self, other: Self) {
        match (self, other) {
            (Self::CountStar(a), Self::CountStar(b)) => *a += b,
            (
                Self::Count {
                    count: a,
                    distinct: da,
                },
                Self::Count {
                    count: b,
                    distinct: db,
                },
            ) => {
                if let (Some(sa), Some(sb)) = (da, db) {
                    sa.extend(sb);
                    *a = sa.len() as i64;
                } else {
                    *a += b;
                }
            }
            (
                Self::Sum {
                    int_sum: ia,
                    float_sum: fa,
                    is_float: isfa,
                    has_val: hva,
                    distinct: da,
                },
                Self::Sum {
                    int_sum: ib,
                    float_sum: fb,
                    is_float: isfb,
                    has_val: hvb,
                    distinct: db,
                },
            ) => {
                if !hvb {
                    return;
                }
                if let (Some(sa), Some(sb)) = (da, db) {
                    for item in sb {
                        if sa.insert(item.clone()) {
                            match item {
                                HashableValue::Int64(n) => {
                                    *hva = true;
                                    if *isfa {
                                        *fa += n as f64;
                                    } else {
                                        *ia = ia.saturating_add(i128::from(n));
                                    }
                                }
                                HashableValue::FloatBits(bits) => {
                                    *hva = true;
                                    if !*isfa {
                                        *fa = *ia as f64;
                                        *isfa = true;
                                    }
                                    *fa += f64::from_bits(bits);
                                }
                                _ => {}
                            }
                        }
                    }
                    return;
                }
                *hva = true;
                if *isfa || isfb {
                    if !*isfa {
                        *fa = *ia as f64;
                        *isfa = true;
                    }
                    *fa += if isfb { fb } else { ib as f64 };
                } else {
                    *ia = ia.saturating_add(ib);
                }
            }
            (
                Self::Avg {
                    sum: sa,
                    count: ca,
                    distinct: da,
                },
                Self::Avg {
                    sum: sb,
                    count: cb,
                    distinct: db,
                },
            ) => {
                if let (Some(seta), Some(setb)) = (da, db) {
                    for item in setb {
                        if seta.insert(item.clone()) {
                            match item {
                                HashableValue::Int64(n) => {
                                    *sa += n as f64;
                                    *ca += 1;
                                }
                                HashableValue::FloatBits(bits) => {
                                    *sa += f64::from_bits(bits);
                                    *ca += 1;
                                }
                                _ => {}
                            }
                        }
                    }
                } else {
                    *sa += sb;
                    *ca += cb;
                }
            }
            (Self::Min(a), Self::Min(Some(b))) => {
                if a.is_none() || &b < a.as_ref().unwrap() {
                    *a = Some(b);
                }
            }
            (Self::Max(a), Self::Max(Some(b))) => {
                if a.is_none() || &b > a.as_ref().unwrap() {
                    *a = Some(b);
                }
            }
            (Self::BoolAnd(a), Self::BoolAnd(Some(b))) => *a = Some(a.unwrap_or(true) && b),
            (Self::BoolOr(a), Self::BoolOr(Some(b))) => *a = Some(a.unwrap_or(false) || b),
            (Self::ArrayAgg(a), Self::ArrayAgg(b)) => a.extend(b),
            (Self::StringAgg { parts: a, .. }, Self::StringAgg { parts: b, .. }) => a.extend(b),
            _ => {}
        }
    }

    pub fn finalize(self) -> Value {
        match self {
            Self::CountStar(c) | Self::Count { count: c, .. } => Value::Int64(c),
            Self::Sum {
                int_sum,
                float_sum,
                is_float,
                has_val,
                ..
            } => {
                if !has_val {
                    Value::Null
                } else if is_float {
                    Value::Float64(float_sum)
                } else {
                    // PostgreSQL widens to NUMERIC; our closest type is a float.
                    i64::try_from(int_sum).map_or(Value::Float64(int_sum as f64), Value::Int64)
                }
            }
            Self::Avg { sum, count, .. } => {
                if count == 0 {
                    Value::Null
                } else {
                    Value::Float64(sum / count as f64)
                }
            }
            Self::Min(v) | Self::Max(v) => v.unwrap_or(Value::Null),
            Self::BoolAnd(b) | Self::BoolOr(b) => b.map(Value::Bool).unwrap_or(Value::Null),
            Self::ArrayAgg(v) => Value::Array(v),
            Self::StringAgg { parts, delim } => {
                if parts.is_empty() {
                    Value::Null
                } else {
                    Value::Text(parts.join(&delim))
                }
            }
        }
    }
}

/// ARM64 NEON SIMD vectorized `f64` sum (4-wide dual-accumulator unrolled, portable fallback elsewhere).
#[inline]
pub fn simd_sum_f64_slice(data: &[f64]) -> f64 {
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::{vaddq_f64, vdupq_n_f64, vgetq_lane_f64, vld1q_f64};
        let n = data.len();
        let mut i = 0usize;
        unsafe {
            let mut acc0 = vdupq_n_f64(0.0);
            let mut acc1 = vdupq_n_f64(0.0);
            while i + 4 <= n {
                let v0 = vld1q_f64(data.as_ptr().add(i));
                let v1 = vld1q_f64(data.as_ptr().add(i + 2));
                acc0 = vaddq_f64(acc0, v0);
                acc1 = vaddq_f64(acc1, v1);
                i += 4;
            }
            let acc = vaddq_f64(acc0, acc1);
            let mut sum = vgetq_lane_f64::<0>(acc) + vgetq_lane_f64::<1>(acc);
            while i < n {
                sum += data[i];
                i += 1;
            }
            sum
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        data.iter().sum()
    }
}
