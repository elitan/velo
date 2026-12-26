//! PostgreSQL-compatible 3-part `INTERVAL` (`months: i32, days: i32, micros: i64`).
//!
//! Supports:
//! - Full PostgreSQL standard & verbose text syntax (`'1 year 2 mons 3 days 04:05:06.789'`, `'-2 hours'`)
//! - ISO 8601 duration syntax (`'P1Y2M3DT4H5M6.5S'`, `'PT30M'`, `'P2W'`) and SQL standard syntax (`'1-2 3 4:05:06'`)
//! - Calendar-aware `Timestamp +/- Interval` and `Date +/- Interval` arithmetic
//! - Exact 16-byte PostgreSQL Wire Protocol v3 binary codec (`micros: i64, days: i32, months: i32`).

use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};

use chrono::{DateTime, Datelike, NaiveDate, Timelike, Utc};
use serde::{Deserialize, Serialize};

use crate::error::{SqlError, SqlResult};
use crate::format::MIN_TIMESTAMP;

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
        let parsed = match parse_verbose(s) {
            Err(Problem::Syntax) => parse_iso8601(s),
            other => other,
        };
        parsed.and_then(Fields::finish).map_err(|problem| {
            let (code, message) = match problem {
                Problem::Syntax => ("22007", "invalid input syntax for type interval"),
                Problem::FieldRange => ("22015", "interval field value out of range"),
                Problem::Range => return out_of_range(),
            };
            SqlError::Pg {
                code,
                message: format!("{message}: \"{raw}\""),
            }
        })
    }

    /// Parse the text of `INTERVAL '5' DAY`: a number without a unit has the one that follows.
    pub fn parse_with_unit(raw: &str, unit: &str) -> SqlResult<Self> {
        let s = raw.trim();
        match s.parse::<f64>() {
            Ok(_) => Self::parse(&format!("{s} {unit}")),
            Err(_) => Self::parse(s),
        }
    }

    fn from_checked_parts(months: i64, days: i64, micros: i64) -> SqlResult<Self> {
        Ok(Self {
            months: i32::try_from(months).map_err(|_| out_of_range())?,
            days: i32::try_from(days).map_err(|_| out_of_range())?,
            micros,
        })
    }

    #[allow(clippy::should_implement_trait)]
    pub fn neg(self) -> SqlResult<Self> {
        Self::default().sub(self)
    }

    #[allow(clippy::should_implement_trait)]
    pub fn add(self, other: Self) -> SqlResult<Self> {
        let sum = || {
            Some(Self {
                months: self.months.checked_add(other.months)?,
                days: self.days.checked_add(other.days)?,
                micros: self.micros.checked_add(other.micros)?,
            })
        };
        sum().ok_or_else(out_of_range)
    }

    #[allow(clippy::should_implement_trait)]
    pub fn sub(self, other: Self) -> SqlResult<Self> {
        let difference = || {
            Some(Self {
                months: self.months.checked_sub(other.months)?,
                days: self.days.checked_sub(other.days)?,
                micros: self.micros.checked_sub(other.micros)?,
            })
        };
        difference().ok_or_else(out_of_range)
    }

    pub fn scale(self, factor: f64) -> SqlResult<Self> {
        self.map_fields(|v| v * factor)
    }

    pub fn div_scalar(self, divisor: f64) -> SqlResult<Self> {
        if divisor == 0.0 {
            return Err(SqlError::division_by_zero());
        }
        self.map_fields(|v| v / divisor)
    }

    /// Multiply or divide every field. Fractions of a month become days, and fractions of a day
    /// become time (`interval_mul` in PostgreSQL).
    fn map_fields(self, f: impl Fn(f64) -> f64) -> SqlResult<Self> {
        // Remainders are rounded to microseconds.
        let round = |v: f64| (v * 1e6).round_ties_even() / 1e6;
        let int = |v: f64| {
            let fits = v > f64::from(i32::MIN) - 1.0 && v < f64::from(i32::MAX) + 1.0;
            fits.then_some(v as i64).ok_or_else(out_of_range)
        };
        let (months, days) = (f(f64::from(self.months)), f(f64::from(self.days)));
        let mut whole_days = int(days)?;
        let month_days = round((months - months.trunc()) * 30.0);
        let mut secs = round((days - days.trunc() + month_days.fract()) * 86_400.0);
        if secs.abs() >= 86_400.0 {
            let extra = (secs / 86_400.0).trunc();
            whole_days += extra as i64;
            secs -= extra * 86_400.0;
        }
        let micros = (f(self.micros as f64) + secs * 1e6).round_ties_even();
        if !(micros >= i64::MIN as f64 && micros < i64::MAX as f64) {
            return Err(out_of_range());
        }
        Self::from_checked_parts(int(months)?, whole_days + month_days as i64, micros as i64)
    }

    /// Calendar-accurate `timestamp_micros + interval` matching PostgreSQL month clamping.
    pub fn add_to_timestamp_us(self, ts_us: i64) -> SqlResult<i64> {
        let secs = ts_us.div_euclid(MICROS_PER_SEC);
        let sub_us = ts_us.rem_euclid(MICROS_PER_SEC) as u32;
        let dt =
            DateTime::<Utc>::from_timestamp(secs, sub_us * 1000).ok_or_else(ts_out_of_range)?;

        // Calendar month shift with Postgres end-of-month clamping (e.g., Jan 31 + 1 mon -> Feb 28/29)
        let naive_date = add_months_clamped(dt.date_naive(), self.months)?;
        let naive_dt = naive_date
            .and_hms_micro_opt(dt.hour(), dt.minute(), dt.second(), sub_us)
            .ok_or_else(ts_out_of_range)?;
        let shifted_us = naive_dt.and_utc().timestamp_micros();
        (i64::from(self.days).checked_mul(MICROS_PER_DAY))
            .and_then(|days| shifted_us.checked_add(days))
            // The last timestamp is far beyond what fits into 64 bits here.
            .filter(|us| *us >= MIN_TIMESTAMP)
            .and_then(|us| us.checked_add(self.micros))
            .filter(|us| *us >= MIN_TIMESTAMP)
            .ok_or_else(ts_out_of_range)
    }

    pub fn sub_from_timestamp_us(self, ts_us: i64) -> SqlResult<i64> {
        self.neg()?.add_to_timestamp_us(ts_us)
    }

    /// PostgreSQL `interval_cmp_internal`: 1 month = 30 days, 1 day = 24 hours.
    pub fn total_micros_for_cmp(self) -> i128 {
        (self.months as i128) * 30 * (MICROS_PER_DAY as i128)
            + (self.days as i128) * (MICROS_PER_DAY as i128)
            + (self.micros as i128)
    }

    pub fn to_pg_text(self) -> String {
        self.format(true)
    }

    /// Text inside index keys of interval arrays, which must not change.
    pub(crate) fn index_key_text(self) -> String {
        self.format(false)
    }

    /// With `signs`, the unit is singular only for exactly 1, and a positive field after a negative
    /// one gets a `+`.
    fn format(self, signs: bool) -> String {
        let mut out = String::new();
        let mut after_negative = false;
        let units = [
            (self.months / 12, "year"),
            (self.months % 12, "mon"),
            (self.days, "day"),
        ];
        for (n, unit) in units {
            if n == 0 {
                continue;
            }
            let space = if out.is_empty() { "" } else { " " };
            let plus = if signs && after_negative && n > 0 {
                "+"
            } else {
                ""
            };
            let singular = n == 1 || (!signs && n == -1);
            let plural = if singular { "" } else { "s" };
            out.push_str(&format!("{space}{plus}{n} {unit}{plural}"));
            after_negative = n < 0;
        }
        if self.micros != 0 || out.is_empty() {
            let us = self.micros.unsigned_abs();
            let (secs, frac) = (us / 1_000_000, us % 1_000_000);
            let sign = match self.micros < 0 {
                true => "-",
                false if signs && after_negative => "+",
                false => "",
            };
            let space = if out.is_empty() { "" } else { " " };
            let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
            out.push_str(&format!("{space}{sign}{h:02}:{m:02}:{s:02}"));
            if frac != 0 {
                out.push_str(format!(".{frac:06}").trim_end_matches('0'));
            }
        }
        out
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

fn out_of_range() -> SqlError {
    SqlError::datetime_range("interval out of range")
}

fn ts_out_of_range() -> SqlError {
    SqlError::datetime_range("timestamp out of range")
}

/// Why some text is not an interval.
enum Problem {
    Syntax,
    FieldRange,
    Range,
}

/// The sum of the fields that were read so far.
#[derive(Default)]
struct Fields {
    years: i32,
    months: i32,
    days: i32,
    micros: i64,
}

/// `n * unit` as a field.
fn whole(n: i64, unit: i64) -> Result<i32, Problem> {
    (n.checked_mul(unit).and_then(|n| i32::try_from(n).ok())).ok_or(Problem::FieldRange)
}

impl Fields {
    fn add_years(&mut self, n: Decimal, unit: i32) -> Result<(), Problem> {
        let years = self.years.checked_add(whole(n.whole, unit.into())?);
        self.years = years.ok_or(Problem::FieldRange)?;
        // A fraction becomes whole months.
        let months = (n.fraction * f64::from(unit) * 12.0).round_ties_even() as i32;
        self.months = (self.months.checked_add(months)).ok_or(Problem::FieldRange)?;
        Ok(())
    }

    fn add_months(&mut self, n: Decimal) -> Result<(), Problem> {
        let months = self.months.checked_add(whole(n.whole, 1)?);
        self.months = months.ok_or(Problem::FieldRange)?;
        self.add_days(Decimal::fraction(n.fraction), 30)
    }

    fn add_days(&mut self, n: Decimal, unit: i32) -> Result<(), Problem> {
        let part = n.fraction * f64::from(unit);
        let days = (whole(n.whole, unit.into())?.checked_add(part as i32))
            .and_then(|days| self.days.checked_add(days));
        self.days = days.ok_or(Problem::FieldRange)?;
        self.add_micros(Decimal::fraction(part.fract()), MICROS_PER_DAY)
    }

    fn add_micros(&mut self, n: Decimal, unit: i64) -> Result<(), Problem> {
        let part = n.fraction * unit as f64;
        // Halves are rounded towards zero.
        let up = match part.fract() {
            f if f > 0.5 => 1,
            f if f < -0.5 => -1,
            _ => 0,
        };
        let micros = (n.whole.checked_mul(unit))
            .and_then(|us| us.checked_add(self.micros))
            .and_then(|us| us.checked_add(part as i64 + up));
        self.micros = micros.ok_or(Problem::FieldRange)?;
        Ok(())
    }

    fn negate(&mut self) -> Result<(), Problem> {
        let negated = || {
            Some(Self {
                years: self.years.checked_neg()?,
                months: self.months.checked_neg()?,
                days: self.days.checked_neg()?,
                micros: self.micros.checked_neg()?,
            })
        };
        *self = negated().ok_or(Problem::FieldRange)?;
        Ok(())
    }

    fn finish(self) -> Result<PgInterval, Problem> {
        let months = i64::from(self.years) * 12 + i64::from(self.months);
        let months = i32::try_from(months).map_err(|_| Problem::Range)?;
        Ok(PgInterval::new(months, self.days, self.micros))
    }
}

/// A number, split so that large ones keep their digits. Both parts have the same sign.
#[derive(Clone, Copy)]
struct Decimal {
    whole: i64,
    fraction: f64,
}

impl Decimal {
    fn whole(whole: i64) -> Self {
        Self {
            whole,
            fraction: 0.0,
        }
    }

    fn fraction(fraction: f64) -> Self {
        Self { whole: 0, fraction }
    }
}

/// Splits off leading digits. No digits are 0.
fn digits(s: &str) -> Result<(i64, &str), Problem> {
    let n = s.bytes().take_while(u8::is_ascii_digit).count();
    let (digits, rest) = s.split_at(n);
    match digits {
        "" => Ok((0, rest)),
        _ => Ok((digits.parse().map_err(|_| Problem::FieldRange)?, rest)),
    }
}

/// The fraction `.25`, where the digits may be missing.
fn fraction(s: &str) -> Result<f64, Problem> {
    let digits = s.strip_prefix('.').ok_or(Problem::Syntax)?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Problem::Syntax);
    }
    format!("0.{digits}0").parse().map_err(|_| Problem::Syntax)
}

/// `HH:MM`, `HH:MM:SS`, `HH:MM:SS.fff` or `MM:SS.fff`, in microseconds.
fn clock(s: &str) -> Result<i64, Problem> {
    let (mut hours, rest) = digits(s)?;
    let (mut minutes, rest) = digits(rest.strip_prefix(':').ok_or(Problem::Syntax)?)?;
    let (mut seconds, mut rest) = match rest.strip_prefix(':') {
        Some(rest) => digits(rest)?,
        None => (0, rest),
    };
    let mut micros = 0;
    if rest.starts_with('.') {
        micros = (fraction(rest)? * 1e6).round_ties_even() as i64;
        if s.matches(':').count() == 1 {
            (hours, minutes, seconds) = (0, hours, minutes);
        }
        rest = "";
    }
    if !rest.is_empty() {
        return Err(Problem::Syntax);
    }
    if minutes > 59 || seconds > 60 {
        return Err(Problem::FieldRange);
    }
    let below_hours = minutes * MICROS_PER_MIN + seconds * MICROS_PER_SEC + micros;
    (hours.checked_mul(MICROS_PER_HOUR))
        .and_then(|us| us.checked_add(below_hours))
        .ok_or(Problem::FieldRange)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Unit {
    Micros,
    Millis,
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Year,
    Decade,
    Century,
    Millennium,
}

impl Unit {
    fn parse(name: &str) -> Option<Self> {
        // PostgreSQL only looks at the first 10 letters.
        let name = name.get(..10).unwrap_or(name).to_ascii_lowercase();
        Some(match name.as_str() {
            "us" | "usec" | "usecs" | "usecond" | "useconds" | "microsecon" => Self::Micros,
            "ms" | "msec" | "msecs" | "msecond" | "mseconds" | "millisecon" => Self::Millis,
            "s" | "sec" | "secs" | "second" | "seconds" => Self::Second,
            "m" | "min" | "mins" | "minute" | "minutes" => Self::Minute,
            "h" | "hr" | "hrs" | "hour" | "hours" => Self::Hour,
            "d" | "day" | "days" => Self::Day,
            "w" | "week" | "weeks" => Self::Week,
            "mon" | "mons" | "month" | "months" => Self::Month,
            "y" | "yr" | "yrs" | "year" | "years" => Self::Year,
            "dec" | "decs" | "decade" | "decades" => Self::Decade,
            "c" | "cent" | "century" | "centuries" => Self::Century,
            "mil" | "mils" | "millennia" | "millennium" => Self::Millennium,
            _ => return None,
        })
    }
}

/// Splits text into words, times such as `1:30`, and numbers with an optional sign. Everything
/// else only separates them.
fn tokens(s: &str) -> Result<Vec<String>, Problem> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(first) = rest.chars().next() {
        let mut token = String::new();
        if matches!(first, '+' | '-') {
            // Spaces may follow a sign.
            token.push(first);
            rest = rest[1..].trim_start();
            if !rest.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
                return Err(Problem::Syntax);
            }
        }
        let len = match rest.chars().next() {
            Some(c) if c.is_ascii_alphabetic() => {
                rest.bytes().take_while(u8::is_ascii_alphabetic).count()
            }
            Some(c) if c.is_ascii_digit() || c == '.' => rest
                .bytes()
                .take_while(|b| b.is_ascii_digit() || matches!(b, b':' | b'.' | b'-'))
                .count(),
            Some(c) if c.is_ascii_punctuation() || c.is_ascii_whitespace() => {
                rest = &rest[1..];
                continue;
            }
            _ => return Err(Problem::Syntax),
        };
        token.push_str(&rest[..len]);
        out.push(token);
        rest = &rest[len..];
    }
    Ok(out)
}

/// PostgreSQL's own format and the one of the SQL standard: `1 year 2 mons -3 days 04:05:06.7 ago`
/// or `1-2 3 4:05:06`.
fn parse_verbose(s: &str) -> Result<Fields, Problem> {
    let tokens = tokens(s)?;
    let mut fields = Fields::default();
    let mut seen: Vec<Unit> = Vec::new();
    // Units follow their number, so this starts at the end.
    let mut unit = Some(Unit::Second);
    let mut unit_needs_number = false;
    let mut ago = false;
    for (i, token) in tokens.iter().enumerate().rev() {
        if token.starts_with(|c: char| c.is_ascii_alphabetic()) {
            if unit_needs_number {
                return Err(Problem::Syntax);
            }
            if token.eq_ignore_ascii_case("ago") && i + 1 == tokens.len() {
                ago = true;
                unit = None;
            } else {
                unit = Some(Unit::parse(token).ok_or(Problem::Syntax)?);
                unit_needs_number = true;
            }
            continue;
        }
        unit_needs_number = false;
        let (negative, number) = match token.strip_prefix('-') {
            Some(number) => (true, number),
            None => (false, token.strip_prefix('+').unwrap_or(token)),
        };
        let sign = if negative { -1 } else { 1 };
        let mut found = Vec::new();
        if number.contains(':') {
            fields.micros = clock(number)? * sign;
            found.extend([Unit::Hour, Unit::Minute, Unit::Second]);
            found.extend([Unit::Millis, Unit::Micros]);
            // A number before a time is a number of days.
            unit = Some(Unit::Day);
        } else {
            let n = number.bytes().take_while(u8::is_ascii_digit).count();
            let (int, rest) = number.split_at(n);
            let whole = match int {
                "" => 0,
                _ => format!("{}{int}", if negative { "-" } else { "" })
                    .parse()
                    .map_err(|_| Problem::FieldRange)?,
            };
            let mut n = Decimal::whole(whole);
            if let Some(months) = rest.strip_prefix('-') {
                // `years-months`
                let (months, rest) = digits(months)?;
                if months > 11 {
                    return Err(Problem::FieldRange);
                }
                if !rest.is_empty() {
                    return Err(Problem::Syntax);
                }
                n.whole = (whole.checked_mul(12))
                    .and_then(|n| n.checked_add(months * sign))
                    .ok_or(Problem::FieldRange)?;
                unit = Some(Unit::Month);
            } else if !rest.is_empty() {
                n.fraction = fraction(rest)? * sign as f64;
            }
            let this = unit.ok_or(Problem::Syntax)?;
            found.push(this);
            match this {
                Unit::Micros => fields.add_micros(n, 1)?,
                Unit::Millis => fields.add_micros(n, 1_000)?,
                Unit::Second => {
                    fields.add_micros(n, MICROS_PER_SEC)?;
                    if n.fraction != 0.0 {
                        found.extend([Unit::Millis, Unit::Micros]);
                    }
                }
                Unit::Minute => fields.add_micros(n, MICROS_PER_MIN)?,
                Unit::Hour => {
                    fields.add_micros(n, MICROS_PER_HOUR)?;
                    unit = Some(Unit::Day);
                }
                Unit::Day => fields.add_days(n, 1)?,
                Unit::Week => fields.add_days(n, 7)?,
                Unit::Month => fields.add_months(n)?,
                Unit::Year => fields.add_years(n, 1)?,
                Unit::Decade => fields.add_years(n, 10)?,
                Unit::Century => fields.add_years(n, 100)?,
                Unit::Millennium => fields.add_years(n, 1_000)?,
            }
        }
        // Each unit only once.
        if found.iter().any(|u| seen.contains(u)) {
            return Err(Problem::Syntax);
        }
        seen.extend(found);
    }
    if seen.is_empty() || unit_needs_number {
        return Err(Problem::Syntax);
    }
    if ago {
        fields.negate()?;
    }
    Ok(fields)
}

/// Splits off a number of an ISO 8601 interval.
fn iso_number(s: &str) -> Result<(Decimal, &str), Problem> {
    let is_digit = |b: &u8| b.is_ascii_digit();
    let bytes = s.as_bytes();
    let mut len = usize::from(s.starts_with('-'));
    let whole_len = bytes[len..].iter().copied().take_while(is_digit).count();
    len += whole_len;
    let mut fraction_len = 0;
    if bytes.get(len) == Some(&b'.') {
        fraction_len = bytes[len + 1..]
            .iter()
            .copied()
            .take_while(is_digit)
            .count();
        len += 1 + fraction_len;
    }
    if whole_len + fraction_len == 0 {
        return Err(Problem::Syntax);
    }
    let n: f64 = s[..len].parse().map_err(|_| Problem::Syntax)?;
    if n.abs() > 1e15 {
        return Err(Problem::FieldRange);
    }
    let n = Decimal {
        whole: n.trunc() as i64,
        fraction: n.fract(),
    };
    Ok((n, &s[len..]))
}

/// ISO 8601: `P1Y2M3DT4H5M6.7S`, `P0001-02-03T04:05:06` or `P00010203T040506`.
fn parse_iso8601(s: &str) -> Result<Fields, Problem> {
    let mut fields = Fields::default();
    let mut rest = s.strip_prefix('P').ok_or(Problem::Syntax)?;
    if rest.is_empty() {
        return Err(Problem::Syntax);
    }
    let mut in_time = false;
    // Whether this part, the date or the time, has a field with a unit.
    let mut has_field = false;
    while !rest.is_empty() {
        if let Some(time) = rest.strip_prefix('T') {
            (in_time, has_field) = (true, false);
            rest = time;
            continue;
        }
        let digits = rest.trim_start_matches('-');
        let width = digits.bytes().take_while(u8::is_ascii_digit).count();
        let (n, after) = iso_number(rest)?;
        let unit = after.chars().next();
        rest = after;
        match (in_time, unit) {
            (false, Some('Y')) => fields.add_years(n, 1)?,
            (false, Some('M')) => fields.add_months(n)?,
            (false, Some('W')) => fields.add_days(n, 7)?,
            (false, Some('D')) => fields.add_days(n, 1)?,
            (true, Some('H')) => fields.add_micros(n, MICROS_PER_HOUR)?,
            (true, Some('M')) => fields.add_micros(n, MICROS_PER_MIN)?,
            (true, Some('S')) => fields.add_micros(n, MICROS_PER_SEC)?,
            _ if has_field => return Err(Problem::Syntax),
            // `YYYYMMDD`
            (false, None | Some('T')) if width == 8 => {
                fields.add_years(Decimal::whole(n.whole / 10_000), 1)?;
                fields.add_months(Decimal::whole(n.whole / 100 % 100))?;
                fields.add_days(
                    Decimal {
                        whole: n.whole % 100,
                        ..n
                    },
                    1,
                )?;
                continue;
            }
            // `YYYY[-MM[-DD]]`
            (false, None | Some('T' | '-')) => {
                fields.add_years(n, 1)?;
                for part in 0..2 {
                    let Some(next) = rest.strip_prefix('-') else {
                        break;
                    };
                    let (n, after) = iso_number(next)?;
                    match part {
                        0 => fields.add_months(n)?,
                        _ => fields.add_days(n, 1)?,
                    }
                    rest = after;
                }
                if !(rest.is_empty() || rest.starts_with('T')) {
                    return Err(Problem::Syntax);
                }
                continue;
            }
            // `HHMMSS`
            (true, None) if width == 6 => {
                fields.add_micros(Decimal::whole(n.whole / 10_000), MICROS_PER_HOUR)?;
                fields.add_micros(Decimal::whole(n.whole / 100 % 100), MICROS_PER_MIN)?;
                fields.add_micros(
                    Decimal {
                        whole: n.whole % 100,
                        ..n
                    },
                    MICROS_PER_SEC,
                )?;
                continue;
            }
            // `HH[:MM[:SS]]`
            (true, None | Some(':')) => {
                fields.add_micros(n, MICROS_PER_HOUR)?;
                for unit in [MICROS_PER_MIN, MICROS_PER_SEC] {
                    let Some(next) = rest.strip_prefix(':') else {
                        break;
                    };
                    let (n, after) = iso_number(next)?;
                    fields.add_micros(n, unit)?;
                    rest = after;
                }
                if !rest.is_empty() {
                    return Err(Problem::Syntax);
                }
                continue;
            }
            _ => return Err(Problem::Syntax),
        }
        has_field = true;
        rest = &rest[1..];
    }
    Ok(fields)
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
    NaiveDate::from_ymd_opt(year, month, day).ok_or_else(ts_out_of_range)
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
