//! PostgreSQL's text output for floats, dates, timestamps and JSONB, plus the order of JSONB.

use std::cmp::Ordering;

use serde::Deserialize;
use serde_json::{Map, Number, Value as Json};

use crate::error::{SqlError, SqlResult};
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

/// Most levels of arrays and objects inside each other, the same as for JSON input.
pub const MAX_JSON_DEPTH: usize = 127;

pub fn json_too_deep() -> SqlError {
    SqlError::Pg {
        code: "54001",
        message: format!("JSON is nested too deeply (maximum {MAX_JSON_DEPTH} levels)"),
    }
}

pub fn is_nested_deeper(j: &Json, levels: usize) -> bool {
    let mut items: Box<dyn Iterator<Item = &Json>> = match j {
        Json::Array(items) => Box::new(items.iter()),
        Json::Object(map) => Box::new(map.values()),
        _ => return false,
    };
    levels == 0 || items.any(|j| is_nested_deeper(j, levels - 1))
}

/// Levels of arrays and objects in JSON text.
fn text_depth(s: &str) -> usize {
    let (mut depth, mut deepest) = (0usize, 0);
    let (mut in_string, mut escaped) = (false, false);
    for b in s.bytes() {
        match b {
            _ if escaped => escaped = false,
            b'\\' if in_string => escaped = true,
            b'"' => in_string = !in_string,
            _ if in_string => {}
            b'[' | b'{' => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    deepest
}

/// Parse JSON input.
pub fn parse_jsonb(s: &str) -> SqlResult<Json> {
    let j = serde_json::from_str(s).map_err(|e| {
        if text_depth(s) > MAX_JSON_DEPTH {
            return json_too_deep();
        }
        SqlError::invalid_value("invalid input syntax for type json")
            .with_detail(format!("The input is not valid JSON: {e}."))
    })?;
    // Text cannot hold a zero byte, so strings with one could not be read with `->>`.
    if s.contains("\\u0000") && has_zero_byte(&j) {
        return Err(SqlError::Pg {
            code: "22P05",
            message: "unsupported Unicode escape sequence".into(),
        }
        .with_detail("\\u0000 cannot be converted to text."));
    }
    Ok(j)
}

fn has_zero_byte(j: &Json) -> bool {
    match j {
        Json::String(s) => s.contains('\0'),
        Json::Array(items) => items.iter().any(has_zero_byte),
        Json::Object(map) => (map.iter()).any(|(k, v)| k.contains('\0') || has_zero_byte(v)),
        _ => false,
    }
}

/// Read stored JSON. Older versions could store JSON that is nested deeper than it may be now.
pub fn decode_jsonb(s: &str) -> SqlResult<Json> {
    /// What a small stack still has room for.
    const MAX_STORED_DEPTH: usize = 512;
    match serde_json::from_str(s) {
        Err(_) if (MAX_JSON_DEPTH + 1..=MAX_STORED_DEPTH).contains(&text_depth(s)) => {
            let mut input = serde_json::Deserializer::from_str(s);
            input.disable_recursion_limit();
            Json::deserialize(&mut input)
        }
        parsed => parsed,
    }
    .map_err(|e| SqlError::internal(e.to_string()))
}

fn number_text(n: &Number) -> String {
    if n.as_f64() == Some(0.0) && n.is_f64() {
        return "0.0".into();
    }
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

/// The integer that equals a number, for numbers in the range of JSON integers.
pub fn whole_number(n: &Number) -> Option<Number> {
    if !n.is_f64() {
        return Some(n.clone());
    }
    let f = n.as_f64().filter(|f| f.fract() == 0.0)?;
    if f.abs() < 1e15 {
        return Some(Number::from(f as i64));
    }
    // The value is the one of the decimal text, like in `cmp_numbers`.
    if f.abs() >= 1.9e19 {
        return None;
    }
    let text = PgNumeric::parse(&n.to_string())
        .ok()?
        .trunc(0)
        .ok()?
        .to_pg_text();
    (text.parse::<i64>().map(Number::from))
        .or_else(|_| text.parse::<u64>().map(Number::from))
        .ok()
}

/// Text that is the same exactly for equal JSONB values.
pub fn jsonb_key(j: &Json) -> String {
    fn normalize(j: &mut Json) {
        match j {
            Json::Number(n) => {
                if let Some(n) = whole_number(n) {
                    *j = Json::Number(n);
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
