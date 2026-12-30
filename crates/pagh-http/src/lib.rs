//! Bounded HTTP and authenticated TLS over userspace sockets.
//! Certificate algorithms and anchors are shared with the reference kernel tests.
extern crate alloc;

#[path = "../../../src/net/ca_bundle.rs"]
pub mod ca_bundle;
#[path = "../../../src/net/hostname.rs"]
pub mod hostname;
#[path = "../../../src/net/http.rs"]
mod http;
#[path = "../../../src/net/tls_auth.rs"]
pub mod tls_auth;
#[path = "../../../src/net/tls_chain.rs"]
pub mod tls_chain;
#[path = "../../../src/net/tls_verify.rs"]
pub mod tls_verify;
#[path = "../../../src/net/x509.rs"]
pub mod x509;

mod tls;

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

pub const MAX_BODY: usize = 32 * 1024 * 1024;
const MAX_HEAD: usize = 32 * 1024;

#[derive(Debug)]
pub enum FetchError {
    Status(u16),
    Io(io::Error),
    Protocol(&'static str),
    Tls(embedded_tls::TlsError),
    Entropy(io::Error),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for FetchError {}
impl From<io::Error> for FetchError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub fn get(host: &str, port: u16, path: &str, secure: bool) -> Result<Vec<u8>, FetchError> {
    // Request tokens must never introduce another header or request line.
    if host.is_empty()
        || host.bytes().any(|b| b <= 32 || b >= 127 || b == b'/')
        || !path.starts_with('/')
        || path.bytes().any(|b| b <= 32 || b == 127)
    {
        return Err(FetchError::Protocol("invalid HTTP target"));
    }
    let mut last = io::Error::new(io::ErrorKind::AddrNotAvailable, "no address");
    let mut connected = None;
    for address in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, Duration::from_secs(10)) {
            Ok(stream) => {
                connected = Some(stream);
                break;
            }
            Err(error) => last = error,
        }
    }
    let stream = connected.ok_or(FetchError::Io(last))?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    stream.set_write_timeout(Some(Duration::from_secs(15)))?;
    let authority = if port == if secure { 443 } else { 80 } {
        host.to_owned()
    } else {
        format!("{host}:{port}")
    };
    let request = http::build_get_request(&authority, path);
    if secure {
        tls::get(stream, host, &request)
    } else {
        let mut stream = stream;
        stream.write_all(&request)?;
        response(|| {
            let mut chunk = [0; 8192];
            let n = loop {
                match stream.read(&mut chunk) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    result => break result?,
                }
            };
            Ok(chunk[..n].to_vec())
        })
    }
}

/// Read exactly the declared HTTP body. Unknown/chunked encodings are refused;
/// repository objects served by this client must have an unambiguous length.
fn response(mut read: impl FnMut() -> Result<Vec<u8>, FetchError>) -> Result<Vec<u8>, FetchError> {
    let mut head = Vec::new();
    let (status, length, offset) = loop {
        let chunk = read()?;
        if chunk.is_empty() {
            return Err(FetchError::Protocol("truncated HTTP header"));
        }
        head.extend_from_slice(&chunk);
        match http::parse_http_head(&head) {
            http::HeadParse::Need if head.len() <= MAX_HEAD => continue,
            http::HeadParse::Done {
                status,
                content_length: Some(length),
                body_off,
            } if body_off <= MAX_HEAD && length <= MAX_BODY as u64 => {
                break (status, length as usize, body_off)
            }
            _ => return Err(FetchError::Protocol("invalid HTTP header or length")),
        }
    };
    let text = std::str::from_utf8(&head[..offset])
        .map_err(|_| FetchError::Protocol("non-ASCII header"))?;
    let mut lengths = 0;
    for line in text.split("\r\n").skip(1).filter(|s| !s.is_empty()) {
        let (name, value) = line
            .split_once(':')
            .ok_or(FetchError::Protocol("malformed header"))?;
        if name.eq_ignore_ascii_case("transfer-encoding")
            || (name.eq_ignore_ascii_case("content-encoding")
                && !value.trim().eq_ignore_ascii_case("identity"))
        {
            return Err(FetchError::Protocol("unsupported body encoding"));
        }
        if name.eq_ignore_ascii_case("content-length") {
            lengths += 1;
            if value.trim().parse::<usize>().ok() != Some(length) {
                return Err(FetchError::Protocol("invalid content length"));
            }
        }
    }
    if lengths != 1 {
        return Err(FetchError::Protocol("ambiguous content length"));
    }
    if status != 200 {
        return Err(FetchError::Status(status));
    }
    let mut body = head.split_off(offset);
    if body.len() > length {
        return Err(FetchError::Protocol("overlong body"));
    }
    while body.len() < length {
        let chunk = read()?;
        if chunk.is_empty() {
            return Err(FetchError::Protocol("truncated body"));
        }
        if chunk.len() > length - body.len() {
            return Err(FetchError::Protocol("overlong body"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(chunks: &[&[u8]]) -> Result<Vec<u8>, FetchError> {
        let mut chunks = chunks.iter();
        response(|| Ok(chunks.next().copied().unwrap_or_default().to_vec()))
    }
    #[test]
    fn split_response_and_truncation() {
        assert_eq!(
            parse(&[b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhe", b"llo"]).unwrap(),
            b"hello"
        );
        assert!(parse(&[b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhi"]).is_err());
    }
    #[test]
    fn ambiguous_framing_is_rejected() {
        for header in [
            "Content-Length: 0\r\nContent-Length: 0",
            "Content-Length: 0\r\nTransfer-Encoding: chunked",
        ] {
            assert!(parse(&[format!("HTTP/1.1 200 OK\r\n{header}\r\n\r\n").as_bytes()]).is_err());
        }
    }
}
