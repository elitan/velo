//! DuckDB-style Vectorized HTAP Execution Engine (1,024-row columnar `DataChunk`s).
//!
//! Used by the planner for analytical scans, aggregations (`GROUP BY` / `SUM` / `COUNT` / `AVG`
//! / `MIN` / `MAX` / `ARRAY_AGG` / `STRING_AGG`), and Hash Joins — delivering tight-loop CPU
//! efficiency over the exact same CoW B+Tree snapshots as the OLTP fast path!

use std::collections::{HashMap, HashSet};

use crate::error::{SqlError, SqlResult};
use crate::interrupt::Interrupt;
use crate::interval::{MICROS_PER_DAY, PgInterval};
use crate::numeric::PgNumeric;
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
            DataType::Float4 | DataType::Float8 => {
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
    List(Vec<HashableValue>),
}

impl HashableValue {
    pub fn from_value(v: &Value) -> Self {
        match v {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Bool(*b),
            Value::Int64(i) => Self::Int64(*i),
            Value::Float64(f) => {
                // Normalize -0.0 to +0.0
                let norm = match *f {
                    0.0 => 0.0,
                    f if f.is_nan() => f64::NAN,
                    f => f,
                };
                Self::FloatBits(norm.to_bits())
            }
            // Whole numbers get the key of the equal integer.
            Value::Numeric(n) => match n.to_i64() {
                Ok(i) if PgNumeric::from_i64(i) == *n => Self::Int64(i),
                _ => {
                    let mut k = Vec::new();
                    n.encode_sort_key(&mut k);
                    Self::Bytes(k)
                }
            },
            Value::Interval(iv) => Self::Bytes(iv.total_micros_for_cmp().to_be_bytes().to_vec()),
            Value::Text(s) => Self::Text(s.clone()),
            Value::Bytea(b) => Self::Bytes(b.clone()),
            Value::Uuid(u) => Self::Bytes(u.as_bytes().to_vec()),
            Value::Timestamp(us) | Value::LocalTimestamp(us) => Self::Int64(*us),
            Value::Array(items) => Self::List(items.iter().map(Self::from_value).collect()),
            Value::Jsonb(j) => Self::Text(crate::format::jsonb_key(j)),
            // Dates go further than timestamps, but no two of them wrap to the same key.
            Value::Date(d) => Self::Int64(i64::from(*d).wrapping_mul(MICROS_PER_DAY)),
            // Older versions stored -0, which this turns into 0.
            Value::Vector(v) => {
                Self::Bytes(v.iter().flat_map(|x| (x + 0.0).to_be_bytes()).collect())
            }
            other => Self::Text(other.to_pg_text()),
        }
    }
}

/// Hash keys for `=` between two columns.
#[derive(Clone, Copy)]
pub struct JoinKeys {
    /// PostgreSQL compares as floats when either side is one.
    as_float: bool,
    /// Values may be equal without equal keys, such as a vector and a text, which is parsed. So all
    /// get the same key.
    same_key: bool,
    /// Do equal keys mean that the values are equal? If not, [`Self::equal`] compares them.
    exact: bool,
    /// Both columns only have integers and NULLs.
    ints: bool,
}

const INT: u16 = 1;
const NUMERIC: u16 = 1 << 1;
const FLOAT: u16 = 1 << 2;
const TIME: u16 = 1 << 3;
const ARRAY: u16 = 1 << 4;

/// The type as a bit, with those of the items for an array. Types with the same keys share a bit.
pub(crate) fn kinds(v: &Value) -> u16 {
    match v {
        Value::Null | Value::NotLoaded { .. } => 0,
        Value::Int64(_) => INT,
        Value::Numeric(_) => NUMERIC,
        Value::Float64(_) => FLOAT,
        Value::Date(_) | Value::Timestamp(_) | Value::LocalTimestamp(_) => TIME,
        Value::Vector(_) => 1 << 5,
        Value::Array(items) => items.iter().fold(ARRAY, |all, item| all | kinds(item)),
        Value::Text(_) => 1 << 6,
        Value::Bool(_) => 1 << 7,
        Value::Bytea(_) => 1 << 8,
        Value::Uuid(_) => 1 << 9,
        Value::Interval(_) => 1 << 10,
        Value::Jsonb(_) => 1 << 11,
        Value::TsVector(_) => 1 << 12,
        Value::TsQuery(_) => 1 << 13,
        Value::Spatial(_) => 1 << 14,
    }
}

impl JoinKeys {
    /// Keys for values that are compared with those of any other column.
    pub fn new<'a>(values: impl IntoIterator<Item = &'a Value>) -> Self {
        let mut values = values.into_iter();
        Self {
            as_float: values.any(|v| matches!(v, Value::Float64(_))),
            same_key: false,
            exact: false,
            ints: false,
        }
    }

    /// Keys for column `l` of `left` and column `r` of `right`.
    /// Fails if one of them was left out when the rows were read.
    pub fn for_columns(
        left: &[Vec<Value>],
        l: usize,
        right: &[Vec<Value>],
        r: usize,
    ) -> SqlResult<Self> {
        let all_kinds = |rows: &[Vec<Value>], column: usize| -> SqlResult<u16> {
            (rows.iter()).try_fold(0, |all, row| Ok(all | kinds(row[column].loaded()?)))
        };
        let (left, right) = (all_kinds(left, l)?, all_kinds(right, r)?);
        Ok(Self::for_kinds(left, right))
    }

    /// Keys for values with these `kinds` on either side.
    pub(crate) fn for_kinds(left: u16, right: u16) -> Self {
        let all = left | right;
        let (left_items, right_items) = (left & !ARRAY, right & !ARRAY);
        let are_numbers = (left_items | right_items) & !(INT | NUMERIC | FLOAT) == 0;
        let has_keys = if left == 0 || right == 0 {
            true
        } else if left & ARRAY != right & ARRAY {
            false
        } else if left_items == 0 || right_items == 0 {
            true
        } else {
            are_numbers || (left_items == right_items && left_items.is_power_of_two())
        };
        // Only a float makes `=` compare as floats, but a `NUMERIC` column of the first versions can
        // have both floats and numerics.
        let mixes_floats =
            are_numbers && all & FLOAT != 0 && left_items != FLOAT && right_items != FLOAT;
        Self {
            as_float: all & FLOAT != 0,
            same_key: !has_keys,
            exact: has_keys && !mixes_floats,
            ints: all & !INT == 0,
        }
    }

    /// Are two values equal if and only if their keys are? If so, tells if the keys are floats.
    pub(crate) fn are_enough(&self) -> Option<bool> {
        (self.exact && !self.same_key).then_some(self.as_float)
    }

    /// Is `left = right`, for two values with the same key?
    pub fn equal(&self, left: &Value, right: &Value) -> bool {
        self.exact || left.cmp_sql(right) == Some(std::cmp::Ordering::Equal)
    }

    pub fn key(&self, v: &Value) -> HashableValue {
        match v {
            _ if self.same_key => HashableValue::Null,
            Value::Int64(i) if self.as_float => {
                HashableValue::from_value(&Value::Float64(*i as f64))
            }
            Value::Numeric(n) if self.as_float => {
                HashableValue::from_value(&Value::Float64(n.to_f64()))
            }
            Value::Array(items) => HashableValue::List(items.iter().map(|v| self.key(v)).collect()),
            _ => HashableValue::from_value(v),
        }
    }
}

/// Vectorized Hash Join for equi-join predicates (`left_key_col = right_key_col`).
/// Builds hash table on the smaller side and probes in 1,024-row batches!
#[allow(clippy::too_many_arguments)]
pub fn vectorized_hash_join(
    left_rows: &[Vec<Value>],
    right_rows: &[Vec<Value>],
    (left_key_idx, right_key_idx, keys): (usize, usize, JoinKeys),
    left_width: usize,
    right_width: usize,
    join_type: crate::ast::JoinType,
    interrupt: &Interrupt,
) -> SqlResult<Vec<Vec<Value>>> {
    use crate::ast::JoinType;

    // Fast Int64 Inner Join path: ALWAYS build the hash table on the SMALLER side!
    if join_type == JoinType::Inner && keys.ints {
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
            ht.entry(keys.key(v)).or_default().push(r_idx);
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
                && let Some(r_indices) = ht.get(&keys.key(lv))
            {
                for &ri in r_indices {
                    interrupt.tick()?;
                    if !keys.equal(lv, &right_rows[ri][right_key_idx]) {
                        continue;
                    }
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

/// Running total of numbers or intervals. Only one kind of value is added per aggregate, but a
/// `CASE` can mix integers with others.
#[derive(Debug, Clone, Default)]
pub struct Total {
    count: i64,
    ints: i128,
    numeric: Option<PgNumeric>,
    float: Option<f64>,
    interval: Option<PgInterval>,
}

impl Total {
    fn add(&mut self, val: &Value, func: &str) -> SqlResult<()> {
        match val {
            Value::Null => return Ok(()),
            Value::Int64(i) => {
                self.ints = (self.ints.checked_add(i128::from(*i)))
                    .ok_or_else(|| SqlError::out_of_range("bigint"))?;
            }
            Value::Numeric(n) => {
                self.numeric = Some(match self.numeric.take() {
                    Some(sum) => sum.add(n)?,
                    None => n.clone(),
                });
            }
            Value::Float64(f) => self.add_float(*f)?,
            Value::Interval(iv) => {
                self.interval = Some(self.interval.unwrap_or_default().add(*iv)?);
            }
            other => {
                return Err(SqlError::Pg {
                    code: "42883",
                    message: format!(
                        "function {func}({}) does not exist",
                        other.data_type().pg_display_name()
                    ),
                });
            }
        }
        self.count += 1;
        Ok(())
    }

    fn add_float(&mut self, f: f64) -> SqlResult<()> {
        let old = self.float.unwrap_or(0.0);
        let sum = old + f;
        if sum.is_infinite() && old.is_finite() && f.is_finite() {
            return Err(SqlError::float_range("overflow"));
        }
        self.float = Some(sum);
        Ok(())
    }

    fn merge(&mut self, other: Self) -> SqlResult<()> {
        self.count += other.count;
        self.ints =
            (self.ints.checked_add(other.ints)).ok_or_else(|| SqlError::out_of_range("bigint"))?;
        if let Some(n) = other.numeric {
            self.numeric = Some(match self.numeric.take() {
                Some(sum) => sum.add(&n)?,
                None => n,
            });
        }
        if let Some(f) = other.float {
            self.add_float(f)?;
        }
        if let Some(iv) = other.interval {
            self.interval = Some(self.interval.unwrap_or_default().add(iv)?);
        }
        Ok(())
    }

    /// Everything but intervals, or `None` if there is a float.
    fn exact(&self) -> SqlResult<Option<PgNumeric>> {
        let ints = PgNumeric::from_i128(self.ints);
        Ok(match (&self.float, &self.numeric) {
            (Some(_), _) => None,
            (None, Some(n)) => Some(n.add(&ints)?),
            (None, None) => Some(ints),
        })
    }

    fn as_float(&self) -> f64 {
        let numeric = self.numeric.as_ref().map_or(0.0, PgNumeric::to_f64);
        self.float.unwrap_or(0.0) + numeric + self.ints as f64
    }

    fn sum(&self) -> SqlResult<Value> {
        if self.count == 0 {
            return Ok(Value::Null);
        }
        if let Some(iv) = self.interval {
            return Ok(Value::Interval(iv));
        }
        Ok(match (self.exact()?, i64::try_from(self.ints)) {
            (Some(_), Ok(i)) if self.numeric.is_none() => Value::Int64(i),
            (Some(n), _) => Value::Numeric(n),
            (None, _) => Value::Float64(self.as_float()),
        })
    }

    fn avg(&self) -> SqlResult<Value> {
        if self.count == 0 {
            return Ok(Value::Null);
        }
        if let Some(iv) = self.interval {
            return iv.div_scalar(self.count as f64).map(Value::Interval);
        }
        match self.exact()? {
            Some(n) => n.div(&PgNumeric::from_i64(self.count)).map(Value::Numeric),
            None => Ok(Value::Float64(self.as_float() / self.count as f64)),
        }
    }
}

/// Multi-key vectorized hash join for equi-joins with 1 or more equality column pairs
/// (`ON a.k1 = b.k1 AND a.k2 = b.k2`, or comma-join `WHERE` equalities).
#[allow(clippy::too_many_arguments)]
pub fn vectorized_hash_join_multi(
    left_rows: &[Vec<Value>],
    right_rows: &[Vec<Value>],
    key_pairs: &[(usize, usize, JoinKeys)],
    left_width: usize,
    right_width: usize,
    join_type: crate::ast::JoinType,
    interrupt: &Interrupt,
) -> SqlResult<Vec<Vec<Value>>> {
    use crate::ast::JoinType;
    if key_pairs.len() == 1 {
        return vectorized_hash_join(
            left_rows,
            right_rows,
            key_pairs[0],
            left_width,
            right_width,
            join_type,
            interrupt,
        );
    }
    let mut ht: HashMap<Vec<HashableValue>, Vec<usize>> = HashMap::with_capacity(right_rows.len());
    for (r_idx, r) in right_rows.iter().enumerate() {
        let mut any_null = false;
        let mut k = Vec::with_capacity(key_pairs.len());
        for (_, ri, keys) in key_pairs {
            let v = &r[*ri];
            if v.is_null() {
                any_null = true;
                break;
            }
            k.push(keys.key(v));
        }
        if !any_null {
            ht.entry(k).or_default().push(r_idx);
        }
    }

    let mut matched_right = vec![false; right_rows.len()];
    let mut out = Vec::with_capacity(left_rows.len());
    let mut probe_key = Vec::with_capacity(key_pairs.len());

    for chunk in left_rows.chunks(CHUNK_SIZE) {
        for lrow in chunk {
            probe_key.clear();
            let mut any_null = false;
            for (li, _, keys) in key_pairs {
                let v = &lrow[*li];
                if v.is_null() {
                    any_null = true;
                    break;
                }
                probe_key.push(keys.key(v));
            }
            let mut matched = false;
            if !any_null && let Some(r_indices) = ht.get(&probe_key) {
                for &ri in r_indices {
                    interrupt.tick()?;
                    let equal = |(l, r, k): &(usize, usize, JoinKeys)| {
                        k.equal(&lrow[*l], &right_rows[ri][*r])
                    };
                    if !key_pairs.iter().all(equal) {
                        continue;
                    }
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
    Sum(Total),
    Avg(Total),
    Min(Option<Value>),
    Max(Option<Value>),
    BoolAnd(Option<bool>),
    BoolOr(Option<bool>),
    ArrayAgg(Vec<Value>),
    JsonAgg(Vec<serde_json::Value>),
    JsonObjectAgg {
        map: serde_json::Map<String, serde_json::Value>,
    },
    StringAgg {
        /// Each value after its own separator. `None` before the first one.
        text: Option<String>,
        /// Length of the separator of the first value, which is not used.
        skip: usize,
        /// The separator of all values, for `update`. See `update_pair` for one per value.
        delim: String,
    },
    /// `agg(DISTINCT x)`: hands each distinct value to `inner` once.
    Distinct {
        seen: HashSet<HashableValue>,
        values: Vec<Value>,
        inner: Box<AggState>,
    },
}

impl AggState {
    pub fn new(name: &str, distinct: bool, delim: Option<String>) -> Option<Self> {
        if distinct && name != "count" {
            return Some(Self::Distinct {
                seen: HashSet::new(),
                values: Vec::new(),
                inner: Box::new(Self::new(name, false, delim)?),
            });
        }
        match name {
            "count" => Some(Self::Count {
                count: 0,
                distinct: distinct.then(HashSet::new),
            }),
            "sum" => Some(Self::Sum(Total::default())),
            "avg" => Some(Self::Avg(Total::default())),
            "min" => Some(Self::Min(None)),
            "max" => Some(Self::Max(None)),
            "bool_and" | "every" => Some(Self::BoolAnd(None)),
            "bool_or" => Some(Self::BoolOr(None)),
            "array_agg" => Some(Self::ArrayAgg(Vec::new())),
            "json_agg" | "jsonb_agg" => Some(Self::JsonAgg(Vec::new())),
            "json_object_agg" | "jsonb_object_agg" => Some(Self::JsonObjectAgg {
                map: serde_json::Map::new(),
            }),
            "string_agg" => Some(Self::StringAgg {
                text: None,
                skip: 0,
                delim: delim.unwrap_or_else(|| ",".into()),
            }),
            _ => None,
        }
    }

    /// For aggregates of two arguments: a key and its value, or a value and its separator. With
    /// `DISTINCT`, such states cannot be merged.
    pub fn update_pair(&mut self, first: &Value, second: &Value) -> SqlResult<()> {
        match self {
            Self::JsonObjectAgg { map } => {
                if first.is_null() {
                    return Err(SqlError::Pg {
                        code: "22023",
                        message: "field name must not be null".into(),
                    });
                }
                map.insert(
                    first.to_pg_text(),
                    crate::eval::value_to_json(second.clone()),
                );
            }
            Self::StringAgg { text, skip, .. } => {
                if !first.is_null() {
                    let separator = match second {
                        Value::Null => String::new(),
                        s => s.to_pg_text(),
                    };
                    add_text(text, skip, &separator, &first.to_pg_text());
                }
            }
            Self::Distinct { seen, inner, .. } => {
                let pair = [first, second].map(HashableValue::from_value);
                if seen.insert(HashableValue::List(pair.into())) {
                    inner.update_pair(first, second)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub fn update(&mut self, val: &Value) -> SqlResult<()> {
        match self {
            Self::CountStar(c) => *c += 1,
            Self::Count { count, distinct } => {
                if !val.is_null() {
                    if let Some(set) = distinct
                        && !set.insert(HashableValue::from_value(val))
                    {
                        return Ok(());
                    }
                    *count += 1;
                }
            }
            Self::Sum(total) => total.add(val, "sum")?,
            Self::Avg(total) => total.add(val, "avg")?,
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
                if let Some(b) = val.as_bool()? {
                    *cur = Some(cur.unwrap_or(true) && b);
                }
            }
            Self::BoolOr(cur) => {
                if let Some(b) = val.as_bool()? {
                    *cur = Some(cur.unwrap_or(false) || b);
                }
            }
            Self::ArrayAgg(v) => v.push(val.clone()),
            Self::JsonAgg(items) => items.push(crate::eval::value_to_json(val.clone())),
            Self::Distinct {
                seen,
                values,
                inner,
            } => {
                if seen.insert(HashableValue::from_value(val)) {
                    values.push(val.clone());
                    inner.update(val)?;
                }
            }
            Self::JsonObjectAgg { .. } => {}
            Self::StringAgg { text, skip, delim } => {
                if !val.is_null() {
                    add_text(text, skip, delim, &val.to_pg_text());
                }
            }
        }
        Ok(())
    }

    /// Merge another thread-local `AggState` into `self` for parallel multi-core aggregation!
    pub fn merge(&mut self, other: Self) -> SqlResult<()> {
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
            (Self::Sum(a), Self::Sum(b)) | (Self::Avg(a), Self::Avg(b)) => a.merge(b)?,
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
            (Self::JsonAgg(a), Self::JsonAgg(b)) => a.extend(b),
            (a @ Self::Distinct { .. }, Self::Distinct { values, .. }) => {
                values.iter().try_for_each(|v| a.update(v))?;
            }
            (Self::JsonObjectAgg { map: a }, Self::JsonObjectAgg { map: b }) => a.extend(b),
            (
                Self::StringAgg { text, skip, .. },
                Self::StringAgg {
                    text: Some(more),
                    skip: more_skip,
                    ..
                },
            ) => match text {
                Some(text) => text.push_str(&more),
                None => (*text, *skip) = (Some(more), more_skip),
            },
            _ => {}
        }
        Ok(())
    }

    pub fn finalize(self) -> SqlResult<Value> {
        Ok(match self {
            Self::CountStar(c) | Self::Count { count: c, .. } => Value::Int64(c),
            Self::Sum(total) => total.sum()?,
            Self::Avg(total) => total.avg()?,
            Self::Min(v) | Self::Max(v) => v.unwrap_or(Value::Null),
            Self::Distinct { inner, .. } => inner.finalize()?,
            Self::BoolAnd(b) | Self::BoolOr(b) => b.map(Value::Bool).unwrap_or(Value::Null),
            Self::ArrayAgg(v) if v.is_empty() => Value::Null,
            Self::ArrayAgg(v) => Value::array(v)?,
            Self::JsonAgg(items) => {
                if items.is_empty() {
                    Value::Null
                } else {
                    Value::jsonb(serde_json::Value::Array(items))?
                }
            }
            Self::JsonObjectAgg { map } => {
                if map.is_empty() {
                    Value::Null
                } else {
                    Value::jsonb(serde_json::Value::Object(map))?
                }
            }
            Self::StringAgg { text, skip, .. } => text.map_or(Value::Null, |mut text| {
                text.drain(..skip);
                Value::Text(text)
            }),
        })
    }
}

/// Append `value` to the state of a `string_agg`.
fn add_text(text: &mut Option<String>, skip: &mut usize, separator: &str, value: &str) {
    let text = text.get_or_insert_with(|| {
        *skip = separator.len();
        String::new()
    });
    text.push_str(separator);
    text.push_str(value);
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
