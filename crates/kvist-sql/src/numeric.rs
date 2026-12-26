//! Exact arbitrary-precision PostgreSQL `NUMERIC` / `DECIMAL` implementation.
//!
//! Uses PostgreSQL's native base-10,000 digit representation so:
//! - Arithmetic (`+`, `-`, `*`, `/`, `%`, `ROUND`, `TRUNC`, `CEIL`, `FLOOR`) is 100% exact
//!   with zero IEEE-754 `f64` rounding drift (`0.1 + 0.2 == 0.3`).
//! - PostgreSQL Wire Protocol v3 binary format (`ndigits`, `weight`, `sign`, `dscale`, `digits[]`)
//!   is a zero-conversion 1:1 serialization compatible with `sqlx`, `tokio-postgres`, and Prisma.
//! - Order-preserving binary sort keys enable native B+Tree indexing and range scans on `NUMERIC`.

use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};

use serde::{Deserialize, Serialize};

use crate::error::{SqlError, SqlResult};

const NBASE: u32 = 10_000;
const DEC_DIGITS: usize = 4;

const NUMERIC_POS: u16 = 0x0000;
const NUMERIC_NEG: u16 = 0x4000;
const NUMERIC_NAN: u16 = 0xC000;
const NUMERIC_PINF: u16 = 0xD000;
const NUMERIC_NINF: u16 = 0xF000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum NumericSpecial {
    #[default]
    Normal,
    NaN,
    PosInf,
    NegInf,
}

/// Arbitrary-precision PostgreSQL `NUMERIC` value.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PgNumeric {
    /// Sign for finite non-zero values. Zero always has `neg = false`.
    pub neg: bool,
    /// Normalized base-10,000 digits (most-significant first, no leading or trailing zeros).
    pub digits: Vec<u16>,
    /// Base-10,000 exponent of `digits[0]`: value = Σ digits[i] * 10000^(weight - i).
    pub weight: i16,
    /// Display scale (fractional decimal digits shown after decimal point).
    pub dscale: u16,
    pub special: NumericSpecial,
}

impl PgNumeric {
    pub fn zero() -> Self {
        Self {
            neg: false,
            digits: Vec::new(),
            weight: 0,
            dscale: 0,
            special: NumericSpecial::Normal,
        }
    }

    pub fn zero_with_scale(dscale: u16) -> Self {
        Self {
            neg: false,
            digits: Vec::new(),
            weight: 0,
            dscale,
            special: NumericSpecial::Normal,
        }
    }

    pub fn nan() -> Self {
        Self {
            neg: false,
            digits: Vec::new(),
            weight: 0,
            dscale: 0,
            special: NumericSpecial::NaN,
        }
    }

    pub fn pos_inf() -> Self {
        Self {
            neg: false,
            digits: Vec::new(),
            weight: 0,
            dscale: 0,
            special: NumericSpecial::PosInf,
        }
    }

    pub fn neg_inf() -> Self {
        Self {
            neg: true,
            digits: Vec::new(),
            weight: 0,
            dscale: 0,
            special: NumericSpecial::NegInf,
        }
    }

    pub fn is_zero(&self) -> bool {
        self.special == NumericSpecial::Normal && self.digits.is_empty()
    }

    pub fn is_nan(&self) -> bool {
        self.special == NumericSpecial::NaN
    }

    pub fn is_finite(&self) -> bool {
        self.special == NumericSpecial::Normal
    }

    pub fn from_i64(n: i64) -> Self {
        Self::from_i128(i128::from(n))
    }

    pub fn from_i128(n: i128) -> Self {
        if n == 0 {
            return Self::zero();
        }
        let neg = n < 0;
        let mut u = n.unsigned_abs();
        let mut rev = Vec::new();
        while u > 0 {
            rev.push((u % NBASE as u128) as u16);
            u /= NBASE as u128;
        }
        rev.reverse();
        let weight = (rev.len() as i16) - 1;
        let mut out = Self {
            neg,
            digits: rev,
            weight,
            dscale: 0,
            special: NumericSpecial::Normal,
        };
        out.normalize();
        out
    }

    pub fn from_f64(f: f64) -> SqlResult<Self> {
        if f.is_nan() {
            return Ok(Self::nan());
        }
        if f.is_infinite() {
            return Ok(if f.is_sign_positive() {
                Self::pos_inf()
            } else {
                Self::neg_inf()
            });
        }
        // Use Rust's shortest exact decimal representation for floats
        Self::parse(&format!("{f}"))
    }

    pub fn parse(raw: &str) -> SqlResult<Self> {
        let s = raw.trim();
        if s.is_empty() {
            return Err(SqlError::invalid_value(
                "invalid input syntax for type numeric: \"\"",
            ));
        }
        let lower = s.to_ascii_lowercase();
        if lower == "nan" {
            return Ok(Self::nan());
        }
        if matches!(lower.as_str(), "infinity" | "+infinity" | "inf" | "+inf") {
            return Ok(Self::pos_inf());
        }
        if matches!(lower.as_str(), "-infinity" | "-inf") {
            return Ok(Self::neg_inf());
        }

        let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
            (true, r)
        } else if let Some(r) = s.strip_prefix('+') {
            (false, r)
        } else {
            (false, s)
        };

        // Split optional exponent
        let (mantissa, exp): (&str, i32) = if let Some(pos) = rest.find(['e', 'E']) {
            let e_str = &rest[pos + 1..];
            let e: i32 = e_str.parse().map_err(|_| {
                SqlError::invalid_value(format!("invalid input syntax for type numeric: \"{raw}\""))
            })?;
            (&rest[..pos], e)
        } else {
            (rest, 0)
        };

        let (int_part, frac_part) = if let Some(dot) = mantissa.find('.') {
            (&mantissa[..dot], &mantissa[dot + 1..])
        } else {
            (mantissa, "")
        };

        if int_part.is_empty() && frac_part.is_empty() {
            return Err(SqlError::invalid_value(format!(
                "invalid input syntax for type numeric: \"{raw}\""
            )));
        }
        if !int_part.bytes().all(|b| b.is_ascii_digit())
            || !frac_part.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(SqlError::invalid_value(format!(
                "invalid input syntax for type numeric: \"{raw}\""
            )));
        }

        // Collect all decimal digits and compute decimal exponent of the last digit.
        let mut dec_digits: Vec<u8> = Vec::with_capacity(int_part.len() + frac_part.len());
        for b in int_part.bytes().chain(frac_part.bytes()) {
            dec_digits.push(b - b'0');
        }
        // Display scale = max(0, frac_part.len() - exp)
        let exp_i64 = exp as i64;
        let dscale_i64 = (frac_part.len() as i64) - exp_i64;
        let dscale = dscale_i64.clamp(0, 16_383) as u16;

        // Position of decimal point relative to dec_digits:
        let int_len_eff = (int_part.len() as i64) + exp_i64;

        // Strip leading and trailing zero decimal digits to avoid giant allocations on `0e1000`
        let first_nz = dec_digits.iter().position(|&d| d != 0);
        let Some(first_nz) = first_nz else {
            return Ok(Self::zero_with_scale(dscale));
        };
        let last_nz = dec_digits.iter().rposition(|&d| d != 0).unwrap();
        let trimmed = &dec_digits[first_nz..=last_nz];
        // Power of 10 of trimmed[0]:
        let ms_pow10 = int_len_eff - 1 - (first_nz as i64);

        // Group decimal digits into base-10000 groups aligned at 10^0 boundary.
        // Group index g covers powers [4g, 4g+3].
        let ls_pow10 = ms_pow10 - (trimmed.len() as i64 - 1);
        let ms_group = ms_pow10.div_euclid(4);
        let ls_group = ls_pow10.div_euclid(4);
        if !(-16_383..=16_383).contains(&ms_group) || !(-16_383..=16_383).contains(&ls_group) {
            return Err(SqlError::invalid_value(format!(
                "numeric field overflow: \"{raw}\""
            )));
        }
        let ms_pow10 = ms_pow10 as i32;
        let ms_group = ms_group as i32;
        let ls_group = ls_group as i32;

        let num_groups = (ms_group - ls_group + 1) as usize;
        let mut digits = vec![0u16; num_groups];
        let pow10_table = [1u16, 10, 100, 1000];
        for (i, &d) in trimmed.iter().enumerate() {
            if d == 0 {
                continue;
            }
            let p = ms_pow10 - (i as i32);
            let g = p.div_euclid(4);
            let rem = p.rem_euclid(4) as usize;
            let idx = (ms_group - g) as usize;
            digits[idx] += (d as u16) * pow10_table[rem];
        }

        let mut out = Self {
            neg,
            digits,
            weight: ms_group as i16,
            dscale,
            special: NumericSpecial::Normal,
        };
        out.normalize();
        Ok(out)
    }

    fn normalize(&mut self) {
        if self.special != NumericSpecial::Normal {
            self.digits.clear();
            self.weight = 0;
            self.dscale = 0;
            self.neg = self.special == NumericSpecial::NegInf;
            return;
        }
        // Strip leading zeros
        let mut lead = 0usize;
        while lead < self.digits.len() && self.digits[lead] == 0 {
            lead += 1;
        }
        if lead > 0 {
            self.digits.drain(0..lead);
            self.weight = self.weight.saturating_sub(lead as i16);
        }
        // Strip trailing zeros
        while self.digits.last() == Some(&0) {
            self.digits.pop();
        }
        if self.digits.is_empty() {
            self.neg = false;
            self.weight = 0;
        }
    }

    /// Return the digit at base-10,000 position `g` (0 if out of range).
    #[inline]
    fn digit_at(&self, g: i32) -> u16 {
        let w = self.weight as i32;
        if g > w {
            return 0;
        }
        let idx = (w - g) as usize;
        self.digits.get(idx).copied().unwrap_or(0)
    }

    pub fn neg(&self) -> Self {
        match self.special {
            NumericSpecial::NaN => Self::nan(),
            NumericSpecial::PosInf => Self::neg_inf(),
            NumericSpecial::NegInf => Self::pos_inf(),
            NumericSpecial::Normal => {
                if self.is_zero() {
                    self.clone()
                } else {
                    let mut c = self.clone();
                    c.neg = !c.neg;
                    c
                }
            }
        }
    }

    pub fn abs(&self) -> Self {
        match self.special {
            NumericSpecial::NaN => Self::nan(),
            NumericSpecial::PosInf | NumericSpecial::NegInf => Self::pos_inf(),
            NumericSpecial::Normal => {
                let mut c = self.clone();
                c.neg = false;
                c
            }
        }
    }

    /// Compare magnitudes of two finite numbers.
    fn cmp_abs(&self, other: &Self) -> Ordering {
        match (self.digits.is_empty(), other.digits.is_empty()) {
            (true, true) => return Ordering::Equal,
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            (false, false) => {}
        }
        match self.weight.cmp(&other.weight) {
            Ordering::Equal => {}
            ord => return ord,
        }
        let n = self.digits.len().max(other.digits.len());
        for i in 0..n {
            let a = self.digits.get(i).copied().unwrap_or(0);
            let b = other.digits.get(i).copied().unwrap_or(0);
            match a.cmp(&b) {
                Ordering::Equal => {}
                ord => return ord,
            }
        }
        Ordering::Equal
    }

    fn add_abs(a: &Self, b: &Self, neg: bool, dscale: u16) -> Self {
        if a.digits.is_empty() {
            let mut r = b.clone();
            r.neg = !r.digits.is_empty() && neg;
            r.dscale = dscale;
            return r;
        }
        if b.digits.is_empty() {
            let mut r = a.clone();
            r.neg = !r.digits.is_empty() && neg;
            r.dscale = dscale;
            return r;
        }
        let a_ls = (a.weight as i32) - (a.digits.len() as i32) + 1;
        let b_ls = (b.weight as i32) - (b.digits.len() as i32) + 1;
        let hi = (a.weight as i32).max(b.weight as i32);
        let lo = a_ls.min(b_ls);
        let len = (hi - lo + 1) as usize;
        let mut out = vec![0u16; len + 1];
        let mut carry = 0u32;
        for g in lo..=hi {
            let sum = (a.digit_at(g) as u32) + (b.digit_at(g) as u32) + carry;
            let idx = (hi - g + 1) as usize;
            out[idx] = (sum % NBASE) as u16;
            carry = sum / NBASE;
        }
        out[0] = carry as u16;
        let mut r = Self {
            neg,
            digits: out,
            weight: (hi + 1) as i16,
            dscale,
            special: NumericSpecial::Normal,
        };
        r.normalize();
        r
    }

    /// Compute `|a| - |b|` assuming `|a| >= |b|`.
    fn sub_abs(a: &Self, b: &Self, neg: bool, dscale: u16) -> Self {
        let a_ls = (a.weight as i32) - (a.digits.len() as i32) + 1;
        let b_ls = if b.digits.is_empty() {
            a_ls
        } else {
            (b.weight as i32) - (b.digits.len() as i32) + 1
        };
        let hi = a.weight as i32;
        let lo = a_ls.min(b_ls);
        let len = (hi - lo + 1) as usize;
        let mut out = vec![0u16; len];
        let mut borrow = 0i32;
        for g in lo..=hi {
            let mut diff = (a.digit_at(g) as i32) - (b.digit_at(g) as i32) - borrow;
            if diff < 0 {
                diff += NBASE as i32;
                borrow = 1;
            } else {
                borrow = 0;
            }
            let idx = (hi - g) as usize;
            out[idx] = diff as u16;
        }
        let mut r = Self {
            neg,
            digits: out,
            weight: hi as i16,
            dscale,
            special: NumericSpecial::Normal,
        };
        r.normalize();
        r
    }

    pub fn add(&self, other: &Self) -> Self {
        match (self.special, other.special) {
            (NumericSpecial::NaN, _) | (_, NumericSpecial::NaN) => return Self::nan(),
            (NumericSpecial::PosInf, NumericSpecial::NegInf)
            | (NumericSpecial::NegInf, NumericSpecial::PosInf) => return Self::nan(),
            (NumericSpecial::PosInf, _) | (_, NumericSpecial::PosInf) => return Self::pos_inf(),
            (NumericSpecial::NegInf, _) | (_, NumericSpecial::NegInf) => return Self::neg_inf(),
            (NumericSpecial::Normal, NumericSpecial::Normal) => {}
        }
        let dscale = self.dscale.max(other.dscale);
        if self.neg == other.neg {
            Self::add_abs(self, other, self.neg, dscale)
        } else {
            match self.cmp_abs(other) {
                Ordering::Equal => Self::zero_with_scale(dscale),
                Ordering::Greater => Self::sub_abs(self, other, self.neg, dscale),
                Ordering::Less => Self::sub_abs(other, self, other.neg, dscale),
            }
        }
    }

    pub fn sub(&self, other: &Self) -> Self {
        self.add(&other.neg())
    }

    pub fn mul(&self, other: &Self) -> Self {
        match (self.special, other.special) {
            (NumericSpecial::NaN, _) | (_, NumericSpecial::NaN) => return Self::nan(),
            (NumericSpecial::Normal, NumericSpecial::PosInf | NumericSpecial::NegInf)
                if self.is_zero() =>
            {
                return Self::nan();
            }
            (NumericSpecial::PosInf | NumericSpecial::NegInf, NumericSpecial::Normal)
                if other.is_zero() =>
            {
                return Self::nan();
            }
            (NumericSpecial::Normal, NumericSpecial::Normal) => {}
            _ => {
                let neg = self.neg ^ other.neg;
                return if neg {
                    Self::neg_inf()
                } else {
                    Self::pos_inf()
                };
            }
        }
        let dscale = self.dscale.saturating_add(other.dscale).min(16_383);
        if self.is_zero() || other.is_zero() {
            return Self::zero_with_scale(dscale);
        }
        let n = self.digits.len();
        let m = other.digits.len();
        let mut acc = vec![0u64; n + m];
        for (i, &da) in self.digits.iter().enumerate() {
            let da = da as u64;
            for (j, &db) in other.digits.iter().enumerate() {
                acc[i + j + 1] += da * (db as u64);
            }
        }
        let mut carry = 0u64;
        let mut digits = vec![0u16; n + m];
        for i in (0..(n + m)).rev() {
            let v = acc[i] + carry;
            digits[i] = (v % NBASE as u64) as u16;
            carry = v / NBASE as u64;
        }
        let mut r = Self {
            neg: self.neg ^ other.neg,
            digits,
            weight: self.weight.saturating_add(other.weight).saturating_add(1),
            dscale,
            special: NumericSpecial::Normal,
        };
        r.normalize();
        r
    }

    /// Exact PostgreSQL-compatible division (`select_div_scale`).
    pub fn div(&self, other: &Self) -> SqlResult<Self> {
        if self.is_nan() || other.is_nan() {
            return Ok(Self::nan());
        }
        if other.is_zero() {
            return Err(SqlError::division_by_zero());
        }
        match (self.special, other.special) {
            (
                NumericSpecial::PosInf | NumericSpecial::NegInf,
                NumericSpecial::PosInf | NumericSpecial::NegInf,
            ) => return Ok(Self::nan()),
            (NumericSpecial::PosInf | NumericSpecial::NegInf, NumericSpecial::Normal) => {
                return Ok(if self.neg ^ other.neg {
                    Self::neg_inf()
                } else {
                    Self::pos_inf()
                });
            }
            (NumericSpecial::Normal, NumericSpecial::PosInf | NumericSpecial::NegInf) => {
                return Ok(Self::zero());
            }
            _ => {}
        }

        // PostgreSQL's `select_div_scale`: at least 16 significant digits.
        let first = |n: &Self| (n.weight as i32, n.digits.first().copied().unwrap_or(0));
        let ((w1, d1), (w2, d2)) = if self.is_zero() {
            ((0, 0), first(other))
        } else {
            (first(self), first(other))
        };
        let qweight = w1 - w2 - i32::from(d1 <= d2);
        let rscale = (16 - qweight * 4)
            .max(self.dscale as i32)
            .max(other.dscale as i32)
            .clamp(0, 1000) as u16;

        self.div_with_scale(other, rscale)
    }

    /// Divide `self / other` and either round half-away-from-zero or truncate to `rscale` decimal digits.
    fn div_internal(&self, other: &Self, rscale: u16, round_result: bool) -> SqlResult<Self> {
        if other.is_zero() {
            return Err(SqlError::division_by_zero());
        }
        if self.is_zero() {
            return Ok(Self::zero_with_scale(rscale));
        }

        // Compute base-10,000 long division with 2 guard groups beyond rscale.
        let rweight = self.weight as i32 - other.weight as i32;
        let min_q_group = -((rscale as i32 + 3) / 4) - 2;
        if rweight < min_q_group {
            return Ok(Self::zero_with_scale(rscale));
        }
        let q_len = (rweight - min_q_group + 1).max(1) as usize;
        let neg = self.neg ^ other.neg;

        // Normalize divisor: `div` = other.digits (base 10000), length dlen
        let d = &other.digits;
        let dlen = d.len();

        // Build dividend aligned so that dividend[0] corresponds to weight `self.weight`
        // and we have enough trailing zeros to generate `q_len` quotient digits.
        let needed_a_len = (q_len + dlen).max(self.digits.len());
        let mut rem: Vec<u32> = vec![0u32; needed_a_len + 1];
        for (i, &dig) in self.digits.iter().enumerate() {
            rem[i + 1] = dig as u32;
        }

        let mut q_digits = vec![0u16; q_len];

        if dlen == 1 {
            let dv = d[0] as u64;
            let mut cur = 0u64;
            for qi in 0..q_len {
                cur = cur * (NBASE as u64) + (rem[qi + 1] as u64);
                q_digits[qi] = (cur / dv) as u16;
                cur %= dv;
            }
        } else {
            // Knuth D-style normalized base-10000 division
            let norm = NBASE / (d[0] as u32 + 1);
            let mut u = rem;
            let mut v = vec![0u32; dlen];
            if norm > 1 {
                let mut carry = 0u32;
                for i in (0..dlen).rev() {
                    let prod = (d[i] as u32) * norm + carry;
                    v[i] = prod % NBASE;
                    carry = prod / NBASE;
                }
                let mut carry = 0u32;
                for i in (0..u.len()).rev() {
                    let prod = u[i] * norm + carry;
                    u[i] = prod % NBASE;
                    carry = prod / NBASE;
                }
            } else {
                for i in 0..dlen {
                    v[i] = d[i] as u32;
                }
            }

            let v0 = v[0] as u64;
            let v1 = v[1] as u64;
            for qi in 0..q_len {
                let u0 = u[qi] as u64;
                let u1 = u[qi + 1] as u64;
                let u2 = u[qi + 2] as u64;
                let mut qhat = (u0 * NBASE as u64 + u1) / v0;
                let mut rhat = (u0 * NBASE as u64 + u1) % v0;
                if qhat >= NBASE as u64 {
                    qhat = NBASE as u64 - 1;
                    rhat = u0 * NBASE as u64 + u1 - qhat * v0;
                }
                while rhat < NBASE as u64 && qhat * v1 > rhat * NBASE as u64 + u2 {
                    qhat -= 1;
                    rhat += v0;
                }
                // Multiply and subtract qhat * v from u[qi..=qi+dlen]
                let mut borrow = 0i64;
                for j in (0..dlen).rev() {
                    let prod = qhat * (v[j] as u64);
                    let sub = (u[qi + j + 1] as i64) - (prod % NBASE as u64) as i64 - borrow;
                    if sub < 0 {
                        let k = (-sub + NBASE as i64 - 1) / NBASE as i64;
                        u[qi + j + 1] = (sub + k * NBASE as i64) as u32;
                        borrow = (prod / NBASE as u64) as i64 + k;
                    } else {
                        u[qi + j + 1] = sub as u32;
                        borrow = (prod / NBASE as u64) as i64;
                    }
                }
                let final_sub = (u[qi] as i64) - borrow;
                if final_sub < 0 {
                    // Add back v once
                    qhat -= 1;
                    let mut carry = 0u32;
                    for j in (0..dlen).rev() {
                        let sum = u[qi + j + 1] + v[j] + carry;
                        u[qi + j + 1] = sum % NBASE;
                        carry = sum / NBASE;
                    }
                    u[qi] = (final_sub + carry as i64) as u32;
                } else {
                    u[qi] = final_sub as u32;
                }
                q_digits[qi] = qhat as u16;
            }
        }

        let mut raw = Self {
            neg,
            digits: q_digits,
            weight: rweight as i16,
            dscale: rscale,
            special: NumericSpecial::Normal,
        };
        raw.normalize();
        if round_result {
            Ok(raw.round(rscale as i32))
        } else {
            Ok(raw.trunc(rscale as i32))
        }
    }

    /// Divide `self / other` and round half-away-from-zero to `rscale` decimal fractional digits.
    pub fn div_with_scale(&self, other: &Self, rscale: u16) -> SqlResult<Self> {
        self.div_internal(other, rscale, true)
    }

    pub fn rem(&self, other: &Self) -> SqlResult<Self> {
        if self.is_nan() || other.is_nan() {
            return Ok(Self::nan());
        }
        if other.is_zero() {
            return Err(SqlError::division_by_zero());
        }
        if !self.is_finite() {
            return Ok(Self::nan());
        }
        if !other.is_finite() {
            return Ok(self.clone());
        }
        // Truncating integer quotient (NO rounding — prevents `99999 % 100000 == -1`!).
        let q = self.div_internal(other, 0, false)?;
        let prod = q.mul(other);
        let mut r = self.sub(&prod);
        // Guard against any 1-ULP underestimate from long division
        let abs_other = other.abs();
        while !r.is_zero() && r.abs().cmp(&abs_other) != Ordering::Less {
            if r.neg == self.neg {
                r = if self.neg {
                    r.add(&abs_other)
                } else {
                    r.sub(&abs_other)
                };
            } else {
                break;
            }
        }
        r.dscale = self.dscale.max(other.dscale);
        Ok(r)
    }

    /// Round half-away-from-zero to `scale` decimal digits (negative scale rounds left of decimal).
    pub fn round(&self, scale: i32) -> Self {
        if !self.is_finite() {
            return self.clone();
        }
        let new_dscale = scale.clamp(0, 16_383) as u16;
        if self.is_zero() {
            return Self::zero_with_scale(new_dscale);
        }

        // Convert to decimal digits aligned around 10^0, round, rebuild.
        let mut r = self.round_or_trunc_internal(scale, true);
        r.dscale = new_dscale;
        r
    }

    /// Truncate toward zero to `scale` decimal digits.
    pub fn trunc(&self, scale: i32) -> Self {
        if !self.is_finite() {
            return self.clone();
        }
        let new_dscale = scale.clamp(0, 16_383) as u16;
        if self.is_zero() {
            return Self::zero_with_scale(new_dscale);
        }
        let mut r = self.round_or_trunc_internal(scale, false);
        r.dscale = new_dscale;
        r
    }

    pub fn ceil(&self) -> Self {
        if !self.is_finite() || self.is_zero() {
            return self.trunc(0);
        }
        let t = self.trunc(0);
        if !self.neg && self > &t {
            t.add(&Self::from_i64(1))
        } else {
            t
        }
    }

    pub fn floor(&self) -> Self {
        if !self.is_finite() || self.is_zero() {
            return self.trunc(0);
        }
        let t = self.trunc(0);
        if self.neg && self < &t {
            t.sub(&Self::from_i64(1))
        } else {
            t
        }
    }

    fn round_or_trunc_internal(&self, scale: i32, round_half_up: bool) -> Self {
        // Cutoff power of 10: keep powers >= cutoff = -scale.
        let cutoff_pow10 = -scale;
        let ls_group = (self.weight as i32) - (self.digits.len() as i32) + 1;
        let ls_pow10 = ls_group * 4;
        if ls_pow10 >= cutoff_pow10 {
            return self.clone();
        }

        // Group containing cutoff_pow10
        let cutoff_group = cutoff_pow10.div_euclid(4);
        let cutoff_rem = cutoff_pow10.rem_euclid(4) as u32; // 0..=3 within cutoff_group

        if cutoff_group > self.weight as i32 {
            // Even the most significant digit is below cutoff; check if we round up to 10^cutoff
            if !round_half_up {
                return Self::zero();
            }
            // Check digit at cutoff_pow10 - 1
            let half_pow10 = cutoff_pow10 - 1;
            let half_group = half_pow10.div_euclid(4);
            let half_rem = half_pow10.rem_euclid(4) as u32;
            let d = (self.digit_at(half_group) as u32 / 10u32.pow(half_rem)) % 10;
            if d >= 5 {
                let mut res = Self {
                    neg: self.neg,
                    digits: vec![10u16.pow(cutoff_rem)],
                    weight: cutoff_group as i16,
                    dscale: 0,
                    special: NumericSpecial::Normal,
                };
                res.normalize();
                return res;
            }
            return Self::zero();
        }

        let keep_len = ((self.weight as i32) - cutoff_group + 1) as usize;
        let mut new_digits = Vec::with_capacity(keep_len + 1);
        for i in 0..keep_len {
            new_digits.push(self.digits.get(i).copied().unwrap_or(0));
        }

        let unit = 10u16.pow(cutoff_rem);
        let last_idx = keep_len - 1;
        let dropped_in_last = new_digits[last_idx] % unit;
        new_digits[last_idx] -= dropped_in_last;

        let mut carry_up = false;
        if round_half_up {
            if cutoff_rem > 0 {
                let half = unit / 2;
                if dropped_in_last >= half {
                    carry_up = true;
                }
            } else {
                // Check next group's top decimal digit
                let next_d = self.digits.get(keep_len).copied().unwrap_or(0);
                if next_d >= 5000 {
                    carry_up = true;
                }
            }
        }

        if carry_up {
            let mut carry = unit as u32;
            for i in (0..keep_len).rev() {
                let sum = (new_digits[i] as u32) + carry;
                if sum >= NBASE {
                    new_digits[i] = (sum - NBASE) as u16;
                    carry = 1;
                } else {
                    new_digits[i] = sum as u16;
                    carry = 0;
                    break;
                }
            }
            if carry > 0 {
                new_digits.insert(0, carry as u16);
                let mut res = Self {
                    neg: self.neg,
                    digits: new_digits,
                    weight: self.weight.saturating_add(1),
                    dscale: 0,
                    special: NumericSpecial::Normal,
                };
                res.normalize();
                return res;
            }
        }

        let mut res = Self {
            neg: self.neg,
            digits: new_digits,
            weight: self.weight,
            dscale: 0,
            special: NumericSpecial::Normal,
        };
        res.normalize();
        res
    }

    /// Apply PostgreSQL `NUMERIC(precision, scale)` typmod coercion.
    pub fn apply_precision_scale(
        &self,
        precision: Option<u16>,
        scale: Option<u16>,
    ) -> SqlResult<Self> {
        if !self.is_finite() {
            return Ok(self.clone());
        }
        let eff_scale = if precision.is_some() {
            Some(scale.unwrap_or(0))
        } else {
            scale
        };
        let rounded = if let Some(s) = eff_scale {
            self.round(s as i32)
        } else {
            self.clone()
        };
        if let Some(p) = precision {
            let s = scale.unwrap_or(0);
            let max_int_digits = p.saturating_sub(s) as i32;
            if !rounded.is_zero() {
                let int_digits = rounded.integer_digit_count();
                if int_digits > max_int_digits {
                    let limit = match max_int_digits {
                        0 => "1".into(),
                        n => format!("10^{n}"),
                    };
                    let detail = format!(
                        "A field with precision {p}, scale {s} must round to an absolute value \
                         less than {limit}."
                    );
                    let e = SqlError::numeric_overflow("numeric field overflow".to_string());
                    return Err(e.with_detail(detail));
                }
            }
        }
        Ok(rounded)
    }

    fn integer_digit_count(&self) -> i32 {
        if self.digits.is_empty() || self.weight < 0 {
            return 0;
        }
        let first = self.digits[0];
        let first_len = if first >= 1000 {
            4
        } else if first >= 100 {
            3
        } else if first >= 10 {
            2
        } else {
            1
        };
        (self.weight as i32) * 4 + first_len
    }

    pub fn to_f64(&self) -> f64 {
        match self.special {
            NumericSpecial::NaN => f64::NAN,
            NumericSpecial::PosInf => f64::INFINITY,
            NumericSpecial::NegInf => f64::NEG_INFINITY,
            NumericSpecial::Normal => self.to_pg_text().parse::<f64>().unwrap_or(0.0),
        }
    }

    pub fn to_i64(&self) -> SqlResult<i64> {
        if !self.is_finite() {
            return Err(SqlError::Pg {
                code: "0A000",
                message: "cannot convert NaN or infinity to integer".into(),
            });
        }
        let rounded = self.round(0);
        rounded
            .to_pg_text()
            .parse::<i64>()
            .map_err(|_| SqlError::out_of_range("bigint"))
    }

    pub fn to_pg_text(&self) -> String {
        match self.special {
            NumericSpecial::NaN => return "NaN".into(),
            NumericSpecial::PosInf => return "Infinity".into(),
            NumericSpecial::NegInf => return "-Infinity".into(),
            NumericSpecial::Normal => {}
        }

        let mut out = String::new();
        if self.neg && !self.digits.is_empty() {
            out.push('-');
        }

        // Integer part (groups >= 0)
        if self.digits.is_empty() || self.weight < 0 {
            out.push('0');
        } else {
            for g in (0..=(self.weight as i32)).rev() {
                let d = self.digit_at(g);
                if g == self.weight as i32 {
                    out.push_str(&d.to_string());
                } else {
                    out.push_str(&format!("{d:04}"));
                }
            }
        }

        // Fractional part: emit at least `dscale` digits (and all non-zero digits if more exist)
        let ls_group = if self.digits.is_empty() {
            0
        } else {
            (self.weight as i32) - (self.digits.len() as i32) + 1
        };
        let min_frac_digits = if ls_group < 0 {
            ((-ls_group) * DEC_DIGITS as i32) as usize
        } else {
            0
        };
        let target_dscale = self.dscale as usize;

        if target_dscale > 0 || min_frac_digits > 0 {
            let mut frac = String::new();
            let groups_needed = target_dscale.max(min_frac_digits).div_ceil(DEC_DIGITS);
            for k in 1..=(groups_needed as i32) {
                let d = self.digit_at(-k);
                frac.push_str(&format!("{d:04}"));
            }
            // Trim trailing zeros down to target_dscale (never below non-zero digits)
            let last_nz = frac
                .bytes()
                .rposition(|b| b != b'0')
                .map(|i| i + 1)
                .unwrap_or(0);
            let final_len = target_dscale.max(last_nz);
            if final_len > 0 {
                frac.truncate(final_len);
                out.push('.');
                out.push_str(&frac);
            }
        }

        out
    }

    /// Encode into PostgreSQL Wire Protocol v3 binary `NUMERIC` format (OID 1700).
    pub fn to_pg_binary(&self) -> Vec<u8> {
        let sign = match self.special {
            NumericSpecial::NaN => NUMERIC_NAN,
            NumericSpecial::PosInf => NUMERIC_PINF,
            NumericSpecial::NegInf => NUMERIC_NINF,
            NumericSpecial::Normal => {
                if self.neg {
                    NUMERIC_NEG
                } else {
                    NUMERIC_POS
                }
            }
        };
        let ndigits = self.digits.len() as u16;
        let mut out = Vec::with_capacity(8 + self.digits.len() * 2);
        out.extend_from_slice(&ndigits.to_be_bytes());
        out.extend_from_slice(&self.weight.to_be_bytes());
        out.extend_from_slice(&sign.to_be_bytes());
        out.extend_from_slice(&self.dscale.to_be_bytes());
        for &d in &self.digits {
            out.extend_from_slice(&d.to_be_bytes());
        }
        out
    }

    /// Decode from PostgreSQL Wire Protocol v3 binary `NUMERIC` format (OID 1700).
    pub fn from_pg_binary(bytes: &[u8]) -> SqlResult<Self> {
        if bytes.len() < 8 {
            return Err(SqlError::invalid_value("invalid binary numeric header"));
        }
        let ndigits = u16::from_be_bytes([bytes[0], bytes[1]]) as usize;
        let weight = i16::from_be_bytes([bytes[2], bytes[3]]);
        let sign = u16::from_be_bytes([bytes[4], bytes[5]]);
        let dscale = u16::from_be_bytes([bytes[6], bytes[7]]);
        if bytes.len() != 8 + ndigits * 2 {
            return Err(SqlError::invalid_value("invalid binary numeric length"));
        }
        match sign {
            NUMERIC_NAN => return Ok(Self::nan()),
            NUMERIC_PINF => return Ok(Self::pos_inf()),
            NUMERIC_NINF => return Ok(Self::neg_inf()),
            NUMERIC_POS | NUMERIC_NEG => {}
            _ => {
                return Err(SqlError::invalid_value(format!(
                    "invalid binary numeric sign: 0x{sign:04x}"
                )));
            }
        }
        let mut digits = Vec::with_capacity(ndigits);
        for i in 0..ndigits {
            let off = 8 + i * 2;
            let d = u16::from_be_bytes([bytes[off], bytes[off + 1]]);
            if d >= NBASE as u16 {
                return Err(SqlError::invalid_value("invalid binary numeric digit"));
            }
            digits.push(d);
        }
        let mut out = Self {
            neg: sign == NUMERIC_NEG,
            digits,
            weight,
            dscale,
            special: NumericSpecial::Normal,
        };
        out.normalize();
        Ok(out)
    }

    /// Order-preserving binary sort key encoding for `kvist-store` B+Tree indexes & PKs.
    pub fn encode_sort_key(&self, out: &mut Vec<u8>) {
        match self.special {
            NumericSpecial::NegInf => out.push(0x00),
            NumericSpecial::PosInf => out.push(0x40),
            NumericSpecial::NaN => out.push(0x50),
            NumericSpecial::Normal if self.is_zero() => out.push(0x20),
            NumericSpecial::Normal if self.neg => {
                out.push(0x10);
                let w_ord = (self.weight as u16) ^ 0x8000;
                out.extend_from_slice(&(!w_ord).to_be_bytes());
                for &d in &self.digits {
                    out.extend_from_slice(&(!(d + 1)).to_be_bytes());
                }
                out.extend_from_slice(&0xFFFFu16.to_be_bytes());
            }
            NumericSpecial::Normal => {
                out.push(0x30);
                let w_ord = (self.weight as u16) ^ 0x8000;
                out.extend_from_slice(&w_ord.to_be_bytes());
                for &d in &self.digits {
                    out.extend_from_slice(&(d + 1).to_be_bytes());
                }
                out.extend_from_slice(&0x0000u16.to_be_bytes());
            }
        }
    }
}

impl PartialEq for PgNumeric {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for PgNumeric {}

impl Hash for PgNumeric {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.special.hash(state);
        if self.special == NumericSpecial::Normal {
            if self.digits.is_empty() {
                0u8.hash(state);
            } else {
                self.neg.hash(state);
                self.weight.hash(state);
                self.digits.hash(state);
            }
        }
    }
}

impl PartialOrd for PgNumeric {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for PgNumeric {
    fn cmp(&self, other: &Self) -> Ordering {
        let rank = |n: &Self| -> u8 {
            match n.special {
                NumericSpecial::NegInf => 0,
                NumericSpecial::Normal if n.neg && !n.is_zero() => 1,
                NumericSpecial::Normal if n.is_zero() => 2,
                NumericSpecial::Normal => 3,
                NumericSpecial::PosInf => 4,
                NumericSpecial::NaN => 5,
            }
        };
        let ra = rank(self);
        let rb = rank(other);
        if ra != rb {
            return ra.cmp(&rb);
        }
        if ra == 1 {
            // Both negative finite: reverse magnitude order
            other.cmp_abs(self)
        } else if ra == 3 {
            // Both positive finite
            self.cmp_abs(other)
        } else {
            Ordering::Equal
        }
    }
}

impl fmt::Display for PgNumeric {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_pg_text())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_decimal_arithmetic_and_precision() {
        let a = PgNumeric::parse("0.1").unwrap();
        let b = PgNumeric::parse("0.2").unwrap();
        let c = PgNumeric::parse("0.3").unwrap();
        assert_eq!(a.add(&b), c);
        assert_eq!(a.add(&b).to_pg_text(), "0.3");

        // 40-digit exact multiplication (far beyond f64 / i128)
        let big1 = PgNumeric::parse("123456789012345678901234567890.1234567890").unwrap();
        let big2 = PgNumeric::parse("2").unwrap();
        assert_eq!(
            big1.mul(&big2).to_pg_text(),
            "246913578024691357802469135780.2469135780"
        );

        // Exact division & remainder
        let ten = PgNumeric::parse("10.00").unwrap();
        let four = PgNumeric::parse("4").unwrap();
        assert_eq!(ten.div(&four).unwrap().round(2).to_pg_text(), "2.50");
        assert_eq!(
            PgNumeric::parse("10.50")
                .unwrap()
                .rem(&PgNumeric::parse("3").unwrap())
                .unwrap()
                .to_pg_text(),
            "1.50"
        );

        // Binary wire roundtrip
        let neg = PgNumeric::parse("-987654321.0050").unwrap();
        let bin = neg.to_pg_binary();
        let dec = PgNumeric::from_pg_binary(&bin).unwrap();
        assert_eq!(dec, neg);
        assert_eq!(dec.to_pg_text(), "-987654321.0050");
    }

    #[test]
    fn sort_key_preserves_total_order() {
        let vals = [
            "-Infinity",
            "-100000.5",
            "-10000",
            "-2",
            "-1.5",
            "-1",
            "-0.5",
            "-0.0001",
            "0",
            "0.0001",
            "0.5",
            "1",
            "1.5",
            "2",
            "10000",
            "100000.5",
            "Infinity",
            "NaN",
        ];
        let parsed: Vec<PgNumeric> = vals.iter().map(|s| PgNumeric::parse(s).unwrap()).collect();
        let keys: Vec<Vec<u8>> = parsed
            .iter()
            .map(|n| {
                let mut k = Vec::new();
                n.encode_sort_key(&mut k);
                k
            })
            .collect();
        for i in 0..keys.len() - 1 {
            assert!(
                keys[i] < keys[i + 1],
                "expected sort key for {} < {}",
                vals[i],
                vals[i + 1]
            );
        }
        // Canonical equality: 1.50 == 1.5
        let mut k1 = Vec::new();
        let mut k2 = Vec::new();
        PgNumeric::parse("1.50").unwrap().encode_sort_key(&mut k1);
        PgNumeric::parse("1.5").unwrap().encode_sort_key(&mut k2);
        assert_eq!(k1, k2);
    }
}
