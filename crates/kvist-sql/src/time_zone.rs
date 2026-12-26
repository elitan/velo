//! `AT TIME ZONE`

use chrono::{DateTime, LocalResult, NaiveDateTime, Offset, TimeZone};
use chrono_tz::{TZ_VARIANTS, Tz};

use crate::error::{SqlError, SqlResult};
use crate::types::{DataType, Value};

const SECOND: i64 = 1_000_000;

enum Zone {
    /// Seconds east of UTC.
    Fixed(i64),
    Named(Tz),
}

/// The common ones of PostgreSQL. Unlike names, they do not know about daylight saving time.
const ABBREVIATIONS: &[(&str, i64)] = &[
    ("utc", 0),
    ("gmt", 0),
    ("z", 0),
    ("zulu", 0),
    ("wet", 0),
    ("west", 1),
    ("bst", 1),
    ("cet", 1),
    ("cest", 2),
    ("eet", 2),
    ("eest", 3),
    ("msk", 3),
    ("jst", 9),
    ("kst", 9),
    ("est", -5),
    ("edt", -4),
    ("cst", -6),
    ("cdt", -5),
    ("mst", -7),
    ("mdt", -6),
    ("pst", -8),
    ("pdt", -7),
];

impl Zone {
    fn parse(name: &str) -> SqlResult<Self> {
        let name = name.trim();
        let abbreviation = |(short, _): &&(&str, i64)| short.eq_ignore_ascii_case(name);
        if let Some((_, hours)) = ABBREVIATIONS.iter().find(abbreviation) {
            return Ok(Self::Fixed(hours * 3600));
        }
        if let Ok(zone) = name.parse::<Tz>() {
            return Ok(Self::Named(zone));
        }
        if let Some(zone) = (TZ_VARIANTS.iter()).find(|z| z.name().eq_ignore_ascii_case(name)) {
            return Ok(Self::Named(*zone));
        }
        let fixed = posix_offset(name).map(Self::Fixed);
        fixed.ok_or_else(|| SqlError::Pg {
            code: "22023",
            message: format!("time zone \"{name}\" not recognized"),
        })
    }

    fn of(v: &Value) -> SqlResult<Self> {
        let Value::Interval(i) = v else {
            return Self::parse(&v.to_pg_text());
        };
        if i.months != 0 || i.days != 0 {
            return Err(SqlError::Pg {
                code: "22023",
                message: format!(
                    "interval time zone \"{}\" must not include months or days",
                    v.to_pg_text()
                ),
            });
        }
        Ok(Self::Fixed(i.micros / SECOND))
    }

    /// Seconds east of UTC at a point in time.
    fn offset_at(&self, us: i64) -> SqlResult<i64> {
        match self {
            Self::Fixed(offset) => Ok(*offset),
            Self::Named(zone) => {
                let offset = zone.offset_from_utc_datetime(&naive(us)?).fix();
                Ok(offset.local_minus_utc().into())
            }
        }
    }

    /// The offset when clocks in the zone show `us`.
    fn offset_of_local(&self, us: i64) -> SqlResult<i64> {
        let Self::Named(zone) = self else {
            return self.offset_at(us);
        };
        match zone.offset_from_local_datetime(&naive(us)?) {
            LocalResult::Single(offset) => Ok(offset.fix().local_minus_utc().into()),
            // Clocks were set back, so they showed it twice. The second one is standard time.
            LocalResult::Ambiguous(_, last) => Ok(last.fix().local_minus_utc().into()),
            // Clocks were set forward and never showed it.
            LocalResult::None => self.offset_at(us - 24 * 3600 * SECOND),
        }
    }
}

/// `UTC+3` or `-5:30`. Unlike anywhere else, these are to the west of UTC if positive.
fn posix_offset(name: &str) -> Option<i64> {
    let digits = name.trim_start_matches(|c: char| c.is_ascii_alphabetic());
    let (sign, digits) = match digits.split_at_checked(1)? {
        ("+", rest) => (-1, rest),
        ("-", rest) => (1, rest),
        _ => return None,
    };
    let mut seconds = 0;
    let mut parts = digits.split(':');
    for unit in [3600, 60, 1] {
        let Some(part) = parts.next() else { break };
        if !matches!(part.len(), 1 | 2) || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let n: i64 = part.parse().ok()?;
        if n > if unit == 3600 { 24 } else { 59 } {
            return None;
        }
        seconds += n * unit;
    }
    parts.next().is_none().then_some(sign * seconds)
}

fn out_of_range() -> SqlError {
    SqlError::Pg {
        code: "22008",
        message: "timestamp out of range".into(),
    }
}

fn naive(us: i64) -> SqlResult<NaiveDateTime> {
    let time = DateTime::from_timestamp_micros(us).ok_or_else(out_of_range)?;
    Ok(time.naive_utc())
}

/// `timezone(zone, v)`: what clocks in `zone` show at a point in time, or the other way around for
/// a `timestamp without time zone`.
pub(crate) fn at_time_zone(zone: &Value, v: Value) -> SqlResult<Value> {
    if zone.is_null() || v.is_null() {
        return Ok(Value::Null);
    }
    let zone = Zone::of(zone)?;
    let v = match v {
        v @ (Value::Timestamp(_) | Value::LocalTimestamp(_)) => v,
        v @ (Value::Date(_) | Value::Text(_)) => v.cast_to(&DataType::Timestamptz)?,
        other => {
            let ty = other.data_type().pg_display_name();
            return Err(SqlError::Pg {
                code: "42883",
                message: format!("function timezone(unknown, {ty}) does not exist"),
            });
        }
    };
    let shift = |us: i64, seconds: i64| us.checked_add(seconds * SECOND).ok_or_else(out_of_range);
    match v {
        // Infinity stays what it is.
        Value::Timestamp(us @ (i64::MAX | i64::MIN)) => Ok(Value::LocalTimestamp(us)),
        Value::LocalTimestamp(us @ (i64::MAX | i64::MIN)) => Ok(Value::Timestamp(us)),
        Value::Timestamp(us) => Ok(Value::LocalTimestamp(shift(us, zone.offset_at(us)?)?)),
        Value::LocalTimestamp(us) => Ok(Value::Timestamp(shift(us, -zone.offset_of_local(us)?)?)),
        _ => Err(SqlError::internal("expected a timestamp")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(zone: &str, text: &str, ty: DataType) -> String {
        let v = Value::Text(text.into()).into_type(&ty).unwrap();
        at_time_zone(&Value::Text(zone.into()), v)
            .unwrap()
            .to_pg_text()
    }

    #[test]
    fn daylight_saving_time() {
        let (local, utc) = (DataType::Timestamp, DataType::Timestamptz);
        for (text, zone, expected) in [
            (
                "2024-07-01 12:00:00",
                "America/New_York",
                "2024-07-01 16:00:00+00",
            ),
            (
                "2024-01-01 12:00:00",
                "america/new_york",
                "2024-01-01 17:00:00+00",
            ),
            // Did not exist.
            (
                "2024-03-31 02:30:00",
                "Europe/Stockholm",
                "2024-03-31 01:30:00+00",
            ),
            // Was there twice.
            (
                "2024-10-27 02:30:00",
                "Europe/Stockholm",
                "2024-10-27 01:30:00+00",
            ),
            ("2024-07-01 12:00:00", "CET", "2024-07-01 11:00:00+00"),
            ("2024-07-01 12:00:00", "UTC+3", "2024-07-01 15:00:00+00"),
            ("2024-07-01 12:00:00", "-05:30", "2024-07-01 06:30:00+00"),
        ] {
            assert_eq!(at(zone, text, local.clone()), expected, "{text} {zone}");
        }
        for (text, zone, expected) in [
            (
                "2024-07-01 12:00:00+00",
                "Europe/Stockholm",
                "2024-07-01 14:00:00",
            ),
            (
                "2024-01-01 12:00:00+00",
                "Asia/Kolkata",
                "2024-01-01 17:30:00",
            ),
        ] {
            assert_eq!(at(zone, text, utc.clone()), expected, "{text} {zone}");
        }
        let e = at_time_zone(&Value::Text("Mars/Base".into()), Value::Timestamp(0)).unwrap_err();
        assert_eq!(e.sqlstate(), "22023");
    }
}
