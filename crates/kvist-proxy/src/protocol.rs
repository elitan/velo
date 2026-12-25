use kvist_core::{KvistError, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const SSL_REQUEST_CODE: u32 = 80877103;
const GSS_REQUEST_CODE: u32 = 80877104;
const CANCEL_REQUEST_CODE: u32 = 80877102;
const PROTOCOL_V3_0: u32 = 196608;
const MAX_STARTUP_LEN: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteResolution {
    /// Routed via `options=endpoint=<branch>` or `-c kvist.branch=<branch>`.
    Options(String),
    /// Routed via `user=<pg_user>@<branch>`.
    UserSuffix(String),
    /// No explicit branch token — fall back to the default branch.
    Default,
}

#[derive(Debug, Clone)]
pub struct ParsedStartup {
    pub route: RouteResolution,
    pub database: String,
    pub user: String,
    /// Rewritten v3 StartupMessage bytes with Kvist routing tokens stripped so upstream
    /// PostgreSQL receives a 100% standard handshake.
    pub rewritten_bytes: Vec<u8>,
}

/// Read the initial PostgreSQL handshake from a client TCP stream.
/// Transparently answers `SSLRequest` / `GSSENCRequest` with `'N'` and parses the
/// subsequent v3 `StartupMessage`, extracting and stripping Kvist's branch routing token.
pub async fn read_startup_message<S>(stream: &mut S) -> Result<Option<ParsedStartup>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    for _ in 0..4 {
        let mut len_buf = [0u8; 4];
        match stream.read_exact(&mut len_buf).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => {
                return Err(KvistError::Proxy(format!(
                    "failed reading startup len: {e}"
                )));
            }
        }

        let total_len = u32::from_be_bytes(len_buf) as usize;
        if !(8..=MAX_STARTUP_LEN).contains(&total_len) {
            return Err(KvistError::Proxy(format!(
                "invalid PostgreSQL startup packet length: {total_len}"
            )));
        }

        let mut body = vec![0u8; total_len - 4];
        stream
            .read_exact(&mut body)
            .await
            .map_err(|e| KvistError::Proxy(format!("failed reading startup payload: {e}")))?;

        let code = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);

        match code {
            SSL_REQUEST_CODE | GSS_REQUEST_CODE => {
                // Decline SSL/GSS on the local plaintext listener; client proceeds with StartupMessage.
                stream
                    .write_all(b"N")
                    .await
                    .map_err(|e| KvistError::Proxy(format!("failed declining SSL/GSS: {e}")))?;
                continue;
            }
            CANCEL_REQUEST_CODE => {
                return Ok(None);
            }
            PROTOCOL_V3_0 => {
                return Ok(Some(parse_v3_startup(&body[4..])?));
            }
            other => {
                return Err(KvistError::Proxy(format!(
                    "unsupported PostgreSQL protocol code: {other}"
                )));
            }
        }
    }

    Err(KvistError::Proxy(
        "too many pre-startup negotiation messages".into(),
    ))
}

fn parse_v3_startup(payload: &[u8]) -> Result<ParsedStartup> {
    let mut params: Vec<(String, String)> = Vec::new();
    let mut i = 0;

    while i < payload.len() {
        if payload[i] == 0 {
            break;
        }
        let key_end = payload[i..]
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| KvistError::Proxy("unterminated startup parameter key".into()))?;
        let key = String::from_utf8_lossy(&payload[i..i + key_end]).to_string();
        i += key_end + 1;

        if i >= payload.len() {
            return Err(KvistError::Proxy("missing startup parameter value".into()));
        }
        let val_end = payload[i..]
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| KvistError::Proxy("unterminated startup parameter value".into()))?;
        let val = String::from_utf8_lossy(&payload[i..i + val_end]).to_string();
        i += val_end + 1;

        params.push((key, val));
    }

    let mut route = RouteResolution::Default;
    let mut user = String::from("postgres");
    let mut database = String::from("postgres");
    let mut rewritten_params: Vec<(String, String)> = Vec::with_capacity(params.len());

    for (k, v) in params {
        if k == "options" {
            let (extracted, cleaned_opts) = extract_route_from_options(&v);
            if let Some(r) = extracted {
                route = RouteResolution::Options(r);
            }
            if !cleaned_opts.is_empty() {
                rewritten_params.push((k, cleaned_opts));
            }
        } else if k == "user" {
            if let Some((real_user, branch_token)) = v.split_once('@')
                && !real_user.is_empty()
                && !branch_token.is_empty()
            {
                user = real_user.to_string();
                if matches!(route, RouteResolution::Default) {
                    route = RouteResolution::UserSuffix(branch_token.to_string());
                }
                rewritten_params.push((k, user.clone()));
                continue;
            }
            user = v.clone();
            rewritten_params.push((k, v));
        } else {
            if k == "database" {
                database = v.clone();
            }
            rewritten_params.push((k, v));
        }
    }

    let rewritten_bytes = encode_v3_startup(&rewritten_params);

    Ok(ParsedStartup {
        route,
        database,
        user,
        rewritten_bytes,
    })
}

/// Extract `endpoint=<branch>` or `-c kvist.branch=<branch>` from PostgreSQL `options` string
/// and return the remaining options cleanly stripped.
fn extract_route_from_options(options: &str) -> (Option<String>, String) {
    let tokens: Vec<&str> = options.split_whitespace().collect();
    let mut extracted = None;
    let mut kept: Vec<&str> = Vec::with_capacity(tokens.len());
    let mut idx = 0;

    while idx < tokens.len() {
        let tok = tokens[idx];
        if let Some(val) = tok.strip_prefix("endpoint=")
            && !val.is_empty()
        {
            extracted = Some(val.to_string());
            idx += 1;
            continue;
        }
        if let Some(val) = tok.strip_prefix("kvist.branch=")
            && !val.is_empty()
        {
            extracted = Some(val.to_string());
            idx += 1;
            continue;
        }
        if tok == "-c" && idx + 1 < tokens.len() {
            let next = tokens[idx + 1];
            if let Some(val) = next
                .strip_prefix("endpoint=")
                .or_else(|| next.strip_prefix("kvist.branch="))
                && !val.is_empty()
            {
                extracted = Some(val.to_string());
                idx += 2;
                continue;
            }
        }
        kept.push(tok);
        idx += 1;
    }

    (extracted, kept.join(" "))
}

pub fn encode_v3_startup(params: &[(String, String)]) -> Vec<u8> {
    let mut payload = Vec::new();
    for (k, v) in params {
        payload.extend_from_slice(k.as_bytes());
        payload.push(0);
        payload.extend_from_slice(v.as_bytes());
        payload.push(0);
    }
    payload.push(0);

    let total_len = (4 + 4 + payload.len()) as u32;
    let mut out = Vec::with_capacity(total_len as usize);
    out.extend_from_slice(&total_len.to_be_bytes());
    out.extend_from_slice(&PROTOCOL_V3_0.to_be_bytes());
    out.extend_from_slice(&payload);
    out
}

/// Encode a valid PostgreSQL v3 `ErrorResponse` ('E') so clients like `psql` display
/// Kvist's exact routing/wake error message cleanly.
pub fn encode_pg_error(sqlstate: &str, message: &str) -> Vec<u8> {
    let mut body = Vec::new();
    // Severity
    body.push(b'S');
    body.extend_from_slice(b"FATAL\0");
    // SQLSTATE
    body.push(b'C');
    body.extend_from_slice(sqlstate.as_bytes());
    body.push(0);
    // Human-readable message
    body.push(b'M');
    body.extend_from_slice(message.as_bytes());
    body.push(0);
    // Terminator
    body.push(0);

    let len = (4 + body.len()) as u32;
    let mut out = Vec::with_capacity(1 + len as usize);
    out.push(b'E');
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&body);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_and_strips_neon_options_route() {
        let raw = encode_v3_startup(&[
            ("user".into(), "postgres".into()),
            ("database".into(), "postgres".into()),
            (
                "options".into(),
                "endpoint=acme/pr-42 -c search_path=public".into(),
            ),
        ]);
        let parsed = parse_v3_startup(&raw[8..]).unwrap();
        assert_eq!(parsed.route, RouteResolution::Options("acme/pr-42".into()));
        assert_eq!(parsed.user, "postgres");
        // Verify rewritten bytes no longer contain `endpoint=`
        let text = String::from_utf8_lossy(&parsed.rewritten_bytes);
        assert!(!text.contains("endpoint="));
        assert!(text.contains("search_path=public"));
    }

    #[test]
    fn extracts_and_strips_user_suffix_route() {
        let raw = encode_v3_startup(&[
            ("user".into(), "postgres@feat-auth".into()),
            ("database".into(), "app".into()),
        ]);
        let parsed = parse_v3_startup(&raw[8..]).unwrap();
        assert_eq!(
            parsed.route,
            RouteResolution::UserSuffix("feat-auth".into())
        );
        assert_eq!(parsed.user, "postgres");
        let text = String::from_utf8_lossy(&parsed.rewritten_bytes);
        assert!(!text.contains("@feat-auth"));
    }
}
