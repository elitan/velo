//! PostgreSQL's text output for floats, dates, timestamps and JSONB, plus the order of JSONB.

use std::cmp::Ordering;

use serde_json::{Map, Number, Value as Json};

use crate::numeric::PgNumeric;

const MICROS_PER_DAY: i64 = 86_400_000_000;

/// The year 4713 BC and the end of the year 5874897, in days since 1970-01-01.
pub const DATE_RANGE: std::ops::RangeInclusive<i64> = -2_440_588..=2_145_031_948;
/// The first timestamp PostgreSQL accepts, in microseconds since 1970-01-01.
pub const MIN_TIMESTAMP: i64 = -210_866_803_200_000_000;

pub fn float8_text(f: f64) -> String {
    float_text(f, f.to_string(), &format!("{f:e}"), 15)
}

pub fn float4_text(f: f32) -> String {
    float_text(f64::from(f), f.to_string(), &format!("{f:e}"), 6)
}

/// Shortest digits that round-trip. Exponents below -4 or from `max_exp` use scientific notation.
fn float_text(f: f64, plain: String, scientific: &str, max_exp: i32) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    match scientific.split_once('e') {
        Some((digits, exp)) => match exp.parse::<i32>() {
            Ok(e) if e < -4 || e >= max_exp => {
                let sign = if e < 0 { '-' } else { '+' };
                format!("{digits}e{sign}{:02}", e.abs())
            }
            _ => plain,
        },
        None => plain,
    }
}

/// Year, month and day of a day number. Works for the whole range of PostgreSQL dates.
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

fn date_parts(days: i64) -> (String, &'static str) {
    let (y, m, d) = civil_from_days(days);
    // There is no year 0: it is 1 BC.
    let (y, era) = if y > 0 { (y, "") } else { (1 - y, " BC") };
    (format!("{y:04}-{m:02}-{d:02}"), era)
}

pub fn date_text(days: i32) -> String {
    let (date, era) = date_parts(i64::from(days));
    date + era
}

pub fn timestamp_text(us: i64, zone: &str) -> String {
    let (date, era) = date_parts(us.div_euclid(MICROS_PER_DAY));
    let t = us.rem_euclid(MICROS_PER_DAY);
    let (secs, frac) = (t / 1_000_000, t % 1_000_000);
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    let mut out = format!("{date} {h:02}:{m:02}:{s:02}");
    if frac != 0 {
        out.push_str(format!(".{frac:06}").trim_end_matches('0'));
    }
    out + zone + era
}

/// Object keys in the order JSONB stores them: shorter keys first.
fn sorted_entries(map: &Map<String, Json>) -> Vec<(&String, &Json)> {
    let mut entries: Vec<_> = map.iter().collect();
    entries.sort_by(|(a, _), (b, _)| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
    entries
}

fn number_text(n: &Number) -> String {
    let s = n.to_string();
    // JSONB numbers are decimals and never use an exponent.
    if s.contains(['e', 'E'])
        && let Ok(n) = PgNumeric::parse(&s)
    {
        return n.to_pg_text();
    }
    s
}

pub fn jsonb_text(j: &Json) -> String {
    let mut out = String::new();
    write_jsonb(j, &mut out);
    out
}

fn write_jsonb(j: &Json, out: &mut String) {
    match j {
        Json::Number(n) => out.push_str(&number_text(n)),
        Json::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_jsonb(item, out);
            }
            out.push(']');
        }
        Json::Object(map) => {
            out.push('{');
            for (i, (k, v)) in sorted_entries(map).into_iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&Json::String(k.clone()).to_string());
                out.push_str(": ");
                write_jsonb(v, out);
            }
            out.push('}');
        }
        scalar => out.push_str(&scalar.to_string()),
    }
}

fn cmp_numbers(a: &Number, b: &Number) -> Ordering {
    if let (Some(a), Some(b)) = (a.as_i64(), b.as_i64()) {
        return a.cmp(&b);
    }
    match (
        PgNumeric::parse(&a.to_string()),
        PgNumeric::parse(&b.to_string()),
    ) {
        (Ok(a), Ok(b)) => a.cmp(&b),
        _ => Ordering::Equal,
    }
}

/// The order of JSONB values: object > array > boolean > number > string > null. As in PostgreSQL,
/// `[]` comes before everything else, but not within other values.
pub fn cmp_jsonb(a: &Json, b: &Json) -> Ordering {
    let is_empty = |j: &Json| j.as_array().is_some_and(Vec::is_empty);
    match (is_empty(a), is_empty(b)) {
        (false, false) => cmp_nested(a, b),
        (a, b) => b.cmp(&a),
    }
}

fn cmp_nested(a: &Json, b: &Json) -> Ordering {
    let rank = |j: &Json| match j {
        Json::Null => 0,
        Json::String(_) => 1,
        Json::Number(_) => 2,
        Json::Bool(_) => 3,
        Json::Array(_) => 4,
        Json::Object(_) => 5,
    };
    match (a, b) {
        (Json::String(a), Json::String(b)) => a.cmp(b),
        (Json::Number(a), Json::Number(b)) => cmp_numbers(a, b),
        (Json::Bool(a), Json::Bool(b)) => a.cmp(b),
        (Json::Array(a), Json::Array(b)) => (a.len().cmp(&b.len())).then_with(|| {
            (a.iter().zip(b))
                .map(|(a, b)| cmp_nested(a, b))
                .find(|o| o.is_ne())
                .unwrap_or(Ordering::Equal)
        }),
        (Json::Object(a), Json::Object(b)) => (a.len().cmp(&b.len())).then_with(|| {
            (sorted_entries(a).into_iter().zip(sorted_entries(b)))
                .map(|((ka, va), (kb, vb))| ka.cmp(kb).then_with(|| cmp_nested(va, vb)))
                .find(|o| o.is_ne())
                .unwrap_or(Ordering::Equal)
        }),
        _ => rank(a).cmp(&rank(b)),
    }
}

/// Text that is the same exactly for equal JSONB values.
pub fn jsonb_key(j: &Json) -> String {
    fn normalize(j: &mut Json) {
        match j {
            Json::Number(n) => {
                if let Some(f) = n.as_f64().filter(|f| n.is_f64() && f.fract() == 0.0)
                    && f.abs() < 1e15
                {
                    *j = Json::from(f as i64);
                }
            }
            Json::Array(items) => items.iter_mut().for_each(normalize),
            Json::Object(map) => map.values_mut().for_each(normalize),
            _ => {}
        }
    }
    let mut j = j.clone();
    normalize(&mut j);
    j.to_string()
}
