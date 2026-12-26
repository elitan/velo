use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use hmac::{Hmac, Mac};
use kvist_core::{KvistError, Result};
use rand::RngCore;
use sha2::Sha256;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

type HmacSha256 = Hmac<Sha256>;
const LOGIN_TIMEOUT: Duration = Duration::from_secs(60);

const SSL_REQUEST_CODE: u32 = 80877103;
const GSS_REQUEST_CODE: u32 = 80877104;
const CANCEL_REQUEST_CODE: u32 = 80877102;
const PROTOCOL_V3_0: u32 = 196608;
/// Startup parameter that tells the branch backend who the proxy connects for.
const CLIENT_ADDR_PARAM: &str = "kvist.client_addr";
const MAX_STARTUP_LEN: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteResolution {
    /// Routed via `options=endpoint=<branch>` or `-c kvist.branch=<branch>`.
    Options(String),
    /// Routed via `user=<pg_user>@<branch>`.
    UserSuffix(String),
    /// No explicit branch token — fall back to SNI or the default branch.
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

/// PostgreSQL wire-protocol `CancelRequest` packet (16 bytes total).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CancelRequest {
    pub pid: i32,
    pub secret_key: i32,
    pub raw_bytes: [u8; 16],
}

/// Result of reading a single PostgreSQL pre-startup or startup packet.
#[derive(Debug, Clone)]
pub enum HandshakeStep {
    Startup(ParsedStartup),
    Cancel(CancelRequest),
    SslRequested,
    Eof,
}

/// Read the next PostgreSQL pre-startup/startup packet from a client stream.
/// Declines `GSSENCRequest` with `'N'` automatically; returns `SslRequested` on
/// `SSLRequest` so the caller can decide whether to upgrade to TLS or decline with `'N'`.
pub async fn read_handshake_step<S>(stream: &mut S) -> Result<HandshakeStep>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    for _ in 0..4 {
        let mut len_buf = [0u8; 4];
        match stream.read_exact(&mut len_buf).await {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(HandshakeStep::Eof),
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
            SSL_REQUEST_CODE => {
                return Ok(HandshakeStep::SslRequested);
            }
            GSS_REQUEST_CODE => {
                stream
                    .write_all(b"N")
                    .await
                    .map_err(|e| KvistError::Proxy(format!("failed declining GSS: {e}")))?;
                continue;
            }
            CANCEL_REQUEST_CODE => {
                if total_len != 16 || body.len() != 12 {
                    return Err(KvistError::Proxy(format!(
                        "invalid PostgreSQL CancelRequest length: {total_len}"
                    )));
                }
                let pid = i32::from_be_bytes([body[4], body[5], body[6], body[7]]);
                let secret_key = i32::from_be_bytes([body[8], body[9], body[10], body[11]]);
                let mut raw_bytes = [0u8; 16];
                raw_bytes[0..4].copy_from_slice(&len_buf);
                raw_bytes[4..16].copy_from_slice(&body);
                return Ok(HandshakeStep::Cancel(CancelRequest {
                    pid,
                    secret_key,
                    raw_bytes,
                }));
            }
            PROTOCOL_V3_0 => {
                return Ok(HandshakeStep::Startup(parse_v3_startup(&body[4..])?));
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

/// Read the initial PostgreSQL handshake from a client TCP stream, declining SSL with `'N'`.
pub async fn read_startup_message<S>(stream: &mut S) -> Result<Option<ParsedStartup>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    for _ in 0..4 {
        match read_handshake_step(stream).await? {
            HandshakeStep::SslRequested => {
                stream
                    .write_all(b"N")
                    .await
                    .map_err(|e| KvistError::Proxy(format!("failed declining SSL: {e}")))?;
            }
            HandshakeStep::Startup(parsed) => return Ok(Some(parsed)),
            HandshakeStep::Cancel(_) | HandshakeStep::Eof => return Ok(None),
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
        } else if k == CLIENT_ADDR_PARAM {
            // Only the proxy itself says where a client comes from.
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
        let normalized = tok.trim_start_matches("--").trim_start_matches("-c");
        if let Some(val) = normalized
            .strip_prefix("endpoint=")
            .or_else(|| normalized.strip_prefix("kvist.branch="))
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

/// Adds the client's address to a startup packet, for the backend's list of sessions.
pub(crate) fn startup_with_client_addr(packet: &[u8], addr: &std::net::SocketAddr) -> Vec<u8> {
    let mut out = packet[..packet.len() - 1].to_vec();
    for part in [CLIENT_ADDR_PARAM, &addr.to_string(), ""] {
        out.extend_from_slice(part.as_bytes());
        out.push(0);
    }
    let len = (out.len() as u32).to_be_bytes();
    out[..4].copy_from_slice(&len);
    out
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

/// Encode a valid PostgreSQL v3 `ErrorResponse` ('E') matching `kvist-wire`'s FATAL wire format
/// (`S=FATAL`, `V=FATAL`, `C=<sqlstate>`, `M=<message>`) so clients cannot distinguish proxy vs backend auth errors.
pub fn encode_pg_error(sqlstate: &str, message: &str) -> Vec<u8> {
    let mut body = Vec::new();
    // Localized & non-localized severity (matches kvist-wire::codec::write_fatal_error_response)
    body.push(b'S');
    body.extend_from_slice(b"FATAL\0");
    body.push(b'V');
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

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(msg);
    let res = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&res);
    out
}

fn pbkdf2_sha256_dummy(password: &[u8], salt: &[u8], iterations: u32) {
    let mut salt_block = Vec::with_capacity(salt.len() + 4);
    salt_block.extend_from_slice(salt);
    salt_block.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac_sha256(password, &salt_block);
    let mut out = u;
    for _ in 1..iterations {
        u = hmac_sha256(password, &u);
        for (o, b) in out.iter_mut().zip(u.iter()) {
            *o ^= *b;
        }
    }
    std::hint::black_box(out);
}

fn encode_auth_sasl() -> Vec<u8> {
    let mech = b"SCRAM-SHA-256\0\0";
    let mut out = Vec::with_capacity(1 + 4 + 4 + mech.len());
    out.push(b'R');
    out.extend_from_slice(&((4 + 4 + mech.len()) as i32).to_be_bytes());
    out.extend_from_slice(&10i32.to_be_bytes());
    out.extend_from_slice(mech);
    out
}

fn encode_auth_sasl_continue(server_first: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 4 + 4 + server_first.len());
    out.push(b'R');
    out.extend_from_slice(&((4 + 4 + server_first.len()) as i32).to_be_bytes());
    out.extend_from_slice(&11i32.to_be_bytes());
    out.extend_from_slice(server_first.as_bytes());
    out
}

async fn read_sasl_message<S>(stream: &mut S) -> Result<Option<Vec<u8>>>
where
    S: AsyncRead + Unpin,
{
    let mut header = [0u8; 5];
    match tokio::time::timeout(LOGIN_TIMEOUT, stream.read_exact(&mut header)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Ok(Err(e)) => return Err(KvistError::Proxy(format!("failed reading SASL frame: {e}"))),
        Err(_) => return Err(KvistError::Proxy("SASL auth handshake timed out".into())),
    }
    if header[0] != b'p' {
        return Ok(None);
    }
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if !(4..=MAX_STARTUP_LEN).contains(&len) {
        return Err(KvistError::Proxy("invalid SASL message length".into()));
    }
    let mut body = vec![0u8; len - 4];
    tokio::time::timeout(LOGIN_TIMEOUT, stream.read_exact(&mut body))
        .await
        .map_err(|_| KvistError::Proxy("SASL auth handshake timed out".into()))?
        .map_err(|e| KvistError::Proxy(format!("failed reading SASL payload: {e}")))?;
    Ok(Some(body))
}

/// Run a dummy SCRAM-SHA-256 challenge-response handshake for an unknown branch and reject with
/// SQLSTATE `28P01`, so unauthenticated clients cannot enumerate which branches exist.
pub async fn reject_unknown_branch_scram<S>(stream: &mut S, user: &str) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let auth_failed = || {
        encode_pg_error(
            "28P01",
            &format!("password authentication failed for user \"{user}\""),
        )
    };
    stream
        .write_all(&encode_auth_sasl())
        .await
        .map_err(|e| KvistError::Proxy(format!("failed writing SASL challenge: {e}")))?;

    let Some(init_body) = read_sasl_message(stream).await? else {
        return Ok(());
    };
    let Some(mech_end) = init_body.iter().position(|&b| b == 0) else {
        let _ = stream.write_all(&auth_failed()).await;
        return Ok(());
    };
    let mech = std::str::from_utf8(&init_body[..mech_end]).unwrap_or("");
    let pos = mech_end + 1;
    if mech != "SCRAM-SHA-256" || pos + 4 > init_body.len() {
        let _ = stream.write_all(&auth_failed()).await;
        return Ok(());
    }
    let init_len = i32::from_be_bytes(init_body[pos..pos + 4].try_into().unwrap());
    if init_len < 0 || pos + 4 + init_len as usize > init_body.len() {
        let _ = stream.write_all(&auth_failed()).await;
        return Ok(());
    }
    let Ok(client_first) = std::str::from_utf8(&init_body[pos + 4..pos + 4 + init_len as usize])
    else {
        let _ = stream.write_all(&auth_failed()).await;
        return Ok(());
    };
    let Some((_, bare)) = client_first.split_once(",,") else {
        let _ = stream.write_all(&auth_failed()).await;
        return Ok(());
    };
    let Some(client_nonce) = bare.split(',').find_map(|p| p.strip_prefix("r=")) else {
        let _ = stream.write_all(&auth_failed()).await;
        return Ok(());
    };

    let mut salt = [0u8; 16];
    let mut srv_nonce = [0u8; 18];
    let mut dummy_pw = [0u8; 24];
    rand::rng().fill_bytes(&mut salt);
    rand::rng().fill_bytes(&mut srv_nonce);
    rand::rng().fill_bytes(&mut dummy_pw);
    pbkdf2_sha256_dummy(&dummy_pw, &salt, 4096);
    let server_first = format!(
        "r={client_nonce}{},s={},i=4096",
        B64.encode(srv_nonce),
        B64.encode(salt)
    );
    stream
        .write_all(&encode_auth_sasl_continue(&server_first))
        .await
        .map_err(|e| KvistError::Proxy(format!("failed writing SASL continue: {e}")))?;

    if read_sasl_message(stream).await?.is_none() {
        return Ok(());
    }
    let _ = stream.write_all(&auth_failed()).await;
    Ok(())
}

/// Passive state machine that scans PostgreSQL backend startup frames written to the client
/// to capture `BackendKeyData` (`'K'`, pid + secret_key) so `CancelRequest` packets can be
/// routed to the right branch backend. Once `'K'`, `'Z'`, or `'E'` is observed, it becomes
/// a zero-overhead pass-through.
#[derive(Debug)]
pub struct BackendKeySniffer {
    state: SnifferState,
}

#[derive(Debug)]
enum SnifferState {
    Header { buf: [u8; 5], filled: usize },
    CaptureKey { buf: [u8; 8], filled: usize },
    Skip { remaining: usize },
    Done,
}

impl Default for BackendKeySniffer {
    fn default() -> Self {
        Self::new()
    }
}

impl BackendKeySniffer {
    pub fn new() -> Self {
        Self {
            state: SnifferState::Header {
                buf: [0; 5],
                filled: 0,
            },
        }
    }

    /// Feed bytes written from backend -> client. Returns `Some((pid, secret_key))` once
    /// `BackendKeyData` has been captured.
    pub fn feed(&mut self, mut bytes: &[u8]) -> Option<(i32, i32)> {
        let mut found = None;
        while !bytes.is_empty() {
            match &mut self.state {
                SnifferState::Done => break,
                SnifferState::Header { buf, filled } => {
                    let take = (5 - *filled).min(bytes.len());
                    buf[*filled..*filled + take].copy_from_slice(&bytes[..take]);
                    *filled += take;
                    bytes = &bytes[take..];

                    if *filled == 5 {
                        let tag = buf[0];
                        let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
                        if len < 4 {
                            self.state = SnifferState::Done;
                            break;
                        }
                        let payload_len = len - 4;
                        if tag == b'K' && payload_len == 8 {
                            self.state = SnifferState::CaptureKey {
                                buf: [0; 8],
                                filled: 0,
                            };
                        } else if tag == b'Z' || tag == b'E' {
                            self.state = SnifferState::Done;
                            break;
                        } else if payload_len == 0 {
                            self.state = SnifferState::Header {
                                buf: [0; 5],
                                filled: 0,
                            };
                        } else {
                            self.state = SnifferState::Skip {
                                remaining: payload_len,
                            };
                        }
                    }
                }
                SnifferState::CaptureKey { buf, filled } => {
                    let take = (8 - *filled).min(bytes.len());
                    buf[*filled..*filled + take].copy_from_slice(&bytes[..take]);
                    *filled += take;
                    bytes = &bytes[take..];

                    if *filled == 8 {
                        let pid = i32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
                        let secret = i32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
                        found = Some((pid, secret));
                        self.state = SnifferState::Done;
                        break;
                    }
                }
                SnifferState::Skip { remaining } => {
                    let take = (*remaining).min(bytes.len());
                    *remaining -= take;
                    bytes = &bytes[take..];
                    if *remaining == 0 {
                        self.state = SnifferState::Header {
                            buf: [0; 5],
                            filled: 0,
                        };
                    }
                }
            }
        }
        found
    }
}

/// Wrapper around a client stream that passively sniffs `BackendKeyData` during
/// `tokio::io::copy_bidirectional` and notifies `on_key` when captured.
pub struct KeySniffingStream<S, F>
where
    F: FnMut(i32, i32) + Unpin,
{
    inner: S,
    sniffer: BackendKeySniffer,
    on_key: F,
}

impl<S, F> KeySniffingStream<S, F>
where
    F: FnMut(i32, i32) + Unpin,
{
    pub fn new(inner: S, on_key: F) -> Self {
        Self {
            inner,
            sniffer: BackendKeySniffer::new(),
            on_key,
        }
    }
}

impl<S: AsyncRead + Unpin, F: FnMut(i32, i32) + Unpin> AsyncRead for KeySniffingStream<S, F> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin, F: FnMut(i32, i32) + Unpin> AsyncWrite for KeySniffingStream<S, F> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        match Pin::new(&mut this.inner).poll_write(cx, buf) {
            Poll::Ready(Ok(n)) => {
                if let Some((pid, secret)) = this.sniffer.feed(&buf[..n]) {
                    (this.on_key)(pid, secret);
                }
                Poll::Ready(Ok(n))
            }
            other => other,
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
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

    #[test]
    fn only_the_proxy_sets_the_client_address() {
        let raw = encode_v3_startup(&[
            ("user".into(), "postgres".into()),
            (CLIENT_ADDR_PARAM.into(), "6.6.6.6:6".into()),
        ]);
        let parsed = parse_v3_startup(&raw[8..]).unwrap();
        let addr = "10.0.0.7:4321".parse().unwrap();
        let packet = startup_with_client_addr(&parsed.rewritten_bytes, &addr);
        let want = encode_v3_startup(&[
            ("user".into(), "postgres".into()),
            (CLIENT_ADDR_PARAM.into(), "10.0.0.7:4321".into()),
        ]);
        assert_eq!(packet, want);
    }

    #[test]
    fn extracts_and_strips_all_option_route_forms() {
        for opt in [
            "-cendpoint=acme/a",
            "--endpoint=acme/a",
            "-ckvist.branch=acme/a",
            "--kvist.branch=acme/a",
            "-c kvist.branch=acme/a",
        ] {
            let raw = encode_v3_startup(&[
                ("user".into(), "postgres".into()),
                ("database".into(), "postgres".into()),
                ("options".into(), format!("{opt} -c statement_timeout=500")),
            ]);
            let parsed = parse_v3_startup(&raw[8..]).unwrap();
            assert_eq!(
                parsed.route,
                RouteResolution::Options("acme/a".into()),
                "{opt}"
            );
            let text = String::from_utf8_lossy(&parsed.rewritten_bytes);
            assert!(!text.contains("endpoint="), "{opt}");
            assert!(!text.contains("kvist.branch="), "{opt}");
            assert!(text.contains("statement_timeout=500"), "{opt}");
        }
    }

    #[test]
    fn sniffs_backend_key_data_across_chunk_boundaries() {
        let mut stream = Vec::new();
        // AuthenticationOk: 'R', len 8, code 0
        stream.push(b'R');
        stream.extend_from_slice(&8u32.to_be_bytes());
        stream.extend_from_slice(&0u32.to_be_bytes());
        // ParameterStatus: 'S', len 14, "foo\0bar\0" (8 bytes + 4 len = 12)
        stream.push(b'S');
        stream.extend_from_slice(&12u32.to_be_bytes());
        stream.extend_from_slice(b"foo\0bar\0");
        // BackendKeyData: 'K', len 12, pid = 4242, secret = 987654321
        stream.push(b'K');
        stream.extend_from_slice(&12u32.to_be_bytes());
        stream.extend_from_slice(&4242i32.to_be_bytes());
        stream.extend_from_slice(&987654321i32.to_be_bytes());
        // ReadyForQuery: 'Z', len 5, 'I'
        stream.push(b'Z');
        stream.extend_from_slice(&5u32.to_be_bytes());
        stream.push(b'I');

        // Feed byte-by-byte to verify arbitrary chunk boundary handling
        let mut sniffer = BackendKeySniffer::new();
        let mut captured = None;
        for chunk in stream.chunks(3) {
            if let Some(key) = sniffer.feed(chunk) {
                captured = Some(key);
            }
        }
        assert_eq!(captured, Some((4242, 987654321)));
    }
}
