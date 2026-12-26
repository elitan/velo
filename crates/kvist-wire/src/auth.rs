//! PostgreSQL SCRAM-SHA-256 (RFC 5802 / RFC 7677) authentication and `rustls` TLS helpers.

use std::collections::HashMap;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use bytes::{BufMut, BytesMut};
use hmac::{Hmac, KeyInit, Mac};
use rand::RngCore;
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

/// The longest message of a client that logs in, not counting the byte for its type.
///
/// Must stay equal to the limit in `server.rs`. `kvist-proxy` uses this one where it answers for
/// branches that don't exist, and its tests compare the two.
pub const MAX_SASL_MESSAGE_LEN: usize = 64 * 1024;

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

/// Stands in for the password of a user or branch that does not exist.
pub fn random_password() -> String {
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
    // Hashing the key takes as long as hashing a round, so do it only once.
    let keyed = HmacSha256::new_from_slice(password).expect("HMAC accepts any key length");
    let mut first = keyed.clone();
    first.update(salt);
    first.update(&1u32.to_be_bytes());
    let mut u: [u8; 32] = first.finalize().into_bytes().into();
    let mut out = u;
    for _ in 1..iterations {
        let mut round = keyed.clone();
        round.update(&u);
        u = round.finalize().into_bytes().into();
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

/// The parts of a client-first-message that the server needs.
#[derive(Debug, PartialEq)]
struct ClientFirst<'a> {
    gs2_header: &'a str,
    /// The message without the GS2 header.
    bare: &'a str,
    nonce: &'a str,
}

impl<'a> ClientFirst<'a> {
    fn parse(message: &'a [u8]) -> Result<Self, String> {
        let message = std::str::from_utf8(message)
            .map_err(|_| "non-UTF8 SCRAM client-first-message".to_string())?;

        // The GS2 header: no channel binding, no other user.
        let (gs2_header, bare) = message
            .split_at_checked(3)
            .filter(|(header, _)| ["n,,", "y,,"].contains(header))
            .ok_or_else(|| "bad GS2 header in SCRAM client-first-message".to_string())?;

        let mut nonces = bare.split(',').filter_map(|part| part.strip_prefix("r="));
        let nonce = nonces
            .next()
            .ok_or_else(|| "missing client nonce in SCRAM".to_string())?;
        if nonces.next().is_some() {
            return Err("more than one client nonce in SCRAM".into());
        }
        if nonce.is_empty() || !nonce.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("invalid client nonce in SCRAM".into());
        }
        Ok(Self {
            gs2_header,
            bare,
            nonce,
        })
    }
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
        let client_first = ClientFirst::parse(&body[pos + 4..pos + 4 + init_len as usize])?;

        let mut salt = [0u8; 16];
        let mut srv_nonce_raw = [0u8; 18];
        rand::rng().fill_bytes(&mut salt);
        rand::rng().fill_bytes(&mut srv_nonce_raw);
        let salt_b64 = B64.encode(salt);
        let srv_nonce = B64.encode(srv_nonce_raw);
        let combined_nonce = format!("{}{srv_nonce}", client_first.nonce);
        let iterations = 4096u32;

        let salted_password = pbkdf2_sha256(password.as_bytes(), &salt, iterations);
        let server_first = format!("r={combined_nonce},s={salt_b64},i={iterations}");
        let auth_message_prefix = format!("{},{server_first},", client_first.bare);

        Ok((
            Self {
                salted_password,
                combined_nonce,
                auth_message_prefix,
                channel_binding: format!("c={},", B64.encode(client_first.gs2_header)),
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The example exchange of RFC 7677, section 3.
    #[test]
    fn scram_matches_the_rfc() {
        let salt = B64.decode("W22ZaJ0SNY7soEsUEjb6gQ==").unwrap();
        let nonce = "rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0";
        let state = ScramServerState {
            salted_password: pbkdf2_sha256(b"pencil", &salt, 4096),
            combined_nonce: nonce.into(),
            auth_message_prefix: format!(
                "n=user,r=rOprNGfwEbeRWgbNEkqO,r={nonce},s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096,"
            ),
            channel_binding: "c=biws,".into(),
        };
        let client_final =
            format!("c=biws,r={nonce},p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=");
        assert_eq!(
            state.handle_final(client_final.as_bytes()).unwrap(),
            "v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4="
        );
        assert!(
            state
                .handle_final(client_final.replace("dHzb", "dHzc").as_bytes())
                .is_err()
        );
    }

    #[test]
    fn client_first_messages() {
        for (message, header, nonce) in [
            ("n,,n=user,r=abc", "n,,", "abc"),
            ("y,,n=,r=a=b/+", "y,,", "a=b/+"),
            ("n,,n=\u{e9},r=abc,x=1,x=2", "n,,", "abc"),
        ] {
            let parsed = ClientFirst {
                gs2_header: header,
                bare: &message[3..],
                nonce,
            };
            assert_eq!(ClientFirst::parse(message.as_bytes()), Ok(parsed));
        }
        for message in [
            &b""[..],
            b"n,",
            b"n,,",
            b"n,,n=",
            b"n,,n=,r=",
            b"n,,n=,r=a,r=b",
            b"n,,n=,r=a,r=a",
            b"n,,n=,r=a,r=",
            b"n,,n=,r=a b",
            b"n,,n=,r=a\0",
            b"n,,n=,r=a\x7f",
            b"n,,n=,r=\xc3\xa9",
            b"n,,n=\xff,r=a",
            b"n=,r=a",
            b"x,,n=,r=a",
            b"n,a=admin,,n=,r=a",
            b"p=tls-unique,,n=,r=a",
        ] {
            let parsed = ClientFirst::parse(message);
            assert!(parsed.is_err(), "{message:?}: {parsed:?}");
        }
    }

    /// Keys longer than a SHA-256 block are hashed first.
    #[test]
    fn pbkdf2_accepts_any_password_length() {
        // hashlib.pbkdf2_hmac("sha256", password, b"salt", 1000)
        for (password, expected) in [
            (
                &b""[..],
                "94fb56af3ea22e5d3ed1b054085b136ca301b75d8b406c802c489479f27387c6",
            ),
            (
                &[b'x'; 64],
                "94efbf499329c0aaa1d5374b3d29083d0f6e423b6ee14c8f29f79342949a3d2f",
            ),
            (
                &[b'x'; 65],
                "7a376e3c42d7a023046642e9868ba805fe08a73c53e2c489a4a06279d921a43e",
            ),
        ] {
            let hex: String = pbkdf2_sha256(password, b"salt", 1000)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            assert_eq!(hex, expected);
        }
    }
}
