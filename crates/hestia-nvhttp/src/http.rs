//! Minimal blocking HTTP/1.1 client.
//!
//! GameStream requests default to one HTTP/1.1 request per connection.
//! Selected paired API reads can keep a connection in use for later reads.
//! This uses std::net and rustls without HTTP/2 or redirect support.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::mpsc;
use std::time::Duration;

/// Upper bound for a response body. Box art is the largest thing we fetch.
pub const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
const MAX_HEADER_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct Request<'a> {
    pub method: &'a str,
    /// Path including the query string, e.g. `/serverinfo?uniqueid=...`.
    pub target: &'a str,
    pub body: Option<Body<'a>>,
}

#[derive(Debug, Clone, Copy)]
pub struct Body<'a> {
    pub content_type: &'a str,
    pub data: &'a [u8],
}

impl<'a> Request<'a> {
    pub fn get(target: &'a str) -> Self {
        Self {
            method: "GET",
            target,
            body: None,
        }
    }

    pub fn post_json(target: &'a str, json: &'a [u8]) -> Self {
        Self {
            method: "POST",
            target,
            body: Some(Body {
                content_type: "application/json",
                data: json,
            }),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// Formats `host:port` for the Host header and for display, bracketing IPv6.
pub fn authority(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

static ROUTE_HOOK: std::sync::OnceLock<fn(&SocketAddr)> = std::sync::OnceLock::new();

/// Registers a function called with every address before connecting to it.
/// The Android app uses it to send LAN traffic over the Wi-Fi network when
/// mobile data is the default network.
pub fn set_route_hook(hook: fn(&SocketAddr)) {
    let _ = ROUTE_HOOK.set(hook);
}

/// An application route hook may choose a different network on the next dial.
pub(crate) fn has_route_hook() -> bool {
    ROUTE_HOOK.get().is_some()
}

/// Runs the route hook for `addr` (for traffic that doesn't go through
/// [`connect`], such as Wake-on-LAN broadcasts).
pub fn route(addr: &SocketAddr) {
    if let Some(hook) = ROUTE_HOOK.get() {
        hook(addr);
    }
}

/// How long a connection attempt runs alone before the next address gets
/// one too (RFC 8305's recommended "Connection Attempt Delay").
pub const ATTEMPT_DELAY: Duration = Duration::from_millis(250);

/// Opens a TCP connection to `host` (an IP or a name). With several resolved
/// addresses this is Happy Eyeballs (RFC 8305): IPv6 first, families
/// alternating, a new attempt every [`ATTEMPT_DELAY`] (or as soon as one
/// fails), and the first connection wins. A dead IPv6 path then costs a
/// quarter of a second instead of a full timeout. Errors name the address.
pub fn connect(host: &str, port: u16, timeout: Duration) -> io::Result<TcpStream> {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let addrs = connection_order((host, port).to_socket_addrs()?.collect());
    match addrs.len() {
        0 => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{host} did not resolve"),
        )),
        1 => connect_one(addrs[0], timeout),
        _ => race(addrs, timeout),
    }
}

/// The order to try addresses in: IPv6 before IPv4, unique-local IPv6 first,
/// then the families alternate (RFC 8305 §4). The resolver's own order
/// (RFC 6724) would put unique-local IPv6 below every IPv4 address.
pub fn connection_order(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let mut v6 = Vec::new();
    let mut v4 = Vec::new();
    for addr in addrs {
        let list = if addr.is_ipv6() { &mut v6 } else { &mut v4 };
        if !list.contains(&addr) {
            list.push(addr);
        }
    }
    // Stable: unique-local first, the resolver's order otherwise.
    v6.sort_by_key(|a| !matches!(a.ip(), IpAddr::V6(ip) if (ip.segments()[0] & 0xfe00) == 0xfc00));
    let mut out = Vec::with_capacity(v6.len() + v4.len());
    let (mut v6, mut v4) = (v6.into_iter(), v4.into_iter());
    loop {
        match (v6.next(), v4.next()) {
            (None, None) => break,
            (a, b) => out.extend(a.into_iter().chain(b)),
        }
    }
    out
}

fn connect_one(addr: SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
    route(&addr);
    match TcpStream::connect_timeout(&addr, timeout) {
        Ok(stream) => {
            stream.set_nodelay(true).ok();
            Ok(stream)
        }
        Err(e) => Err(io::Error::new(e.kind(), format!("{addr}: {e}"))),
    }
}

/// Staggered attempts, first connection wins. Attempts still running when one
/// wins finish on their own and their connections are dropped.
///
/// On Android the route hook binds the whole process to a network right
/// before each attempt; staggering them lets each one create its socket
/// before the next can rebind.
fn race(addrs: Vec<SocketAddr>, timeout: Duration) -> io::Result<TcpStream> {
    let (tx, rx) = mpsc::channel();
    let mut tx = Some(tx);
    let mut queue = addrs.into_iter();
    let mut running = 0usize;
    let mut last_err = None;
    loop {
        // Start the next attempt, if any is left.
        if let Some(sender) = &tx {
            match queue.next() {
                Some(addr) => {
                    let sender = sender.clone();
                    let spawned = std::thread::Builder::new()
                        .name("hestia-connect".into())
                        .spawn(move || {
                            // The receiver is gone once another attempt won.
                            let _ = sender.send(connect_one(addr, timeout));
                        });
                    match spawned {
                        Ok(_) => running += 1,
                        Err(e) => last_err = Some(e),
                    }
                }
                // Nothing left to start: once every attempt has reported,
                // the channel closes and the loop ends.
                None => tx = None,
            }
        }
        if running == 0 && tx.is_none() {
            break;
        }
        let result = if tx.is_some() {
            match rx.recv_timeout(ATTEMPT_DELAY) {
                Ok(result) => result,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(result) => result,
                Err(_) => break,
            }
        };
        running -= 1;
        match result {
            Ok(stream) => return Ok(stream),
            // A failed attempt starts the next one right away.
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "no address to connect to")))
}

/// Writes the request and reads the full response from `stream`.
pub fn exchange<S: Read + Write>(stream: &mut S, host_header: &str, request: &Request<'_>) -> io::Result<Response> {
    write_request(stream, host_header, request, "close")
        .and_then(|()| read_response(&mut BufReader::new(stream), request.method.eq_ignore_ascii_case("HEAD")))
        .map_err(name_timeout)
}

/// Linux says "Resource temporarily unavailable" when a socket's time limit
/// is over.
pub fn name_timeout(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::WouldBlock {
        io::Error::new(io::ErrorKind::TimedOut, "timed out waiting for an answer")
    } else {
        error
    }
}

/// The same reader is kept for the lifetime of a reusable connection.
pub(crate) fn exchange_keep_alive<S: Read + Write>(
    reader: &mut BufReader<S>,
    host_header: &str,
    request: &Request<'_>,
) -> io::Result<(Response, bool)> {
    let (response, framed) = write_request(reader.get_mut(), host_header, request, "keep-alive")
        .and_then(|()| read_framed_response(reader, false))
        .map_err(name_timeout)?;
    // This client never pipelines. Extra bytes do not belong to a known request.
    Ok((response, framed && reader.buffer().is_empty()))
}

fn write_request<S: Write>(
    stream: &mut S,
    host_header: &str,
    request: &Request<'_>,
    connection: &'static str,
) -> io::Result<()> {
    // Hermes keeps connections open for agents that start with "hestia-rs/".
    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: hestia-rs/{}\r\nAccept: */*\r\nConnection: {connection}\r\n",
        request.method,
        request.target,
        host_header,
        env!("CARGO_PKG_VERSION"),
    );
    if let Some(body) = &request.body {
        head.push_str(&format!(
            "Content-Type: {}\r\nContent-Length: {}\r\n",
            body.content_type,
            body.data.len()
        ));
    } else if request.method != "GET" {
        head.push_str("Content-Length: 0\r\n");
    }
    head.push_str("\r\n");

    let mut out = head.into_bytes();
    if let Some(body) = &request.body {
        out.extend_from_slice(body.data);
    }
    stream.write_all(&out)?;
    stream.flush()
}

/// Reads one final response. Keep the same buffered reader for subsequent
/// responses, since it can already hold bytes belonging to the next one.
fn read_response<R: BufRead>(reader: &mut R, head_only: bool) -> io::Result<Response> {
    read_framed_response(reader, head_only).map(|(response, _)| response)
}

/// Reports whether the response is self-delimited and HTTP/1.1 permits reuse.
fn read_framed_response<R: BufRead>(reader: &mut R, head_only: bool) -> io::Result<(Response, bool)> {
    const MAX_INTERIM_RESPONSES: usize = 8;
    for _ in 0..=MAX_INTERIM_RESPONSES {
        let (mut response, http11) = read_head(reader)?;
        let mut reusable = http11
            && !response.headers.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case("connection")
                    && value.split(',').any(|token| token.trim().eq_ignore_ascii_case("close"))
            });
        match response.status {
            101 => return Err(invalid("HTTP protocol switch is unsupported")),
            100..=199 => continue,
            204 | 304 => return Ok((response, reusable)),
            _ if head_only => return Ok((response, reusable)),
            _ => {}
        }

        let mut encodings = response
            .headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("transfer-encoding"));
        let length = content_length(&response)?;
        response.body = if let Some((_, encoding)) = encodings.next() {
            if length.is_some() {
                return Err(invalid("response uses both transfer encoding and content length"));
            }
            if !encoding.eq_ignore_ascii_case("chunked") || encodings.next().is_some() {
                return Err(invalid("unsupported transfer encoding"));
            }
            read_chunked(reader, MAX_BODY_BYTES)?
        } else if let Some(len) = length {
            if len > MAX_BODY_BYTES {
                return Err(invalid("response body too large"));
            }
            let mut body = Vec::new();
            if reader.take(len as u64).read_to_end(&mut body)? != len {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated body"));
            }
            body
        } else {
            reusable = false;
            read_close_delimited(reader)?
        };
        return Ok((response, reusable));
    }
    Err(invalid("too many interim responses"))
}

fn read_head<R: BufRead>(reader: &mut R) -> io::Result<(Response, bool)> {
    // The limit includes the blank line and the CRLF ending the last field.
    let mut reader = reader.take((MAX_HEADER_BYTES + 4) as u64);
    let mut line = Vec::new();
    let status_line = read_crlf_line(&mut reader, &mut line)?;
    let status_line = std::str::from_utf8(status_line).map_err(|_| invalid("non UTF-8 status line"))?;
    let mut parts = status_line.splitn(3, ' ');
    let http11 = match parts.next() {
        Some("HTTP/1.1") => true,
        Some("HTTP/1.0") => false,
        _ => return Err(invalid("not an HTTP/1 response")),
    };
    let status = parts
        .next()
        .filter(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|s| (100..=599).contains(s))
        .ok_or_else(|| invalid("bad status line"))?;

    let mut headers = Vec::new();
    loop {
        if reader.limit() == 0 {
            return Err(invalid("response headers too large"));
        }
        let field = read_crlf_line(&mut reader, &mut line)?;
        if field.is_empty() {
            break;
        }
        let field = std::str::from_utf8(field).map_err(|_| invalid("non UTF-8 headers"))?;
        let (name, value) = field.split_once(':').ok_or_else(|| invalid("bad response header"))?;
        if name.is_empty() || name.bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control()) {
            return Err(invalid("bad response header name"));
        }
        headers.push((name.to_owned(), value.trim().to_owned()));
    }
    Ok((
        Response {
            status,
            headers,
            body: Vec::new(),
        },
        http11,
    ))
}

fn content_length(response: &Response) -> io::Result<Option<usize>> {
    let mut length = None;
    for (name, value) in &response.headers {
        if !name.eq_ignore_ascii_case("content-length") {
            continue;
        }
        for value in value.split(',').map(str::trim) {
            let value = value
                .parse::<usize>()
                .ok()
                .filter(|_| value.bytes().all(|b| b.is_ascii_digit()))
                .ok_or_else(|| invalid("bad content length"))?;
            if length.is_some_and(|prior| value != prior) {
                return Err(invalid("conflicting content lengths"));
            }
            length = Some(value);
        }
    }
    Ok(length)
}

fn read_close_delimited<R: Read>(reader: &mut R) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        let n = read_tolerant(reader, &mut chunk)?;
        if n == 0 {
            return Ok(body);
        }
        if n > MAX_BODY_BYTES - body.len() {
            return Err(invalid("response body too large"));
        }
        body.extend_from_slice(&chunk[..n]);
    }
}

/// Reads a close-delimited body from peers that skip TLS shutdown.
fn read_tolerant<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match reader.read(buf) {
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset) => {
                return Ok(0);
            }
            Err(e) => return Err(e),
        }
    }
}

/// Decodes a chunked response while bounding the bytes consumed, including framing.
fn read_chunked<R: BufRead>(reader: &mut R, limit: usize) -> io::Result<Vec<u8>> {
    let mut reader = reader.take(limit as u64);
    let mut body = Vec::new();
    let mut line = Vec::new();
    loop {
        let header = read_crlf_line(&mut reader.by_ref().take(MAX_HEADER_BYTES as u64), &mut line)?;
        let header = std::str::from_utf8(header).map_err(|_| invalid("bad chunk header"))?;
        let size_text = header.split(';').next().unwrap_or_default().trim();
        let size = u64::from_str_radix(size_text, 16)
            .ok()
            .filter(|_| size_text.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| invalid("bad chunk size"))?;
        if size == 0 {
            // The final empty line ends the response, even without any trailers.
            let mut trailers = reader.by_ref().take(MAX_HEADER_BYTES as u64);
            loop {
                let trailer = read_crlf_line(&mut trailers, &mut line)?;
                if trailer.is_empty() {
                    return Ok(body);
                }
                if !trailer.contains(&b':') {
                    return Err(invalid("bad chunk trailer"));
                }
            }
        }
        if size > reader.limit().saturating_sub(2) {
            return Err(invalid("response body too large"));
        }
        if io::copy(&mut reader.by_ref().take(size), &mut body)? != size {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated chunked body"));
        }
        let mut terminator = [0; 2];
        reader.read_exact(&mut terminator)?;
        if &terminator != b"\r\n" {
            return Err(invalid("bad chunk terminator"));
        }
    }
}

fn read_crlf_line<'a>(reader: &mut impl BufRead, line: &'a mut Vec<u8>) -> io::Result<&'a [u8]> {
    line.clear();
    if reader.read_until(b'\n', line)? == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "connection closed inside HTTP response",
        ));
    }
    line.strip_suffix(b"\r\n")
        .ok_or_else(|| invalid("incomplete or oversized HTTP response line"))
}

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        input: io::Cursor<Vec<u8>>,
        written: Vec<u8>,
    }

    impl Read for Fake {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            // Hand data out in small pieces to exercise the buffering.
            let max = buf.len().min(7);
            self.input.read(&mut buf[..max])
        }
    }

    impl Write for Fake {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn fake(response: &str) -> Fake {
        Fake {
            input: io::Cursor::new(response.as_bytes().to_vec()),
            written: Vec::new(),
        }
    }

    #[test]
    fn only_self_delimited_http11_replies_can_be_reused() {
        for (raw, expected) in [
            ("HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nx", true),
            (
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nx\r\n0\r\n\r\n",
                true,
            ),
            ("HTTP/1.0 200 OK\r\nContent-Length: 1\r\n\r\nx", false),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: Keep-Alive, CLOSE\r\n\r\nx",
                false,
            ),
            ("HTTP/1.1 200 OK\r\n\r\nx", false),
            ("HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nxextra", false),
        ] {
            let mut stream = BufReader::new(fake(raw));
            let (response, keep) = exchange_keep_alive(&mut stream, "host", &Request::get("/probe")).unwrap();
            assert_eq!(response.body, b"x");
            assert_eq!(keep, expected, "{raw:?}");
        }
    }

    #[test]
    fn content_length() {
        let mut s = fake("HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Type: text/xml\r\n\r\nhelloEXTRA");
        let r = exchange(&mut s, "h:1", &Request::get("/serverinfo?x=1")).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"hello");
        assert_eq!(r.header("content-type"), Some("text/xml"));
        let sent = String::from_utf8(s.written).unwrap();
        assert!(sent.starts_with("GET /serverinfo?x=1 HTTP/1.1\r\nHost: h:1\r\n"));
        assert!(sent.ends_with("\r\n\r\n"));
    }

    #[test]
    fn chunked_and_eof() {
        let mut s = fake("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=y\r\nde\r\n0\r\n\r\n");
        assert_eq!(
            read_response(&mut BufReader::new(&mut s), false).unwrap().body,
            b"abcde"
        );
        let mut s = fake("HTTP/1.0 404 Not Found\r\n\r\nnope");
        let r = read_response(&mut s.input, false).unwrap();
        assert_eq!(r.status, 404);
        assert_eq!(r.text(), "nope");
    }

    #[test]
    fn framed_responses_leave_the_next_message_in_the_buffer() {
        for first in [
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5;example=yes\r\nhello\r\n0\r\nX-Result: ok\r\n\r\n",
        ] {
            let input = format!("{first}HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nworld");
            for capacity in [3, 8, 8192] {
                let mut reader = BufReader::with_capacity(capacity, input.as_bytes());
                assert_eq!(read_response(&mut reader, false).unwrap().body, b"hello");
                assert_eq!(read_response(&mut reader, false).unwrap().body, b"world");
                assert!(reader.fill_buf().unwrap().is_empty());
            }
        }
    }

    #[test]
    fn interim_and_bodyless_responses_end_at_the_header() {
        let input = concat!(
            "HTTP/1.1 100 Continue\r\n\r\n",
            "HTTP/1.1 103 Early Hints\r\nLink: </example>\r\n\r\n",
            "HTTP/1.1 204 No Content\r\n\r\n",
            "HTTP/1.1 304 Not Modified\r\nContent-Length: 5\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nworld",
        );
        let mut reader = BufReader::new(input.as_bytes());
        for (expected, head_only) in [(204, false), (304, false), (200, true)] {
            let response = read_response(&mut reader, head_only).unwrap();
            assert_eq!(response.status, expected);
            assert!(response.body.is_empty());
        }
        assert_eq!(read_response(&mut reader, false).unwrap().body, b"world");

        let mut head = fake("HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n");
        let request = Request {
            method: "HEAD",
            target: "/",
            body: None,
        };
        assert!(exchange(&mut head, "h:1", &request).unwrap().body.is_empty());
    }

    #[test]
    fn response_framing_requires_consistent_lengths() {
        let duplicate = b"HTTP/1.1 200 OK\r\nContent-Length: 1, 1\r\ncontent-length: 1\r\n\r\nx";
        assert_eq!(read_response(&mut &duplicate[..], false).unwrap().body, b"x");
        for fields in [
            "Content-Length: 1\r\nContent-Length: 2",
            "Content-Length: missing",
            "Transfer-Encoding: gzip",
            "Transfer-Encoding: chunked\r\nContent-Length: 1",
        ] {
            let response = format!("HTTP/1.1 200 OK\r\n{fields}\r\n\r\nx");
            assert_eq!(
                read_response(&mut response.as_bytes(), false).unwrap_err().kind(),
                io::ErrorKind::InvalidData,
            );
        }
    }

    #[test]
    fn chunked_responses_require_complete_bounded_trailers() {
        let mut incomplete = &b"1\r\nx\r\n0\r\nX-Result: ok\r\n"[..];
        assert!(read_chunked(&mut incomplete, MAX_BODY_BYTES).is_err());

        let long = format!("1\r\nx\r\n0\r\nX-Result: {}\r\n\r\n", "a".repeat(MAX_HEADER_BYTES));
        assert!(read_chunked(&mut long.as_bytes(), MAX_BODY_BYTES).is_err());
    }

    #[test]
    fn chunked_body_obeys_wire_budget() {
        let bytes = &b"3\r\nabc\r\n0\r\n\r\n"[..];
        let mut reader = bytes;
        assert_eq!(read_chunked(&mut reader, bytes.len()).unwrap(), b"abc");
        let mut reader = bytes;
        assert_eq!(
            read_chunked(&mut reader, 7).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let mut reader = bytes;
        assert!(read_chunked(&mut reader, bytes.len() - 1).is_err());
    }

    #[test]
    fn a_missing_tls_close_notify_does_not_lose_the_body() {
        struct UncleanShutdown<'a>(&'a [u8]);

        impl Read for UncleanShutdown<'_> {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                if self.0.is_empty() {
                    Err(io::Error::new(io::ErrorKind::UnexpectedEof, "unclean shutdown"))
                } else {
                    self.0.read(out)
                }
            }
        }

        for wire in [
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
            "HTTP/1.0 200 OK\r\n\r\nhello",
        ] {
            let mut reader = BufReader::with_capacity(64, UncleanShutdown(wire.as_bytes()));
            assert_eq!(read_response(&mut reader, false).unwrap().body, b"hello");
        }
    }

    #[test]
    fn response_header_limit_includes_delimiter_at_the_boundary() {
        let prefix = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nX-Label: ";
        let padding = "a".repeat(MAX_HEADER_BYTES - prefix.len());
        let valid = format!("{prefix}{padding}\r\n\r\n");
        assert_eq!(read_response(&mut valid.as_bytes(), false).unwrap().status, 200);
        let oversized = format!("{prefix}{padding}a\r\n\r\n");
        assert_eq!(
            read_response(&mut oversized.as_bytes(), false).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn post_body() {
        let mut s = fake("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
        exchange(&mut s, "h:1", &Request::post_json("/api", b"{\"a\":1}")).unwrap();
        let sent = String::from_utf8(s.written).unwrap();
        assert!(sent.contains("Content-Length: 7\r\n"));
        assert!(sent.ends_with("\r\n\r\n{\"a\":1}"));
    }

    #[test]
    fn truncated() {
        let mut s = fake("HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\nshort");
        assert!(read_response(&mut s.input, false).is_err());
        assert_eq!(authority("::1", 5), "[::1]:5");
        assert_eq!(authority("10.0.0.2", 5), "10.0.0.2:5");
    }

    fn sa(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn ipv6_first_then_alternating() {
        let resolved = vec![
            sa("192.168.1.20:47989"),
            sa("[2001:db8::20]:47989"),
            sa("10.0.0.20:47989"),
            sa("[fd00::20]:47989"),
            sa("[2001:db8::20]:47989"),
            sa("[2001:db8::21]:47989"),
        ];
        assert_eq!(
            connection_order(resolved),
            [
                sa("[fd00::20]:47989"),
                sa("192.168.1.20:47989"),
                sa("[2001:db8::20]:47989"),
                sa("10.0.0.20:47989"),
                sa("[2001:db8::21]:47989"),
            ]
        );
        let v4_only = vec![sa("10.0.0.1:1"), sa("10.0.0.2:1")];
        assert_eq!(connection_order(v4_only.clone()), v4_only);
    }

    /// A port nothing listens on (bound, then released).
    fn closed_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    #[test]
    fn a_failed_attempt_hands_over_at_once() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let open = listener.local_addr().unwrap();
        let refused = SocketAddr::new(open.ip(), closed_port());
        let started = std::time::Instant::now();
        let stream = race(vec![refused, open], Duration::from_secs(5)).unwrap();
        assert_eq!(stream.peer_addr().unwrap(), open);
        assert!(started.elapsed() < ATTEMPT_DELAY, "{:?}", started.elapsed());
    }

    #[test]
    fn a_silent_address_costs_one_attempt_delay() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let open = listener.local_addr().unwrap();
        // TEST-NET-1 (RFC 5737): routed nowhere, so the attempt usually hangs.
        let silent = sa("192.0.2.1:9");
        let started = std::time::Instant::now();
        let stream = race(vec![silent, open], Duration::from_secs(10)).unwrap();
        assert_eq!(stream.peer_addr().unwrap(), open);
        assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
    }

    #[test]
    fn every_attempt_failing_reports_one() {
        let a = SocketAddr::new(IpAddr::from([127, 0, 0, 1]), closed_port());
        let b = SocketAddr::new(IpAddr::from([127, 0, 0, 1]), closed_port());
        let err = race(vec![a, b], Duration::from_secs(5)).unwrap_err();
        assert!(err.to_string().starts_with("127.0.0.1:"), "{err}");
    }

    #[test]
    fn connects_by_name() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // `localhost` may also resolve to ::1, where nothing listens.
        let stream = connect("localhost", port, Duration::from_secs(5)).unwrap();
        assert_eq!(stream.peer_addr().unwrap().port(), port);
        assert!(connect("[127.0.0.1]", port, Duration::from_secs(5)).is_ok());
    }
}
