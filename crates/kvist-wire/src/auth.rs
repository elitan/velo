//! PostgreSQL SCRAM-SHA-256 (RFC 5802 / RFC 7677) authentication and `rustls` TLS helpers.

use std::collections::HashMap;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use bytes::{BufMut, BytesMut};
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

/// Looks up the password for a branch; `None` if the branch does not exist.
pub type BranchPasswordFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Authentication mode for `PgWireServer`.
#[derive(Clone, Default)]
pub enum AuthMode {
    /// Local dev / embedded mode: trust all connections without password challenge.
    #[default]
    Trust,
    /// Production PostgreSQL `SCRAM-SHA-256` challenge-response authentication.
    /// Map of `username -> plaintext password`.
    ScramSha256(Arc<HashMap<String, String>>),
    /// `SCRAM-SHA-256` where every branch has its own password, so a connection string for one
    /// branch does not open any other. Maps `branch -> password`.
    PerBranch(BranchPasswordFn),
}

impl AuthMode {
    pub fn scram_single(user: impl Into<String>, password: impl Into<String>) -> Self {
        let mut map = HashMap::new();
        map.insert(user.into(), password.into());
        Self::ScramSha256(Arc::new(map))
    }
}

pub(crate) fn random_password() -> String {
    let mut raw = [0u8; 24];
    rand::rng().fill_bytes(&mut raw);
    B64.encode(raw)
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(msg);
    let res = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&res);
    out
}

/// PBKDF2-HMAC-SHA256 (`Hi(str, salt, i)` per RFC 5802).
fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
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
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn write_auth_sasl(buf: &mut BytesMut) {
    // 'R', len, int32(10 = AuthenticationSASL), "SCRAM-SHA-256\0\0"
    let mech = b"SCRAM-SHA-256\0\0";
    buf.put_u8(b'R');
    buf.put_i32((4 + 4 + mech.len()) as i32);
    buf.put_i32(10);
    buf.extend_from_slice(mech);
}

pub fn write_auth_sasl_continue(buf: &mut BytesMut, server_first: &str) {
    buf.put_u8(b'R');
    buf.put_i32((4 + 4 + server_first.len()) as i32);
    buf.put_i32(11);
    buf.extend_from_slice(server_first.as_bytes());
}

pub fn write_auth_sasl_final(buf: &mut BytesMut, server_final: &str) {
    buf.put_u8(b'R');
    buf.put_i32((4 + 4 + server_final.len()) as i32);
    buf.put_i32(12);
    buf.extend_from_slice(server_final.as_bytes());
}

/// Active server-side SCRAM-SHA-256 handshake state.
pub struct ScramServerState {
    salted_password: [u8; 32],
    combined_nonce: String,
    auth_message_prefix: String,
    /// The final message repeats the header in base64.
    channel_binding: String,
}

impl ScramServerState {
    /// Parse client's `SASLInitialResponse` body and produce `server-first-message`.
    pub fn handle_initial(password: &str, body: &[u8]) -> Result<(Self, String), String> {
        let mech_end = body
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| "malformed SASLInitialResponse".to_string())?;
        let mech = std::str::from_utf8(&body[..mech_end]).unwrap_or("");
        if mech != "SCRAM-SHA-256" {
            return Err(format!("unsupported SASL mechanism '{mech}'"));
        }
        let pos = mech_end + 1;
        if pos + 4 > body.len() {
            return Err("truncated SASLInitialResponse length".into());
        }
        let init_len = i32::from_be_bytes(body[pos..pos + 4].try_into().unwrap());
        if init_len < 0 || pos + 4 + init_len as usize > body.len() {
            return Err("invalid SASLInitialResponse payload length".into());
        }
        let client_first = std::str::from_utf8(&body[pos + 4..pos + 4 + init_len as usize])
            .map_err(|_| "non-UTF8 SCRAM client-first-message".to_string())?;

        // The GS2 header: no channel binding, no other user.
        let (gs2_header, client_first_bare) = client_first
            .split_at_checked(3)
            .filter(|(header, _)| ["n,,", "y,,"].contains(header))
            .ok_or_else(|| "bad GS2 header in SCRAM client-first-message".to_string())?;

        let mut client_nonce = None;
        for part in client_first_bare.split(',') {
            if let Some(r) = part.strip_prefix("r=") {
                client_nonce = Some(r.to_string());
            }
        }
        let client_nonce =
            client_nonce.ok_or_else(|| "missing client nonce in SCRAM".to_string())?;

        let mut salt = [0u8; 16];
        let mut srv_nonce_raw = [0u8; 18];
        rand::rng().fill_bytes(&mut salt);
        rand::rng().fill_bytes(&mut srv_nonce_raw);
        let salt_b64 = B64.encode(salt);
        let srv_nonce = B64.encode(srv_nonce_raw);
        let combined_nonce = format!("{client_nonce}{srv_nonce}");
        let iterations = 4096u32;

        let salted_password = pbkdf2_sha256(password.as_bytes(), &salt, iterations);
        let server_first = format!("r={combined_nonce},s={salt_b64},i={iterations}");
        let auth_message_prefix = format!("{client_first_bare},{server_first},");

        Ok((
            Self {
                salted_password,
                combined_nonce,
                auth_message_prefix,
                channel_binding: format!("c={},", B64.encode(gs2_header)),
            },
            server_first,
        ))
    }

    /// Verify client's `SASLResponse` proof and return `server-final-message` (`v=<sig>`).
    pub fn handle_final(&self, body: &[u8]) -> Result<String, String> {
        let client_final = std::str::from_utf8(body)
            .map_err(|_| "non-UTF8 SCRAM client-final-message".to_string())?;
        let (without_proof, proof_b64) = client_final
            .rsplit_once(",p=")
            .ok_or_else(|| "missing proof in SCRAM client-final-message".to_string())?;

        if !without_proof.starts_with(&self.channel_binding) {
            return Err("SCRAM channel binding mismatch".into());
        }

        // Validate combined nonce matches
        let mut got_nonce = None;
        for part in without_proof.split(',') {
            if let Some(r) = part.strip_prefix("r=") {
                got_nonce = Some(r);
            }
        }
        if got_nonce != Some(self.combined_nonce.as_str()) {
            return Err("SCRAM nonce mismatch".into());
        }

        let client_proof = B64
            .decode(proof_b64.trim())
            .map_err(|_| "invalid base64 client proof".to_string())?;
        if client_proof.len() != 32 {
            return Err("invalid SCRAM proof length".into());
        }

        let auth_message = format!("{}{}", self.auth_message_prefix, without_proof);
        let client_key = hmac_sha256(&self.salted_password, b"Client Key");
        let stored_key = Sha256::digest(client_key);
        let client_sig = hmac_sha256(&stored_key, auth_message.as_bytes());

        let mut recovered_client_key = [0u8; 32];
        for i in 0..32 {
            recovered_client_key[i] = client_proof[i] ^ client_sig[i];
        }
        let recovered_stored = Sha256::digest(recovered_client_key);
        if !constant_time_eq(&recovered_stored, &stored_key) {
            return Err("password authentication failed".into());
        }

        let server_key = hmac_sha256(&self.salted_password, b"Server Key");
        let server_sig = hmac_sha256(&server_key, auth_message.as_bytes());
        Ok(format!("v={}", B64.encode(server_sig)))
    }
}
