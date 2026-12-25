//! Official SQLite / DuckDB / CockroachDB `sqllogictest` Corpus Runner!
//!
//! Parses and executes real `.test` files from `.refs/sqllogictest/test/` directly against KvistDB,
//! verifying exact value lists AND MD5 result hashes (`N values hashing to <md5>`).
//!
//! Run with: `cargo run --release -p kvist-db --example official_sqllogictest`

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::Instant;

use kvist_db::{KvistDb, Value};

#[derive(Debug)]
enum SltRecord {
    Statement {
        expect_ok: bool,
        sql: String,
    },
    Query {
        types: String,
        sort_mode: String,
        sql: String,
        expected: QueryExpected,
    },
}

#[derive(Debug)]
enum QueryExpected {
    Values(Vec<String>),
    Hash { count: usize, md5: String },
}

fn parse_slt(text: &str) -> Vec<SltRecord> {
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0usize;
    let mut out = Vec::new();
    let mut skip_next = false;

    while i < lines.len() {
        let line = lines[i].trim();
        i += 1;
        if line.is_empty() || line.starts_with('#') || line.starts_with("hash-threshold") {
            continue;
        }
        if let Some(target) = line.strip_prefix("onlyif ") {
            if target.trim() != "postgresql" {
                skip_next = true;
            }
            continue;
        }
        if let Some(target) = line.strip_prefix("skipif ") {
            if target.trim() == "postgresql" {
                skip_next = true;
            }
            continue;
        }
        if line == "halt" {
            break;
        }

        if line.starts_with("statement ") {
            let expect_ok = line.contains("ok");
            let mut sql_lines = Vec::new();
            while i < lines.len() && !lines[i].trim().is_empty() {
                sql_lines.push(lines[i]);
                i += 1;
            }
            if skip_next {
                skip_next = false;
                continue;
            }
            out.push(SltRecord::Statement {
                expect_ok,
                sql: sql_lines.join("\n"),
            });
        } else if line.starts_with("query ") {
            let parts: Vec<&str> = line.split_whitespace().collect();
            let types = parts.get(1).copied().unwrap_or("").to_string();
            let sort_mode = parts.get(2).copied().unwrap_or("nosort").to_string();
            let mut sql_lines = Vec::new();
            while i < lines.len() && lines[i].trim() != "----" && !lines[i].trim().is_empty() {
                sql_lines.push(lines[i]);
                i += 1;
            }
            let mut exp_lines = Vec::new();
            if i < lines.len() && lines[i].trim() == "----" {
                i += 1;
                while i < lines.len() && !lines[i].trim().is_empty() {
                    exp_lines.push(lines[i].trim().to_string());
                    i += 1;
                }
            }
            if skip_next {
                skip_next = false;
                continue;
            }
            let expected = if exp_lines.len() == 1 && exp_lines[0].contains("values hashing to ") {
                let p: Vec<&str> = exp_lines[0].split_whitespace().collect();
                let count = p.first().and_then(|s| s.parse().ok()).unwrap_or(0);
                let md5 = p.last().copied().unwrap_or("").to_string();
                QueryExpected::Hash { count, md5 }
            } else {
                QueryExpected::Values(exp_lines)
            };
            out.push(SltRecord::Query {
                types,
                sort_mode,
                sql: sql_lines.join("\n"),
                expected,
            });
        }
    }
    out
}

fn format_slt_value(v: &Value, ty: char) -> String {
    match v {
        Value::Null => "NULL".into(),
        Value::Bool(b) => if *b { "1" } else { "0" }.into(),
        Value::Int64(n) => {
            if ty == 'R' {
                format!("{:.3}", *n as f64)
            } else {
                n.to_string()
            }
        }
        Value::Float64(f) => {
            if ty == 'I' {
                (*f as i64).to_string()
            } else {
                format!("{f:.3}")
            }
        }
        Value::Text(s) => {
            if s.is_empty() {
                "(empty)".into()
            } else {
                s.clone()
            }
        }
        other => other.to_pg_text(),
    }
}

/// Pure-Rust RFC 1321 MD5 (for verifying official `sqllogictest` result hashes!).
fn md5_hex(data: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let (mut a0, mut b0, mut c0, mut d0) =
        (0x67452301u32, 0xefcdab89u32, 0x98badcfeu32, 0x10325476u32);
    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (i, w) in m.iter_mut().enumerate() {
            *w = u32::from_le_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let tmp = d;
            d = c;
            c = b;
            b = b.wrapping_add(
                a.wrapping_add(f)
                    .wrapping_add(K[i])
                    .wrapping_add(m[g])
                    .rotate_left(S[i]),
            );
            a = tmp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = String::with_capacity(32);
    for w in [a0, b0, c0, d0] {
        for b in w.to_le_bytes() {
            use std::fmt::Write;
            let _ = write!(&mut out, "{b:02x}");
        }
    }
    out
}

fn run_file(path: &Path, max_queries: usize) -> (usize, usize, Vec<(String, String)>) {
    let text = fs::read_to_string(path).unwrap();
    let records = parse_slt(&text);
    let db = KvistDb::open_in_memory().unwrap();
    let mut sess = db.session();

    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut samples: Vec<(String, String)> = Vec::new();
    let mut q_seen = 0usize;

    for rec in records {
        match rec {
            SltRecord::Statement { expect_ok, sql } => {
                let res = sess.execute_sql(&sql);
                if res.is_ok() == expect_ok {
                    passed += 1;
                } else {
                    failed += 1;
                    if samples.len() < 8 {
                        samples.push((
                            sql.chars().take(120).collect(),
                            format!("expected ok={expect_ok}, got {:?}", res.err()),
                        ));
                    }
                }
            }
            SltRecord::Query {
                types,
                sort_mode,
                sql,
                expected,
            } => {
                if q_seen >= max_queries {
                    break;
                }
                q_seen += 1;
                match sess.execute_sql(&sql) {
                    Err(e) => {
                        failed += 1;
                        if samples.len() < 8 {
                            samples.push((sql.chars().take(140).collect(), format!("ERR: {e}")));
                        }
                    }
                    Ok(mut qrs) => {
                        let qr = qrs
                            .pop()
                            .unwrap_or_else(|| kvist_db::QueryResult::empty(""));
                        let tchars: Vec<char> = types.chars().collect();
                        let mut formatted_rows: Vec<Vec<String>> = qr
                            .rows
                            .iter()
                            .map(|row| {
                                row.iter()
                                    .enumerate()
                                    .map(|(ci, v)| {
                                        format_slt_value(v, *tchars.get(ci).unwrap_or(&'T'))
                                    })
                                    .collect()
                            })
                            .collect();

                        if sort_mode == "rowsort" {
                            formatted_rows.sort();
                        }
                        let mut flat: Vec<String> = formatted_rows.into_iter().flatten().collect();
                        if sort_mode == "valuesort" {
                            flat.sort();
                        }

                        let ok = match &expected {
                            QueryExpected::Values(exp) => &flat == exp,
                            QueryExpected::Hash { count, md5 } => {
                                if flat.len() != *count {
                                    false
                                } else {
                                    let mut payload = String::new();
                                    for v in &flat {
                                        payload.push_str(v);
                                        payload.push('\n');
                                    }
                                    &md5_hex(payload.as_bytes()) == md5
                                }
                            }
                        };
                        if ok {
                            passed += 1;
                        } else {
                            failed += 1;
                            if samples.len() < 8 {
                                samples.push((
                                    sql.chars().take(140).collect(),
                                    format!(
                                        "MISMATCH got_len={} first={:?} expected={:?}",
                                        flat.len(),
                                        flat.iter().take(4).collect::<Vec<_>>(),
                                        match &expected {
                                            QueryExpected::Values(v) => format!(
                                                "{:?}",
                                                v.iter().take(4).collect::<Vec<_>>()
                                            ),
                                            QueryExpected::Hash { count, md5 } =>
                                                format!("{count} values hash {md5}"),
                                        }
                                    ),
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
    (passed, failed, samples)
}

fn main() {
    let files: &[(&str, usize)] = &[
        (".refs/sqllogictest/test/select1.test", 1500),
        (".refs/sqllogictest/test/select2.test", 1500),
        (".refs/sqllogictest/test/select3.test", 1500),
        (
            ".refs/sqllogictest/test/index/between/10/slt_good_0.test",
            1500,
        ),
        (".refs/sqllogictest/test/index/in/10/slt_good_0.test", 1500),
        (
            ".refs/sqllogictest/test/index/orderby/10/slt_good_0.test",
            1500,
        ),
        (
            ".refs/sqllogictest/test/random/aggregates/slt_good_0.test",
            1500,
        ),
        (
            ".refs/sqllogictest/test/random/groupby/slt_good_0.test",
            1500,
        ),
        (".refs/sqllogictest/test/random/expr/slt_good_0.test", 1500),
    ];
    println!("=== OFFICIAL SQLLOGICTEST CORPUS RUNNER (KvistDB) ===");
    let t0 = Instant::now();
    let mut tot_pass = 0usize;
    let mut tot_fail = 0usize;
    let mut err_buckets: HashMap<String, usize> = HashMap::new();

    for &(f, cap) in files {
        let p = Path::new(f);
        if !p.exists() {
            println!("  [missing] {f}");
            continue;
        }
        let tf = Instant::now();
        let (pass, fail, samples) = run_file(p, cap);
        tot_pass += pass;
        tot_fail += fail;
        let pct = if pass + fail > 0 {
            100.0 * pass as f64 / (pass + fail) as f64
        } else {
            100.0
        };
        println!(
            "  {:58} {:4}/{:4} ({:5.1}%) in {:6.1} ms",
            f,
            pass,
            pass + fail,
            pct,
            tf.elapsed().as_secs_f64() * 1000.0
        );
        for (sql, err) in samples.into_iter().take(2) {
            let key: String = err.chars().take(60).collect();
            *err_buckets.entry(key).or_insert(0) += 1;
            println!("      FAIL: {} => {}", sql.replace('\n', " "), err);
        }
    }
    let pct = if tot_pass + tot_fail > 0 {
        100.0 * tot_pass as f64 / (tot_pass + tot_fail) as f64
    } else {
        100.0
    };
    println!(
        "TOTAL: {tot_pass}/{} ({pct:.1}%) in {:.2}s",
        tot_pass + tot_fail,
        t0.elapsed().as_secs_f64()
    );
}
