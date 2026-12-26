//! Zero-dependency TLS `ClientHello` Server Name Indication (SNI) extractor.
//!
//! Enables single-port PostgreSQL routing by hostname (`pr-42.db.yourdomain.com:5432`)
//! without forcing TLS termination inside the router when tunneling to upstream TLS Postgres,
//! or for extracting branch names before completing a TLS handshake.

/// Inspect raw bytes of a TLS `ClientHello` record and extract the SNI `host_name` (RFC 6066),
/// if present. Returns `None` if the slice is not a valid `ClientHello` or has no SNI extension.
pub fn extract_tls_sni(record: &[u8]) -> Option<String> {
    // TLS record header: type (1) = 0x16 (Handshake), version (2), length (2)
    if record.len() < 5 || record[0] != 0x16 {
        return None;
    }
    let record_len = u16::from_be_bytes([record[3], record[4]]) as usize;
    let payload = record.get(5..5 + record_len)?;

    // Handshake header: type (1) = 0x01 (ClientHello), length (3)
    if payload.len() < 4 || payload[0] != 0x01 {
        return None;
    }
    let mut pos: usize = 4;

    // ClientVersion (2) + Random (32)
    pos = pos.checked_add(34)?;
    // SessionID: 1-byte length + bytes
    let sid_len = *payload.get(pos)? as usize;
    pos = pos.checked_add(1 + sid_len)?;
    // CipherSuites: 2-byte length + bytes
    let cs_len = u16::from_be_bytes([*payload.get(pos)?, *payload.get(pos + 1)?]) as usize;
    pos = pos.checked_add(2 + cs_len)?;
    // CompressionMethods: 1-byte length + bytes
    let cm_len = *payload.get(pos)? as usize;
    pos = pos.checked_add(1 + cm_len)?;

    // Extensions: 2-byte total length
    if pos + 2 > payload.len() {
        return None;
    }
    let ext_total = u16::from_be_bytes([payload[pos], payload[pos + 1]]) as usize;
    pos += 2;
    let ext_end = pos.checked_add(ext_total)?.min(payload.len());

    while pos + 4 <= ext_end {
        let ext_type = u16::from_be_bytes([payload[pos], payload[pos + 1]]);
        let ext_len = u16::from_be_bytes([payload[pos + 2], payload[pos + 3]]) as usize;
        pos += 4;
        if pos + ext_len > ext_end {
            return None;
        }
        // 0x0000 = server_name extension
        if ext_type == 0x0000 && ext_len >= 5 {
            let ext = &payload[pos..pos + ext_len];
            let list_len = u16::from_be_bytes([ext[0], ext[1]]) as usize;
            let mut epos = 2;
            let list_end = (2 + list_len).min(ext.len());
            while epos + 3 <= list_end {
                let name_type = ext[epos];
                let name_len = u16::from_be_bytes([ext[epos + 1], ext[epos + 2]]) as usize;
                epos += 3;
                if epos + name_len > list_end {
                    break;
                }
                // 0x00 = host_name
                if name_type == 0x00 {
                    return std::str::from_utf8(&ext[epos..epos + name_len])
                        .ok()
                        .map(|s| s.to_ascii_lowercase());
                }
                epos += name_len;
            }
        }
        pos += ext_len;
    }

    None
}

/// Convert an SNI hostname (`pr-42.acme.db.kvist.local` or `pr-42.db.kvist.local`)
/// into a Kvist route key given an optional base domain (`db.kvist.local`).
pub fn route_key_from_sni(hostname: &str, base_domain: Option<&str>) -> Option<String> {
    let host = hostname.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    // Without a configured base domain, an arbitrary TLS hostname (e.g. `db.example.com`)
    // must not be misinterpreted as a branch route key.
    let trimmed = base_domain?
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    let suffix = format!(".{trimmed}");
    let prefix = host.strip_suffix(&suffix)?;
    if prefix.is_empty() {
        return None;
    }
    // `branch.project` -> `project/branch` if 2 labels, otherwise `branch`
    let labels: Vec<&str> = prefix.split('.').collect();
    match labels.as_slice() {
        [branch] => Some((*branch).to_string()),
        [branch, project] => Some(format!("{project}/{branch}")),
        _ => Some(labels[0].to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_client_hello(sni: &str) -> Vec<u8> {
        let sni_bytes = sni.as_bytes();
        // server_name extension payload
        let mut sni_ext = Vec::new();
        let entry_len = 1 + 2 + sni_bytes.len();
        sni_ext.extend_from_slice(&(entry_len as u16).to_be_bytes());
        sni_ext.push(0x00); // host_name
        sni_ext.extend_from_slice(&(sni_bytes.len() as u16).to_be_bytes());
        sni_ext.extend_from_slice(sni_bytes);

        let mut exts = Vec::new();
        exts.extend_from_slice(&0x0000u16.to_be_bytes());
        exts.extend_from_slice(&(sni_ext.len() as u16).to_be_bytes());
        exts.extend_from_slice(&sni_ext);

        let mut hello = Vec::new();
        hello.extend_from_slice(&[0x03, 0x03]); // TLS 1.2
        hello.extend_from_slice(&[0u8; 32]); // Random
        hello.push(0); // SessionID len
        hello.extend_from_slice(&2u16.to_be_bytes());
        hello.extend_from_slice(&[0x13, 0x01]); // TLS_AES_128_GCM_SHA256
        hello.push(1);
        hello.push(0); // Null compression
        hello.extend_from_slice(&(exts.len() as u16).to_be_bytes());
        hello.extend_from_slice(&exts);

        let mut hs = Vec::new();
        hs.push(0x01); // ClientHello
        let hl = hello.len();
        hs.extend_from_slice(&[(hl >> 16) as u8, (hl >> 8) as u8, hl as u8]);
        hs.extend_from_slice(&hello);

        let mut record = Vec::new();
        record.push(0x16); // Handshake
        record.extend_from_slice(&[0x03, 0x01]);
        record.extend_from_slice(&(hs.len() as u16).to_be_bytes());
        record.extend_from_slice(&hs);
        record
    }

    #[test]
    fn parses_sni_from_tls_client_hello() {
        let hello = build_client_hello("pr-42.acme.db.kvist.local");
        assert_eq!(
            extract_tls_sni(&hello).as_deref(),
            Some("pr-42.acme.db.kvist.local")
        );
        assert_eq!(
            route_key_from_sni("pr-42.acme.db.kvist.local", Some("db.kvist.local")).as_deref(),
            Some("acme/pr-42")
        );
        assert_eq!(
            route_key_from_sni("feat-auth.db.kvist.local", Some("db.kvist.local")).as_deref(),
            Some("feat-auth")
        );
        assert_eq!(route_key_from_sni("db.example.com", None), None);
        assert_eq!(route_key_from_sni("db.example.com", Some("")), None);
    }
}
