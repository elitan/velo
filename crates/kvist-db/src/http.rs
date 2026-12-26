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
    let answer = if req.tls {
        exchange(tls(stream, req.authority)?, head.as_bytes(), req)
    } else {
        exchange(stream, head.as_bytes(), req)
    };
    answer.map_err(|e| match is_timeout(&e) {
        // The system calls it "resource temporarily unavailable".
        true => Error::new(
            ErrorKind::TimedOut,
            format!("no answer within {:?}", req.timeout),
        ),
        false => e,
    })
}

fn is_timeout(e: &Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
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
    let sent = stream
        .write_all(head)
        .and_then(|()| stream.write_all(req.body))
        .and_then(|()| stream.flush());
    match sent {
        Ok(()) => read_response(stream, req.method, req.max_response),
        Err(e) if is_timeout(&e) => Err(e),
        // A server that refuses a request may answer and hang up before it has read all of it. This
        // has no effect with TLS, where a connection does not read after a failed write.
        Err(e) => match read_response(stream, req.method, req.max_response) {
            Ok((status, body)) if status >= 400 => Ok((status, body)),
            _ => Err(e),
        },
    }
}

fn invalid(what: &str) -> Error {
    Error::new(
        ErrorKind::InvalidData,
        format!("invalid HTTP response: {what}"),
    )
}

fn read_line(reader: &mut impl BufRead) -> Result<String> {
    let mut line = Vec::new();
    reader.take(MAX_LINE).read_until(b'\n', &mut line)?;
    // Headers can have any encoding.
    let mut line = String::from_utf8_lossy(&line).into_owned();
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
        return match read_body(&mut reader, &mut body, chunked, length, max) {
            // The request failed, whatever happened to the explanation.
            Err(_) if status >= 400 => Ok((status, body)),
            read => read.map(|()| (status, body)),
        };
    }
}

fn read_body(
    reader: &mut impl BufRead,
    body: &mut Vec<u8>,
    chunked: bool,
    length: Option<u64>,
    max: u64,
) -> Result<()> {
    if chunked {
        return read_chunks(reader, body, max);
    }
    if let Some(length) = length {
        if length > max {
            return Err(invalid("body too large"));
        }
        reader.take(length).read_to_end(body)?;
        if body.len() as u64 != length {
            return Err(Error::new(ErrorKind::UnexpectedEof, "body cut off"));
        }
        return Ok(());
    }
    reader.take(max + 1).read_to_end(body)?;
    if body.len() as u64 > max {
        return Err(invalid("body too large"));
    }
    Ok(())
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

    fn ask(addr: std::net::SocketAddr, body: &[u8]) -> Result<(u16, Vec<u8>)> {
        send(&Request {
            authority: &addr.to_string(),
            tls: false,
            method: "POST",
            target: "/",
            headers: &[],
            body,
            timeout: Duration::from_millis(300),
            max_response: 1000,
        })
    }

    #[test]
    fn a_silent_server_is_a_timeout() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let e = ask(listener.local_addr().unwrap(), b"").unwrap_err();
        assert_eq!(e.kind(), ErrorKind::TimedOut);
        assert_eq!(e.to_string(), "no answer within 300ms");
    }

    #[test]
    fn an_early_refusal_is_not_lost() {
        /// Takes the start of a request, and has the answer ready when the rest does not fit.
        struct Refusing(std::io::Cursor<&'static [u8]>, usize);
        impl Read for Refusing {
            fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
                self.0.read(buf)
            }
        }
        impl Write for Refusing {
            fn write(&mut self, buf: &[u8]) -> Result<usize> {
                if self.1 == 0 {
                    return Err(ErrorKind::BrokenPipe.into());
                }
                let n = buf.len().min(self.1);
                self.1 -= n;
                Ok(n)
            }
            fn flush(&mut self) -> Result<()> {
                Ok(())
            }
        }
        let refused = |answer: &'static str| {
            let req = Request {
                authority: "h:1",
                tls: false,
                method: "POST",
                target: "/",
                headers: &[],
                body: &[b'x'; 1000],
                timeout: Duration::from_secs(1),
                max_response: 1000,
            };
            exchange(
                Refusing(std::io::Cursor::new(answer.as_bytes()), 100),
                b"head",
                &req,
            )
        };
        let (status, body) = refused("HTTP/1.1 413 X\r\nContent-Length: 3\r\n\r\nbig").unwrap();
        assert_eq!((status, body.as_slice()), (413, &b"big"[..]));
        // Without all of the request, this can not be the answer to it.
        for answer in ["", "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok"] {
            assert_eq!(refused(answer).unwrap_err().kind(), ErrorKind::BrokenPipe);
        }
    }
}
