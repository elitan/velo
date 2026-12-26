//! Keys that older versions wrote for values that have another key now.
//!
//! The first version stored `NUMERIC` as floats and `INTERVAL` as text, and later ones added real
//! ones to the same keys and indexes. Older versions also had other keys for `-0.0` than for `0.0`,
//! and for every kind of NaN. No version writes such keys any more.
//!
//! A lookup reads the other keys of its values too, and compares what it finds.

use kvist_store::next_prefix;

use crate::catalog::KvView;
use crate::error::{SqlError, SqlResult};
use crate::interval::PgInterval;
use crate::numeric::PgNumeric;
use crate::types::{DataType, Value, encode_sort_key, sort_key_value_len};

/// What `encode_sort_key` starts with.
pub(crate) const FLOAT: u8 = 0x03;
pub(crate) const TEXT: u8 = 0x04;
pub(crate) const NUMERIC: u8 = 0x0A;
pub(crate) const INTERVAL: u8 = 0x0B;
const NULL: u8 = 0xFF;

type KeyRange = (Vec<u8>, Vec<u8>);
type Entry = (Vec<u8>, Vec<u8>);

/// Keys of `-0.0`, and of NaNs that are not the one that is used now. The ends are not included.
const NEGATIVE_ZERO: (u64, u64) = (0x7FFF_FFFF_FFFF_FFFF, 0x8000_0000_0000_0000);
const ODD_NANS: [(u64, u64); 2] = [
    (0, 0x000F_FFFF_FFFF_FFFF),
    (0xFFF0_0000_0000_0001, 0xFFF8_0000_0000_0000),
];
/// All after it are NaNs too.
const NAN: u64 = 0xFFF8_0000_0000_0000;

fn float_key(bits: u64) -> Vec<u8> {
    [&[FLOAT][..], &bits.to_be_bytes()].concat()
}

/// Where keys can be that do not belong to a column whose values start with `tag`. `before` is the
/// key up to the column.
pub(crate) fn odd_ranges(before: &[u8], tag: u8) -> Vec<KeyRange> {
    let at = |rest: &[u8]| [before, rest].concat();
    let float = |bits: u64| at(&float_key(bits));
    let [low, high] = ODD_NANS;
    match tag {
        FLOAT => vec![
            (at(&[]), float(low.1)),
            (float(NEGATIVE_ZERO.0), float(NEGATIVE_ZERO.1)),
            (float(high.0), float(high.1)),
            (float(NAN + 1), at(&[NULL])),
        ],
        TEXT | NUMERIC | INTERVAL => {
            vec![(at(&[]), at(&[tag])), (at(&[tag + 1]), at(&[NULL]))]
        }
        _ => Vec::new(),
    }
}

/// All entries in the [`odd_ranges`].
pub(crate) fn odd_entries(view: &dyn KvView, before: &[u8], tag: u8) -> SqlResult<Vec<Entry>> {
    read(view, odd_ranges(before, tag))
}

fn read(view: &dyn KvView, ranges: Vec<KeyRange>) -> SqlResult<Vec<Entry>> {
    let mut found = Vec::new();
    for (from, to) in ranges {
        found.extend(view.kv_range_limit(Some(&from), Some(&to), None)?);
    }
    Ok(found)
}

/// The tag of the other type that the values of a column can have.
fn other_tag(tag: u8) -> Option<u8> {
    Some(match tag {
        FLOAT => NUMERIC,
        NUMERIC => FLOAT,
        TEXT => INTERVAL,
        INTERVAL => TEXT,
        _ => return None,
    })
}

fn sort_key(value: Value) -> Vec<u8> {
    let mut key = Vec::new();
    encode_sort_key(&[value], &mut key);
    key
}

/// The number of a key. `None` if it is of another type.
fn float_of(key: &[u8]) -> Option<f64> {
    match key.split_first()? {
        (&FLOAT, bits) => {
            let bits = u64::from_be_bytes(bits.try_into().ok()?);
            let is_positive = bits >> 63 == 1;
            Some(f64::from_bits(if is_positive {
                bits ^ 1 << 63
            } else {
                !bits
            }))
        }
        (&NUMERIC, digits) => Some(PgNumeric::from_sort_key(digits)?.to_f64()),
        _ => None,
    }
}

/// Where other keys of the same type are for `0` and NaN.
fn other_floats(f: f64) -> Vec<KeyRange> {
    let range = |(from, to)| (float_key(from), float_key(to));
    match f {
        0.0 => vec![range(NEGATIVE_ZERO)],
        f if f.is_nan() => {
            let mut found = ODD_NANS.map(range).to_vec();
            found.push((float_key(NAN + 1), vec![FLOAT + 1]));
            found
        }
        _ => Vec::new(),
    }
}

/// Where the keys of the [`other_tag`] are that can stand for the same value as `key`, and maybe
/// some of other values. `None` if there are none.
fn keys_of_other_type(key: &[u8]) -> Option<KeyRange> {
    let (from, last) = match key.split_first()? {
        // All numbers that are rounded to this float are between these.
        (&FLOAT, _) => {
            let f = float_of(key)?;
            let numeric = |f| Some(sort_key(Value::Numeric(PgNumeric::from_f64(f).ok()?)));
            (numeric(f.next_down())?, numeric(f.next_up())?)
        }
        (&NUMERIC, _) => {
            let key = sort_key(Value::Float64(float_of(key)?));
            (key.clone(), key)
        }
        (&TEXT, text) => {
            // Bytes that are 0 have a mark after them, and two are at the end.
            let text = std::str::from_utf8(text.strip_suffix(&[0, 0])?).ok()?;
            let key = sort_key(Value::Interval(PgInterval::parse(text).ok()?));
            (key.clone(), key)
        }
        // Many texts can be the same interval.
        (&INTERVAL, _) => (vec![TEXT], vec![TEXT]),
        _ => return None,
    };
    Some((from, next_prefix(&last)?))
}

/// Did the first version store `v` in a column that has the type `dt` now, or the other way around?
pub(crate) fn is_other_type(v: &Value, dt: &DataType) -> bool {
    matches!(
        (v, dt),
        (Value::Float64(_), DataType::Numeric)
            | (Value::Numeric(_), DataType::Float8)
            | (Value::Text(_), DataType::Interval)
            | (Value::Interval(_), DataType::Text)
    )
}

/// Reads the other keys of the values in one or several keys.
#[derive(Default)]
pub(crate) struct OddKeys {
    columns: Vec<Column>,
}

/// What was found for the last key.
#[derive(Default)]
struct Column {
    /// The key up to this column, and the tag of the other type.
    start: Vec<u8>,
    /// Does any key have that type?
    has_other_type: bool,
    last_read: Option<KeyRange>,
}

impl OddKeys {
    /// All entries with another key for the same values as `key`, and maybe some with other values.
    /// Those that were just read for the last key may be left out. The values begin at `start`.
    pub fn next_to(
        &mut self,
        view: &dyn KvView,
        key: &[u8],
        start: usize,
    ) -> SqlResult<Vec<Entry>> {
        let mut found = Vec::new();
        let mut at = start;
        let mut column = 0;
        while at < key.len() {
            let len = sort_key_value_len(&key[at..])
                .ok_or_else(|| SqlError::internal("corrupt lookup key"))?;
            let (before, value) = (&key[..at], &key[at..at + len]);
            if let Some(tag) = other_tag(value[0]) {
                if self.columns.len() <= column {
                    self.columns.resize_with(column + 1, Column::default);
                }
                self.columns[column].read(view, before, value, tag, &mut found)?;
            }
            at += len;
            column += 1;
        }
        Ok(found)
    }
}

impl Column {
    fn read(
        &mut self,
        view: &dyn KvView,
        before: &[u8],
        value: &[u8],
        other_tag: u8,
        found: &mut Vec<Entry>,
    ) -> SqlResult<()> {
        let after = |(from, to): KeyRange| ([before, &from].concat(), [before, &to].concat());
        if self.start.split_last() != Some((&other_tag, before)) {
            self.start = [before, &[other_tag]].concat();
            let (from, to) = after((vec![other_tag], vec![other_tag + 1]));
            self.has_other_type =
                !(view.kv_range_limit(Some(&from), Some(&to), Some(1))?).is_empty();
        }
        if value[0] == FLOAT || self.has_other_type {
            let floats = float_of(value).map(other_floats).unwrap_or_default();
            found.extend(read(view, floats.into_iter().map(after).collect())?);
        }
        if self.has_other_type
            && let Some(range) = keys_of_other_type(value).map(after)
            && self.last_read.as_ref() != Some(&range)
        {
            found.extend(read(view, vec![range.clone()])?);
            self.last_read = Some(range);
        }
        Ok(())
    }
}

/// See [`OddKeys::next_to`].
pub(crate) fn odd_keys(view: &dyn KvView, key: &[u8], start: usize) -> SqlResult<Vec<Entry>> {
    OddKeys::default().next_to(view, key, start)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The key of the first version.
    fn old_key(v: &Value) -> Vec<u8> {
        match v {
            Value::Float64(f) => {
                let bits = f.to_bits();
                float_key(if bits >> 63 == 1 {
                    !bits
                } else {
                    bits ^ 1 << 63
                })
            }
            v => new_key(v),
        }
    }

    fn new_key(v: &Value) -> Vec<u8> {
        let mut key = Vec::new();
        encode_sort_key(std::slice::from_ref(v), &mut key);
        key
    }

    #[test]
    fn equal_values_are_found_by_their_other_keys() {
        let mut values = Vec::new();
        let floats = [
            0.0,
            5e-324,
            0.1,
            0.30000000000000004,
            1.0,
            1.5,
            9999.0,
            10000.0,
            123456.789,
            9007199254740992.0,
            1.5e-9,
            1e22,
            1e23,
            f64::MAX,
            f64::INFINITY,
            f64::NAN,
        ];
        for f in floats.into_iter().flat_map(|f| [f, -f]) {
            for f in [f, f.next_up(), f.next_down()] {
                values.push(Value::Float64(f));
                let n = PgNumeric::from_f64(f).unwrap();
                values.push(Value::Numeric(n.clone()));
                // Halfway to the next float, and on both sides of that.
                let next = PgNumeric::from_f64(f.next_up()).unwrap();
                let half = PgNumeric::parse("0.5").unwrap();
                if let Ok(middle) = n.add(&next).and_then(|sum| sum.mul(&half)) {
                    let text = middle.to_pg_text();
                    let digit = if text.contains('.') { "1" } else { ".1" };
                    let more = PgNumeric::parse(&format!("{text}{digit}"));
                    values.extend(more.ok().map(Value::Numeric));
                    values.push(Value::Numeric(middle));
                }
            }
        }
        values.push(Value::Float64(f64::from_bits(0x7FF0_0000_0000_0001)));
        values.push(Value::Float64(f64::from_bits(0x7FFF_FFFF_FFFF_FFFF)));
        values.push(Value::Float64(f64::from_bits(0xFFFF_FFFF_FFFF_FFFF)));
        for text in [
            "1 day", "24:00:00", "24 hours", "-1 mon", "-30 days", "5", "x", "", "a\0b",
        ] {
            values.push(Value::Text(text.into()));
            values.extend(PgInterval::parse(text).ok().map(Value::Interval));
        }
        let mut found = 0;
        for a in &values {
            let own = new_key(a);
            let mut others: Vec<_> = float_of(&own).map(other_floats).unwrap_or_default();
            others.extend(keys_of_other_type(&own));
            for b in values.iter().filter(|b| a == *b) {
                let key = old_key(b);
                let is_text = |v: &Value| matches!(v, Value::Text(_));
                if key == own || (is_text(a) && is_text(b)) {
                    continue;
                }
                let is_found = others.iter().any(|(from, to)| (from..to).contains(&&key));
                assert!(is_found, "{a:?} {b:?}");
                found += 1;
            }
        }
        assert!(found > 200, "{found}");
    }
}
