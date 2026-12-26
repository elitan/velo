//! Minimal blocking HTTP/1.1 client: one request per connection, with or without TLS.
//! Used for S3-compatible storage and for the `kvistdb` command's remote mode.

use std::io::{BufRead, BufReader, Error, ErrorKind, Read, Result, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest status line or header line.
const MAX_LINE: u64 = 64 * 1024;

pub(crate) struct Request<'a> {
    /// `host:port`
    pub authority: &'a str,
    pub tls: bool,
    pub method: &'a str,
    /// Path and query.
    pub target: &'a str,
    /// Headers except `Host`, `Content-Length` and `Connection`. Must not contain line breaks.
    pub headers: &'a [(&'a str, &'a str)],
    pub body: &'a [u8],
    /// For each read and write.
    pub timeout: Duration,
    /// Fail when the response body is larger than this.
    pub max_response: u64,
}

pub(crate) fn send(req: &Request<'_>) -> Result<(u16, Vec<u8>)> {
    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        req.method,
        req.target,
        req.authority,
        req.body.len()
    );
    for (name, value) in req.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");

    let stream = connect(req.authority)?;
    stream.set_read_timeout(Some(req.timeout))?;
    stream.set_write_timeout(Some(req.timeout))?;
    if req.tls {
        exchange(tls(stream, req.authority)?, head.as_bytes(), req)
    } else {
        exchange(stream, head.as_bytes(), req)
    }
}

fn connect(authority: &str) -> Result<TcpStream> {
    let mut last = Error::new(ErrorKind::NotFound, "the host has no address");
    let addrs = authority.to_socket_addrs().map_err(|e| match e.kind() {
        ErrorKind::InvalidInput => e,
        // The resolver has no kinds of its own for this.
        _ => Error::new(ErrorKind::HostUnreachable, e),
    })?;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn tls(
    stream: TcpStream,
    authority: &str,
) -> Result<rustls::StreamOwned<rustls::ClientConnection, TcpStream>> {
    let host = authority.rsplit_once(':').map_or(authority, |(h, _)| h);
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|e| Error::new(ErrorKind::InvalidInput, e))?;
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(Error::other)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let conn = rustls::ClientConnection::new(Arc::new(config), name).map_err(Error::other)?;
    Ok(rustls::StreamOwned::new(conn, stream))
}

fn exchange<S: Read + Write>(
    mut stream: S,
    head: &[u8],
    req: &Request<'_>,
) -> Result<(u16, Vec<u8>)> {
    stream.write_all(head)?;
    stream.write_all(req.body)?;
    stream.flush()?;
    read_response(stream, req.method, req.max_response)
}

fn invalid(what: &str) -> Error {
    Error::new(
        ErrorKind::InvalidData,
        format!("invalid HTTP response: {what}"),
    )
}

fn read_line(reader: &mut impl BufRead) -> Result<String> {
    let mut line = String::new();
    reader.take(MAX_LINE).read_line(&mut line)?;
    if !line.ends_with('\n') {
        return Err(if line.is_empty() {
            Error::new(ErrorKind::UnexpectedEof, "the server closed the connection")
        } else {
            invalid("unfinished line")
        });
    }
    line.truncate(line.trim_end().len());
    Ok(line)
}

fn read_response(stream: impl Read, method: &str, max: u64) -> Result<(u16, Vec<u8>)> {
    let mut reader = BufReader::new(stream);
    loop {
        let status_line = read_line(&mut reader)?;
        let status: u16 = status_line
            .strip_prefix("HTTP/1.")
            .and_then(|rest| rest.split_whitespace().nth(1)?.parse().ok())
            .ok_or_else(|| invalid("status line"))?;

        let mut length: Option<u64> = None;
        let mut chunked = false;
        loop {
            let line = read_line(&mut reader)?;
            if line.is_empty() {
                break;
            }
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-length") {
                length = Some(value.parse().map_err(|_| invalid("content-length"))?);
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                chunked = value.to_ascii_lowercase().ends_with("chunked");
            }
        }
        if (100..200).contains(&status) {
            continue;
        }

        let mut body = Vec::new();
        if method == "HEAD" || status == 204 || status == 304 {
            return Ok((status, body));
        }
        if chunked {
            read_chunks(&mut reader, &mut body, max)?;
        } else if let Some(length) = length {
            if length > max {
                return Err(invalid("body too large"));
            }
            reader.by_ref().take(length).read_to_end(&mut body)?;
            if body.len() as u64 != length {
                return Err(Error::new(ErrorKind::UnexpectedEof, "body cut off"));
            }
        } else {
            reader.by_ref().take(max + 1).read_to_end(&mut body)?;
            if body.len() as u64 > max {
                return Err(invalid("body too large"));
            }
        }
        return Ok((status, body));
    }
}

fn read_chunks(reader: &mut impl BufRead, body: &mut Vec<u8>, max: u64) -> Result<()> {
    loop {
        let line = read_line(reader)?;
        let size = line.split(';').next().unwrap_or_default().trim();
        let size = u64::from_str_radix(size, 16).map_err(|_| invalid("chunk size"))?;
        if size == 0 {
            // Trailers.
            while !read_line(reader)?.is_empty() {}
            return Ok(());
        }
        let before = body.len() as u64;
        if size > max.saturating_sub(before) {
            return Err(invalid("body too large"));
        }
        reader.by_ref().take(size).read_to_end(body)?;
        if body.len() as u64 != before + size || !read_line(reader)?.is_empty() {
            return Err(invalid("chunk"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(raw: &str, max: u64) -> Result<(u16, String)> {
        read_response(raw.as_bytes(), "GET", max)
            .map(|(status, body)| (status, String::from_utf8(body).unwrap()))
    }

    #[test]
    fn reads_every_kind_of_body() {
        for (raw, want) in [
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi there",
                (200, "hi"),
            ),
            (
                "HTTP/1.0 404 Not Found\r\n\r\nuntil the end",
                (404, "until the end"),
            ),
            ("HTTP/1.1 204\r\n\r\n", (204, "")),
            (
                "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 201 Created\r\nTransfer-Encoding: chunked\r\n\r\n\
                 3\r\nabc\r\nA;x=y\r\n0123456789\r\n0\r\nTrailer: x\r\n\r\n",
                (201, "abc0123456789"),
            ),
        ] {
            let (status, body) = read(raw, 100).unwrap();
            assert_eq!((status, body.as_str()), want);
        }
    }

    #[test]
    fn refuses_broken_and_oversized_responses() {
        for raw in [
            "",
            "SSH-2.0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhi",
            "HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n01234567890",
            "HTTP/1.1 200 OK\r\n\r\n01234567890",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nab\r\n",
        ] {
            assert!(read(raw, 10).is_err(), "{raw}");
        }
    }
}
