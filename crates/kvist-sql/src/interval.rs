//! PostgreSQL-compatible 3-part `INTERVAL` (`months: i32, days: i32, micros: i64`).
//!
//! Supports:
//! - Full PostgreSQL standard & verbose text syntax (`'1 year 2 mons 3 days 04:05:06.789'`, `'-2 hours'`)
//! - ISO 8601 duration syntax (`'P1Y2M3DT4H5M6.5S'`, `'PT30M'`, `'P2W'`)
//! - Calendar-aware `Timestamp +/- Interval` and `Date +/- Interval` arithmetic
//! - Exact 16-byte PostgreSQL Wire Protocol v3 binary codec (`micros: i64, days: i32, months: i32`).

use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};

use chrono::{DateTime, Datelike, NaiveDate, Timelike, Utc};
use serde::{Deserialize, Serialize};

use crate::error::{SqlError, SqlResult};

pub const MICROS_PER_SEC: i64 = 1_000_000;
pub const MICROS_PER_MIN: i64 = 60 * MICROS_PER_SEC;
pub const MICROS_PER_HOUR: i64 = 60 * MICROS_PER_MIN;
pub const MICROS_PER_DAY: i64 = 24 * MICROS_PER_HOUR;

/// PostgreSQL-native 3-part interval.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct PgInterval {
    pub months: i32,
    pub days: i32,
    pub micros: i64,
}

impl PgInterval {
    pub const fn new(months: i32, days: i32, micros: i64) -> Self {
        Self {
            months,
            days,
            micros,
        }
    }

    pub fn parse(raw: &str) -> SqlResult<Self> {
        let s = raw.trim();
        if s.is_empty() {
            return Err(SqlError::invalid_value(
                "invalid input syntax for type interval: \"\"",
            ));
        }
        // ISO 8601 format: P... or -P... or +P...
        if s.starts_with('P')
            || s.starts_with('p')
            || s.starts_with("-P")
            || s.starts_with("-p")
            || s.starts_with("+P")
            || s.starts_with("+p")
        {
            return Self::parse_iso8601(s);
        }
        Self::parse_postgres(s)
    }

    fn parse_iso8601(s: &str) -> SqlResult<Self> {
        let (overall_neg, rest) = if let Some(r) = s.strip_prefix('-') {
            (true, r)
        } else if let Some(r) = s.strip_prefix('+') {
            (false, r)
        } else {
            (false, s)
        };
        let body = rest
            .strip_prefix('P')
            .or_else(|| rest.strip_prefix('p'))
            .ok_or_else(|| {
                SqlError::invalid_value(format!("invalid input syntax for type interval: \"{s}\""))
            })?;

        let mut months = 0i64;
        let mut days = 0i64;
        let mut micros = 0i64;
        let mut in_time = false;
        let bytes = body.as_bytes();
        let mut i = 0usize;
        let mut parsed_any = false;

        while i < bytes.len() {
            if bytes[i] == b'T' || bytes[i] == b't' {
                in_time = true;
                i += 1;
                continue;
            }
            let num_start = i;
            if bytes[i] == b'-' || bytes[i] == b'+' {
                i += 1;
            }
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            if i == num_start || i >= bytes.len() {
                return Err(SqlError::invalid_value(format!(
                    "invalid input syntax for type interval: \"{s}\""
                )));
            }
            let val: f64 = body[num_start..i].parse().map_err(|_| {
                SqlError::invalid_value(format!("invalid input syntax for type interval: \"{s}\""))
            })?;
            let unit = (bytes[i] as char).to_ascii_uppercase();
            i += 1;
            parsed_any = true;

            match (in_time, unit) {
                (false, 'Y') => {
                    let m = val * 12.0;
                    months += m.trunc() as i64;
                    days += ((m.fract()) * 30.0).round() as i64;
                }
                (false, 'M') => {
                    months += val.trunc() as i64;
                    days += (val.fract() * 30.0).round() as i64;
                }
                (false, 'W') => {
                    let d = val * 7.0;
                    days += d.trunc() as i64;
                    micros += (d.fract() * MICROS_PER_DAY as f64).round() as i64;
                }
                (false, 'D') => {
                    days += val.trunc() as i64;
                    micros += (val.fract() * MICROS_PER_DAY as f64).round() as i64;
                }
                (true, 'H') => {
                    micros += (val * MICROS_PER_HOUR as f64).round() as i64;
                }
                (true, 'M') => {
                    micros += (val * MICROS_PER_MIN as f64).round() as i64;
                }
                (true, 'S') => {
                    micros += (val * MICROS_PER_SEC as f64).round() as i64;
                }
                _ => {
                    return Err(SqlError::invalid_value(format!(
                        "invalid input syntax for type interval: \"{s}\""
                    )));
                }
            }
        }

        if !parsed_any {
            return Err(SqlError::invalid_value(format!(
                "invalid input syntax for type interval: \"{s}\""
            )));
        }

        let mut iv = Self::from_checked_parts(months, days, micros)?;
        if overall_neg {
            iv = iv.neg();
        }
        Ok(iv)
    }

    fn parse_postgres(s: &str) -> SqlResult<Self> {
        let mut months = 0i64;
        let mut days = 0i64;
        let mut micros = 0i64;
        let mut ago = false;

        let tokens: Vec<&str> = s
            .split(|c: char| c.is_ascii_whitespace() || c == ',')
            .filter(|t| !t.is_empty())
            .collect();
        if tokens.is_empty() {
            return Err(SqlError::invalid_value(format!(
                "invalid input syntax for type interval: \"{s}\""
            )));
        }

        let mut i = 0usize;
        while i < tokens.len() {
            let tok = tokens[i];
            if tok.eq_ignore_ascii_case("ago") {
                ago = true;
                i += 1;
                continue;
            }
            if tok.eq_ignore_ascii_case("@") {
                i += 1;
                continue;
            }
            // HH:MM:SS[.fff] or HH:MM
            if tok.contains(':') {
                micros += parse_hms_micros(tok)?;
                i += 1;
                continue;
            }
            // Split fused number+unit like `1d`, `5m`, `-2h` or space-separated `1 day`
            let (num_str, unit_opt) = split_num_unit(tok);
            let val: f64 = num_str.parse().map_err(|_| {
                SqlError::invalid_value(format!("invalid input syntax for type interval: \"{s}\""))
            })?;
            let unit = if let Some(u) = unit_opt {
                i += 1;
                u
            } else if i + 1 < tokens.len()
                && !tokens[i + 1].eq_ignore_ascii_case("ago")
                && !tokens[i + 1].contains(':')
                && !tokens[i + 1]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit() || c == '-' || c == '+')
            {
                let u = tokens[i + 1];
                i += 2;
                u
            } else if i + 1 < tokens.len() && tokens[i + 1].contains(':') {
                // PostgreSQL SQL-standard `D HH:MM:SS` syntax: bare number before `:` is days
                i += 1;
                "day"
            } else {
                i += 1;
                "second"
            };

            apply_unit(val, unit, &mut months, &mut days, &mut micros, s)?;
        }

        let mut iv = Self::from_checked_parts(months, days, micros)?;
        if ago {
            iv = iv.neg();
        }
        Ok(iv)
    }

    pub fn parse_with_unit(raw: &str, unit: &str) -> SqlResult<Self> {
        let s = raw.trim();
        if let Ok(val) = s.parse::<f64>() {
            let mut months = 0i64;
            let mut days = 0i64;
            let mut micros = 0i64;
            apply_unit(val, unit, &mut months, &mut days, &mut micros, raw)?;
            return Self::from_checked_parts(months, days, micros);
        }
        Self::parse(s)
    }

    fn from_checked_parts(months: i64, days: i64, micros: i64) -> SqlResult<Self> {
        let months = i32::try_from(months)
            .map_err(|_| SqlError::invalid_value("interval field value out of range"))?;
        let days = i32::try_from(days)
            .map_err(|_| SqlError::invalid_value("interval field value out of range"))?;
        Ok(Self {
            months,
            days,
            micros,
        })
    }

    #[allow(clippy::should_implement_trait)]
    pub fn neg(self) -> Self {
        Self {
            months: self.months.wrapping_neg(),
            days: self.days.wrapping_neg(),
            micros: self.micros.wrapping_neg(),
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn add(self, other: Self) -> Self {
        Self {
            months: self.months.saturating_add(other.months),
            days: self.days.saturating_add(other.days),
            micros: self.micros.saturating_add(other.micros),
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn sub(self, other: Self) -> Self {
        Self {
            months: self.months.saturating_sub(other.months),
            days: self.days.saturating_sub(other.days),
            micros: self.micros.saturating_sub(other.micros),
        }
    }

    pub fn scale(self, factor: f64) -> SqlResult<Self> {
        if !factor.is_finite() {
            return Err(SqlError::invalid_value("interval out of range"));
        }
        let m_total = (self.months as f64) * factor;
        let months = m_total.trunc() as i32;
        let rem_days_from_months = m_total.fract() * 30.0;

        let d_total = (self.days as f64) * factor + rem_days_from_months;
        let days = d_total.trunc() as i32;
        let rem_micros_from_days = d_total.fract() * (MICROS_PER_DAY as f64);

        let micros = ((self.micros as f64) * factor + rem_micros_from_days).round() as i64;
        Ok(Self {
            months,
            days,
            micros,
        })
    }

    pub fn div_scalar(self, divisor: f64) -> SqlResult<Self> {
        if divisor == 0.0 {
            return Err(SqlError::division_by_zero());
        }
        self.scale(1.0 / divisor)
    }

    /// Calendar-accurate `timestamp_micros + interval` matching PostgreSQL month clamping.
    pub fn add_to_timestamp_us(self, ts_us: i64) -> SqlResult<i64> {
        let secs = ts_us.div_euclid(MICROS_PER_SEC);
        let sub_us = ts_us.rem_euclid(MICROS_PER_SEC) as u32;
        let dt = DateTime::<Utc>::from_timestamp(secs, sub_us * 1000)
            .ok_or_else(|| SqlError::invalid_value("timestamp out of range"))?;

        // Calendar month shift with Postgres end-of-month clamping (e.g., Jan 31 + 1 mon -> Feb 28/29)
        let naive_date = add_months_clamped(dt.date_naive(), self.months)?;
        let naive_dt = naive_date
            .and_hms_micro_opt(dt.hour(), dt.minute(), dt.second(), sub_us)
            .ok_or_else(|| SqlError::invalid_value("timestamp out of range"))?;
        let shifted_us = naive_dt.and_utc().timestamp_micros();
        shifted_us
            .checked_add((self.days as i64).saturating_mul(MICROS_PER_DAY))
            .and_then(|v| v.checked_add(self.micros))
            .ok_or_else(|| SqlError::invalid_value("timestamp out of range"))
    }

    pub fn sub_from_timestamp_us(self, ts_us: i64) -> SqlResult<i64> {
        self.neg().add_to_timestamp_us(ts_us)
    }

    pub fn extract_field(self, field: &str) -> SqlResult<f64> {
        match field.to_ascii_lowercase().as_str() {
            "year" | "years" => Ok((self.months / 12) as f64),
            "month" | "months" => Ok((self.months % 12) as f64),
            "day" | "days" => Ok(self.days as f64),
            "hour" | "hours" => Ok((self.micros / MICROS_PER_HOUR) as f64),
            "minute" | "minutes" => Ok(((self.micros % MICROS_PER_HOUR) / MICROS_PER_MIN) as f64),
            "second" | "seconds" => Ok(((self.micros % MICROS_PER_MIN) as f64) / 1_000_000.0),
            "millisecond" | "milliseconds" => Ok(((self.micros % MICROS_PER_MIN) as f64) / 1_000.0),
            "microsecond" | "microseconds" => Ok((self.micros % MICROS_PER_MIN) as f64),
            "epoch" => {
                // PostgreSQL EXTRACT(EPOCH FROM interval): 1 full year = 365.25 days, remaining months = 30 days
                let years = (self.months / 12) as f64;
                let rem_months = (self.months % 12) as f64;
                let s = years * 365.25 * 86_400.0
                    + rem_months * 30.0 * 86_400.0
                    + (self.days as f64) * 86_400.0
                    + (self.micros as f64) / 1_000_000.0;
                Ok(s)
            }
            other => Err(SqlError::invalid_value(format!(
                "interval units \"{other}\" not recognized"
            ))),
        }
    }

    /// PostgreSQL `interval_cmp_internal`: 1 month = 30 days, 1 day = 24 hours.
    pub fn total_micros_for_cmp(self) -> i128 {
        (self.months as i128) * 30 * (MICROS_PER_DAY as i128)
            + (self.days as i128) * (MICROS_PER_DAY as i128)
            + (self.micros as i128)
    }

    pub fn to_pg_text(self) -> String {
        let mut parts = Vec::new();
        let years = self.months / 12;
        let rem_months = self.months % 12;
        if years != 0 {
            parts.push(if years.abs() == 1 {
                format!("{years} year")
            } else {
                format!("{years} years")
            });
        }
        if rem_months != 0 {
            parts.push(if rem_months.abs() == 1 {
                format!("{rem_months} mon")
            } else {
                format!("{rem_months} mons")
            });
        }
        if self.days != 0 {
            parts.push(if self.days.abs() == 1 {
                format!("{} day", self.days)
            } else {
                format!("{} days", self.days)
            });
        }
        if self.micros != 0 || parts.is_empty() {
            let neg = self.micros < 0;
            let abs = self.micros.unsigned_abs();
            let hours = abs / (MICROS_PER_HOUR as u64);
            let mins = (abs % (MICROS_PER_HOUR as u64)) / (MICROS_PER_MIN as u64);
            let secs = (abs % (MICROS_PER_MIN as u64)) / (MICROS_PER_SEC as u64);
            let frac = abs % (MICROS_PER_SEC as u64);
            let sign = if neg { "-" } else { "" };
            if frac == 0 {
                parts.push(format!("{sign}{hours:02}:{mins:02}:{secs:02}"));
            } else {
                let frac_str = format!("{frac:06}");
                let trimmed = frac_str.trim_end_matches('0');
                parts.push(format!("{sign}{hours:02}:{mins:02}:{secs:02}.{trimmed}"));
            }
        }
        parts.join(" ")
    }

    /// Encode into PostgreSQL Wire Protocol v3 binary `INTERVAL` format (16 bytes, OID 1186).
    pub fn to_pg_binary(self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[0..8].copy_from_slice(&self.micros.to_be_bytes());
        out[8..12].copy_from_slice(&self.days.to_be_bytes());
        out[12..16].copy_from_slice(&self.months.to_be_bytes());
        out
    }

    /// Decode from PostgreSQL Wire Protocol v3 binary `INTERVAL` format (16 bytes, OID 1186).
    pub fn from_pg_binary(bytes: &[u8]) -> SqlResult<Self> {
        if bytes.len() != 16 {
            return Err(SqlError::invalid_value("invalid binary interval length"));
        }
        let micros = i64::from_be_bytes(bytes[0..8].try_into().unwrap());
        let days = i32::from_be_bytes(bytes[8..12].try_into().unwrap());
        let months = i32::from_be_bytes(bytes[12..16].try_into().unwrap());
        Ok(Self {
            months,
            days,
            micros,
        })
    }

    pub fn encode_sort_key(self, out: &mut Vec<u8>) {
        let total = self.total_micros_for_cmp();
        let u = (total as u128) ^ (1u128 << 127);
        out.extend_from_slice(&u.to_be_bytes());
    }
}

impl PartialEq for PgInterval {
    fn eq(&self, other: &Self) -> bool {
        self.total_micros_for_cmp() == other.total_micros_for_cmp()
    }
}

impl Eq for PgInterval {}

impl Hash for PgInterval {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.total_micros_for_cmp().hash(state);
    }
}

impl PartialOrd for PgInterval {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for PgInterval {
    fn cmp(&self, other: &Self) -> Ordering {
        self.total_micros_for_cmp()
            .cmp(&other.total_micros_for_cmp())
    }
}

impl fmt::Display for PgInterval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_pg_text())
    }
}

fn split_num_unit(tok: &str) -> (&str, Option<&str>) {
    let bytes = tok.as_bytes();
    let mut i = 0usize;
    if i < bytes.len() && (bytes[i] == b'-' || bytes[i] == b'+') {
        i += 1;
    }
    while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
        i += 1;
    }
    if i < bytes.len() {
        (&tok[..i], Some(&tok[i..]))
    } else {
        (tok, None)
    }
}

fn parse_hms_micros(tok: &str) -> SqlResult<i64> {
    let (neg, body) = if let Some(r) = tok.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = tok.strip_prefix('+') {
        (false, r)
    } else {
        (false, tok)
    };
    let parts: Vec<&str> = body.split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return Err(SqlError::invalid_value(format!(
            "invalid interval time component: \"{tok}\""
        )));
    }
    let h: i64 = parts[0]
        .parse()
        .map_err(|_| SqlError::invalid_value(format!("invalid interval hours: \"{tok}\"")))?;
    let m: i64 = parts[1]
        .parse()
        .map_err(|_| SqlError::invalid_value(format!("invalid interval minutes: \"{tok}\"")))?;
    let s_us: i64 = if parts.len() == 3 {
        let s: f64 = parts[2]
            .parse()
            .map_err(|_| SqlError::invalid_value(format!("invalid interval seconds: \"{tok}\"")))?;
        (s * (MICROS_PER_SEC as f64)).round() as i64
    } else {
        0
    };
    let total = h
        .checked_mul(MICROS_PER_HOUR)
        .and_then(|v| {
            m.checked_mul(MICROS_PER_MIN)
                .and_then(|mv| v.checked_add(mv))
        })
        .and_then(|v| v.checked_add(s_us))
        .ok_or_else(|| SqlError::invalid_value(format!("interval out of range: \"{tok}\"")))?;
    let signed = if neg {
        total
            .checked_neg()
            .ok_or_else(|| SqlError::invalid_value(format!("interval out of range: \"{tok}\"")))?
    } else {
        total
    };
    Ok(signed)
}

fn apply_unit(
    val: f64,
    unit: &str,
    months: &mut i64,
    days: &mut i64,
    micros: &mut i64,
    raw: &str,
) -> SqlResult<()> {
    match unit.to_ascii_lowercase().as_str() {
        "millennium" | "millennia" | "mils" | "mil" => *months += (val * 12_000.0).round() as i64,
        "century" | "centuries" | "cent" | "c" => *months += (val * 1_200.0).round() as i64,
        "decade" | "decades" | "dec" => *months += (val * 120.0).round() as i64,
        "year" | "years" | "yr" | "yrs" | "y" => {
            let m = val * 12.0;
            *months += m.trunc() as i64;
            *days += (m.fract() * 30.0).round() as i64;
        }
        "month" | "months" | "mon" | "mons" => {
            *months += val.trunc() as i64;
            *days += (val.fract() * 30.0).round() as i64;
        }
        "week" | "weeks" | "w" => {
            let d = val * 7.0;
            *days += d.trunc() as i64;
            *micros += (d.fract() * MICROS_PER_DAY as f64).round() as i64;
        }
        "day" | "days" | "d" => {
            *days += val.trunc() as i64;
            *micros += (val.fract() * MICROS_PER_DAY as f64).round() as i64;
        }
        "hour" | "hours" | "hr" | "hrs" | "h" => {
            *micros += (val * MICROS_PER_HOUR as f64).round() as i64;
        }
        "minute" | "minutes" | "min" | "mins" | "m" => {
            *micros += (val * MICROS_PER_MIN as f64).round() as i64;
        }
        "second" | "seconds" | "sec" | "secs" | "s" => {
            *micros += (val * MICROS_PER_SEC as f64).round() as i64;
        }
        "millisecond" | "milliseconds" | "msec" | "msecs" | "ms" => {
            *micros += (val * 1_000.0).round() as i64;
        }
        "microsecond" | "microseconds" | "usec" | "usecs" | "us" => {
            *micros += val.round() as i64;
        }
        _ => {
            return Err(SqlError::invalid_value(format!(
                "invalid input syntax for type interval: \"{raw}\""
            )));
        }
    }
    Ok(())
}

fn add_months_clamped(d: NaiveDate, delta_months: i32) -> SqlResult<NaiveDate> {
    if delta_months == 0 {
        return Ok(d);
    }
    let total_m = (d.year() as i64) * 12 + (d.month0() as i64) + (delta_months as i64);
    let year = total_m.div_euclid(12) as i32;
    let month = (total_m.rem_euclid(12) + 1) as u32;
    let max_day = days_in_month(year, month);
    let day = d.day().min(max_day);
    NaiveDate::from_ymd_opt(year, month, day)
        .ok_or_else(|| SqlError::invalid_value("date out of range"))
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
            if leap { 29 } else { 28 }
        }
        _ => 30,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_format_and_calendar_math() {
        let iv = PgInterval::parse("1 year 2 mons 3 days 04:05:06.5").unwrap();
        assert_eq!(iv.months, 14);
        assert_eq!(iv.days, 3);
        assert_eq!(
            iv.micros,
            4 * MICROS_PER_HOUR + 5 * MICROS_PER_MIN + 6 * MICROS_PER_SEC + 500_000
        );
        assert_eq!(iv.to_pg_text(), "1 year 2 mons 3 days 04:05:06.5");

        let iso = PgInterval::parse("P1Y2M3DT4H5M6.5S").unwrap();
        assert_eq!(iso, iv);

        // End-of-month clamping: 2024-01-31 + 1 month -> 2024-02-29
        let jan31 = NaiveDate::from_ymd_opt(2024, 1, 31)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_micros();
        let feb29 = PgInterval::new(1, 0, 0).add_to_timestamp_us(jan31).unwrap();
        let dt = DateTime::<Utc>::from_timestamp_micros(feb29).unwrap();
        assert_eq!(
            dt.format("%Y-%m-%d %H:%M:%S").to_string(),
            "2024-02-29 12:00:00"
        );

        // Binary roundtrip
        let bin = iv.to_pg_binary();
        assert_eq!(PgInterval::from_pg_binary(&bin).unwrap(), iv);
    }
}
