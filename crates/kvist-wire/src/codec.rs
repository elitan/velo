//! PostgreSQL Wire Protocol v3 message framing and Text/Binary value codecs.

use bytes::{BufMut, BytesMut};
use kvist_sql::{ColumnInfo, DataType, SqlError, SqlResult, Value};
use uuid::Uuid;

/// Microseconds between UNIX epoch (1970-01-01) and PostgreSQL epoch (2000-01-01).
const PG_EPOCH_UNIX_MICROS: i64 = 946_684_800_000_000;
/// Days between UNIX epoch (1970-01-01) and PostgreSQL epoch (2000-01-01).
const PG_EPOCH_UNIX_DAYS: i32 = 10_957;

/// Ultra-fast ASCII integer parser for wire parameters (avoids UTF-8 scan + generic `str::parse`).
#[inline]
pub fn parse_i64_fast(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() {
        return None;
    }
    let (neg, digits) = if bytes[0] == b'-' {
        (true, &bytes[1..])
    } else if bytes[0] == b'+' {
        (false, &bytes[1..])
    } else {
        (false, bytes)
    };
    if digits.is_empty() || digits.len() > 18 {
        // Fall back to std parse for near-i64::MIN/MAX overflow edge cases or empty
        return std::str::from_utf8(bytes).ok()?.trim().parse::<i64>().ok();
    }
    let mut acc: i64 = 0;
    for &b in digits {
        if !b.is_ascii_digit() {
            return std::str::from_utf8(bytes).ok()?.trim().parse::<i64>().ok();
        }
        acc = acc * 10 + (b - b'0') as i64;
    }
    Some(if neg { -acc } else { acc })
}

/// Decode a PostgreSQL wire parameter (format 0 = text, format 1 = binary) into a `Value`.
pub fn decode_param(raw: Option<&[u8]>, format: i16, oid: i32) -> SqlResult<Value> {
    let Some(bytes) = raw else {
        return Ok(Value::Null);
    };
    let dt = DataType::from_pg_oid(oid);
    if format == 0 {
        if oid == 0 {
            let s = std::str::from_utf8(bytes)
                .map_err(|_| SqlError::invalid_value("invalid UTF-8 parameter"))?;
            return Ok(Value::Text(s.to_string()));
        }
        // Zero-allocation fast paths for numeric & boolean text parameters!
        if matches!(dt, DataType::Int2 | DataType::Int4 | DataType::Int8) {
            let n = parse_i64_fast(bytes).ok_or_else(|| {
                let s = String::from_utf8_lossy(bytes);
                SqlError::invalid_value(format!("invalid integer: \"{s}\""))
            })?;
            return Ok(Value::Int64(n));
        }
        let s = std::str::from_utf8(bytes)
            .map_err(|_| SqlError::invalid_value("invalid UTF-8 parameter"))?;
        return match dt {
            DataType::Float4 | DataType::Float8 | DataType::Numeric => {
                let f = s
                    .trim()
                    .parse::<f64>()
                    .map_err(|_| SqlError::invalid_value(format!("invalid float: \"{s}\"")))?;
                Ok(Value::Float64(f))
            }
            DataType::Bool => match s.trim().to_ascii_lowercase().as_str() {
                "t" | "true" | "1" | "yes" | "on" => Ok(Value::Bool(true)),
                "f" | "false" | "0" | "no" | "off" => Ok(Value::Bool(false)),
                _ => Err(SqlError::invalid_value(format!("invalid boolean: \"{s}\""))),
            },
            DataType::Text => Ok(Value::Text(s.to_string())),
            _ => Value::Text(s.to_string()).cast_to(&dt),
        };
    }

    // Binary format (format == 1)
    match dt {
        DataType::Bool => {
            if bytes.is_empty() {
                return Err(SqlError::invalid_value("empty binary bool"));
            }
            Ok(Value::Bool(bytes[0] != 0))
        }
        DataType::Int2 => {
            if bytes.len() != 2 {
                return Err(SqlError::invalid_value("invalid binary int2 length"));
            }
            Ok(Value::Int64(i16::from_be_bytes([bytes[0], bytes[1]]) as i64))
        }
        DataType::Int4 => {
            if bytes.len() != 4 {
                return Err(SqlError::invalid_value("invalid binary int4 length"));
            }
            Ok(Value::Int64(
                i32::from_be_bytes(bytes.try_into().unwrap()) as i64
            ))
        }
        DataType::Int8 => {
            if bytes.len() != 8 {
                return Err(SqlError::invalid_value("invalid binary int8 length"));
            }
            Ok(Value::Int64(i64::from_be_bytes(bytes.try_into().unwrap())))
        }
        DataType::Float4 => {
            if bytes.len() != 4 {
                return Err(SqlError::invalid_value("invalid binary float4 length"));
            }
            Ok(Value::Float64(
                f32::from_be_bytes(bytes.try_into().unwrap()) as f64,
            ))
        }
        DataType::Float8 => {
            if bytes.len() != 8 {
                return Err(SqlError::invalid_value("invalid binary float8 length"));
            }
            Ok(Value::Float64(f64::from_be_bytes(
                bytes.try_into().unwrap(),
            )))
        }
        DataType::Bytea => Ok(Value::Bytea(bytes.to_vec())),
        DataType::Uuid => {
            if bytes.len() != 16 {
                return Err(SqlError::invalid_value("invalid binary uuid length"));
            }
            let arr: [u8; 16] = bytes.try_into().unwrap();
            Ok(Value::Uuid(Uuid::from_bytes(arr)))
        }
        DataType::Date => {
            if bytes.len() != 4 {
                return Err(SqlError::invalid_value("invalid binary date length"));
            }
            let pg_days = i32::from_be_bytes(bytes.try_into().unwrap());
            Ok(Value::Date(pg_days + PG_EPOCH_UNIX_DAYS))
        }
        DataType::Timestamp | DataType::Timestamptz => {
            if bytes.len() != 8 {
                return Err(SqlError::invalid_value("invalid binary timestamp length"));
            }
            let pg_us = i64::from_be_bytes(bytes.try_into().unwrap());
            Ok(Value::Timestamp(pg_us + PG_EPOCH_UNIX_MICROS))
        }
        DataType::Jsonb => {
            let slice = if bytes.first() == Some(&1) {
                &bytes[1..]
            } else {
                bytes
            };
            let v: serde_json::Value = serde_json::from_slice(slice)
                .map_err(|e| SqlError::invalid_value(format!("invalid binary jsonb: {e}")))?;
            Ok(Value::Jsonb(v))
        }
        _ => {
            let s = std::str::from_utf8(bytes)
                .map_err(|_| SqlError::invalid_value("invalid UTF-8 binary text"))?;
            Ok(Value::Text(s.to_string()))
        }
    }
}

/// Encode a `Value` into PostgreSQL wire format (0 = text, 1 = binary) matching `col_type`.
pub fn encode_field(val: &Value, col_type: &DataType, format: i16) -> Option<Vec<u8>> {
    if val.is_null() {
        return None;
    }
    if format == 0 {
        return Some(val.to_pg_text().into_bytes());
    }
    // Binary encoding matching `col_type`
    match col_type {
        DataType::Bool => {
            let b = val.as_bool().ok().flatten().unwrap_or(false);
            Some(vec![if b { 1 } else { 0 }])
        }
        DataType::Int2 => {
            let i = val.as_i64().ok().flatten().unwrap_or(0) as i16;
            Some(i.to_be_bytes().to_vec())
        }
        DataType::Int4 => {
            let i = val.as_i64().ok().flatten().unwrap_or(0) as i32;
            Some(i.to_be_bytes().to_vec())
        }
        DataType::Int8 => {
            let i = val.as_i64().ok().flatten().unwrap_or(0);
            Some(i.to_be_bytes().to_vec())
        }
        DataType::Float4 => {
            let f = val.as_f64().ok().flatten().unwrap_or(0.0) as f32;
            Some(f.to_be_bytes().to_vec())
        }
        DataType::Float8 => {
            let f = val.as_f64().ok().flatten().unwrap_or(0.0);
            Some(f.to_be_bytes().to_vec())
        }
        DataType::Bytea => match val {
            Value::Bytea(b) => Some(b.clone()),
            other => Some(other.to_pg_text().into_bytes()),
        },
        DataType::Uuid => match val {
            Value::Uuid(u) => Some(u.as_bytes().to_vec()),
            other => Uuid::parse_str(&other.to_pg_text())
                .ok()
                .map(|u| u.as_bytes().to_vec())
                .or_else(|| Some(other.to_pg_text().into_bytes())),
        },
        DataType::Date => match val {
            Value::Date(d) => Some((*d - PG_EPOCH_UNIX_DAYS).to_be_bytes().to_vec()),
            other => Some(other.to_pg_text().into_bytes()),
        },
        DataType::Timestamp | DataType::Timestamptz => match val {
            Value::Timestamp(us) => Some((*us - PG_EPOCH_UNIX_MICROS).to_be_bytes().to_vec()),
            other => Some(other.to_pg_text().into_bytes()),
        },
        DataType::Jsonb => {
            let s = val.to_pg_text();
            let mut out = Vec::with_capacity(1 + s.len());
            out.push(1u8); // JSONB binary version 1
            out.extend_from_slice(s.as_bytes());
            Some(out)
        }
        _ => Some(val.to_pg_text().into_bytes()),
    }
}

// ============================================================================
// PG Wire v3 Backend Message Writers
// ============================================================================

fn write_framed(buf: &mut BytesMut, tag: u8, payload: &[u8]) {
    buf.put_u8(tag);
    buf.put_i32((4 + payload.len()) as i32);
    buf.extend_from_slice(payload);
}

pub fn write_auth_ok(buf: &mut BytesMut) {
    write_framed(buf, b'R', &0i32.to_be_bytes());
}

pub fn write_parameter_status(buf: &mut BytesMut, key: &str, val: &str) {
    let mut p = Vec::with_capacity(key.len() + val.len() + 2);
    p.extend_from_slice(key.as_bytes());
    p.push(0);
    p.extend_from_slice(val.as_bytes());
    p.push(0);
    write_framed(buf, b'S', &p);
}

pub fn write_backend_key_data(buf: &mut BytesMut, pid: i32, secret: i32) {
    let mut p = [0u8; 8];
    p[0..4].copy_from_slice(&pid.to_be_bytes());
    p[4..8].copy_from_slice(&secret.to_be_bytes());
    write_framed(buf, b'K', &p);
}

pub fn write_ready_for_query(buf: &mut BytesMut, status: u8) {
    write_framed(buf, b'Z', &[status]);
}

pub fn write_parse_complete(buf: &mut BytesMut) {
    write_framed(buf, b'1', &[]);
}

pub fn write_bind_complete(buf: &mut BytesMut) {
    write_framed(buf, b'2', &[]);
}

pub fn write_close_complete(buf: &mut BytesMut) {
    write_framed(buf, b'3', &[]);
}

pub fn write_no_data(buf: &mut BytesMut) {
    write_framed(buf, b'n', &[]);
}

pub fn write_empty_query(buf: &mut BytesMut) {
    write_framed(buf, b'I', &[]);
}

#[inline]
pub fn write_command_complete(buf: &mut BytesMut, tag: &str) {
    buf.put_u8(b'C');
    buf.put_i32((4 + tag.len() + 1) as i32);
    buf.extend_from_slice(tag.as_bytes());
    buf.put_u8(0);
}

pub fn write_parameter_description(buf: &mut BytesMut, oids: &[i32]) {
    let mut p = Vec::with_capacity(2 + oids.len() * 4);
    p.extend_from_slice(&(oids.len() as i16).to_be_bytes());
    for &oid in oids {
        p.extend_from_slice(&oid.to_be_bytes());
    }
    write_framed(buf, b't', &p);
}

pub fn write_row_description(buf: &mut BytesMut, cols: &[ColumnInfo], formats: &[i16]) {
    let mut p = Vec::with_capacity(2 + cols.len() * 28);
    p.extend_from_slice(&(cols.len() as i16).to_be_bytes());
    for (i, c) in cols.iter().enumerate() {
        let fmt = if formats.len() == 1 {
            formats[0]
        } else {
            *formats.get(i).unwrap_or(&0)
        };
        p.extend_from_slice(c.name.as_bytes());
        p.push(0);
        p.extend_from_slice(&0i32.to_be_bytes()); // table OID
        p.extend_from_slice(&0i16.to_be_bytes()); // attr num
        p.extend_from_slice(&c.data_type.pg_oid().to_be_bytes());
        p.extend_from_slice(&c.data_type.pg_type_size().to_be_bytes());
        p.extend_from_slice(&(-1i32).to_be_bytes()); // type modifier
        p.extend_from_slice(&fmt.to_be_bytes());
    }
    write_framed(buf, b'T', &p);
}

pub fn write_data_row(buf: &mut BytesMut, row: &[Value], cols: &[ColumnInfo], formats: &[i16]) {
    let start = buf.len();
    buf.put_u8(b'D');
    buf.put_u32(0); // length placeholder
    buf.put_i16(row.len() as i16);
    for (i, val) in row.iter().enumerate() {
        let fmt = if formats.len() == 1 {
            formats[0]
        } else {
            *formats.get(i).unwrap_or(&0)
        };
        let dt = cols.get(i).map(|c| &c.data_type).unwrap_or(&DataType::Text);
        // Zero-alloc fast path for Int4/Int8 in text or binary format!
        match (val, dt, fmt) {
            (Value::Null, _, _) => buf.put_i32(-1),
            (Value::Int64(n), DataType::Int4, 1) => {
                buf.put_i32(4);
                buf.put_i32(*n as i32);
            }
            (Value::Int64(n), DataType::Int8, 1) => {
                buf.put_i32(8);
                buf.put_i64(*n);
            }
            (Value::Int64(n), _, 0) => {
                let mut tmp = [0u8; 24];
                let s = format_i64_stack(*n, &mut tmp);
                buf.put_i32(s.len() as i32);
                buf.extend_from_slice(s);
            }
            (Value::Text(s), _, _) => {
                let b = s.as_bytes();
                buf.put_i32(b.len() as i32);
                buf.extend_from_slice(b);
            }
            _ => match encode_field(val, dt, fmt) {
                None => buf.put_i32(-1),
                Some(bytes) => {
                    buf.put_i32(bytes.len() as i32);
                    buf.extend_from_slice(&bytes);
                }
            },
        }
    }
    let len = (buf.len() - start - 1) as u32;
    buf[start + 1..start + 5].copy_from_slice(&len.to_be_bytes());
}

/// Ultra-tight zero-alloc `DataRow` writer for single-column point lookups (`pgbench -S` hot path!).
#[inline]
pub fn write_single_col_data_row(buf: &mut BytesMut, val: &Value, dt: &DataType, fmt: i16) {
    match (val, dt, fmt) {
        (Value::Null, _, _) => {
            buf.put_u8(b'D');
            buf.put_i32(4 + 2 + 4);
            buf.put_i16(1);
            buf.put_i32(-1);
        }
        (Value::Int64(n), DataType::Int4, 1) => {
            buf.put_u8(b'D');
            buf.put_i32(4 + 2 + 4 + 4);
            buf.put_i16(1);
            buf.put_i32(4);
            buf.put_i32(*n as i32);
        }
        (Value::Int64(n), DataType::Int8, 1) => {
            buf.put_u8(b'D');
            buf.put_i32(4 + 2 + 4 + 8);
            buf.put_i16(1);
            buf.put_i32(8);
            buf.put_i64(*n);
        }
        (Value::Int64(n), _, 0) => {
            let mut tmp = [0u8; 24];
            let s = format_i64_stack(*n, &mut tmp);
            buf.put_u8(b'D');
            buf.put_i32((4 + 2 + 4 + s.len()) as i32);
            buf.put_i16(1);
            buf.put_i32(s.len() as i32);
            buf.extend_from_slice(s);
        }
        _ => {
            let cols = [ColumnInfo {
                name: String::new(),
                data_type: dt.clone(),
            }];
            write_data_row(buf, std::slice::from_ref(val), &cols, &[fmt]);
        }
    }
}

#[inline]
fn format_i64_stack(n: i64, buf: &mut [u8; 24]) -> &[u8] {
    if n == 0 {
        buf[23] = b'0';
        return &buf[23..24];
    }
    let neg = n < 0;
    let mut u = if neg {
        n.wrapping_neg() as u64
    } else {
        n as u64
    };
    let mut pos = 24;
    while u > 0 {
        pos -= 1;
        buf[pos] = b'0' + (u % 10) as u8;
        u /= 10;
    }
    if neg {
        pos -= 1;
        buf[pos] = b'-';
    }
    &buf[pos..24]
}

pub fn write_copy_in_response(buf: &mut BytesMut, num_cols: usize) {
    let mut p = Vec::with_capacity(3 + num_cols * 2);
    p.push(0u8); // text format
    p.extend_from_slice(&(num_cols as i16).to_be_bytes());
    for _ in 0..num_cols {
        p.extend_from_slice(&0i16.to_be_bytes());
    }
    write_framed(buf, b'G', &p);
}

/// PostgreSQL Wire Protocol v3 `NotificationResponse` (`'A'`) for `LISTEN`/`NOTIFY`
/// and automatic reactive CoW commit notifications!
pub fn write_notification_response(buf: &mut BytesMut, pid: i32, channel: &str, payload: &str) {
    buf.put_u8(b'A');
    buf.put_i32((4 + 4 + channel.len() + 1 + payload.len() + 1) as i32);
    buf.put_i32(pid);
    buf.extend_from_slice(channel.as_bytes());
    buf.put_u8(0);
    buf.extend_from_slice(payload.as_bytes());
    buf.put_u8(0);
}

pub fn write_error_response(buf: &mut BytesMut, sqlstate: &str, message: &str) {
    let mut p = Vec::with_capacity(32 + message.len());
    p.push(b'S');
    p.extend_from_slice(b"ERROR\0");
    p.push(b'V');
    p.extend_from_slice(b"ERROR\0");
    p.push(b'C');
    p.extend_from_slice(sqlstate.as_bytes());
    p.push(0);
    p.push(b'M');
    p.extend_from_slice(message.as_bytes());
    p.push(0);
    p.push(0); // terminator
    write_framed(buf, b'E', &p);
}
