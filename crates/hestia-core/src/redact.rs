//! Masks addresses that identify a user in text meant to be shared: stream
//! reports and app logs.
//!
//! Public and carrier-grade NAT addresses, Tailscale's, and the domain names
//! of known hosts become numbered placeholders such as `[public IPv6 1]`: the
//! same address always gets the same one within a text, so two different ones
//! can still be told apart, and ports stay. Addresses that mean nothing outside
//! the user's network (loopback, link-local, RFC 1918, unique-local) stay as
//! they are.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ops::Range;
use std::sync::Mutex;

/// Domain names the known hosts are reached at, lowercase. Only these are
/// masked: any other dotted word may be a package or a file name.
static HOST_NAMES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Remembers the hosts' addresses that are domain names, for [`redact`].
/// They stay known until the app ends, since logs may still name them.
pub fn note_host_names(addresses: impl IntoIterator<Item = String>) {
    let mut names = HOST_NAMES.lock().unwrap_or_else(|p| p.into_inner());
    for address in addresses {
        let name = address.trim_end_matches('.').to_ascii_lowercase();
        if is_domain(&name) && !names.contains(&name) {
            names.push(name);
        }
    }
}

/// `text` with the addresses described above masked. Masking twice changes
/// nothing more.
pub fn redact(text: &str) -> String {
    mask_addresses(&redact_host_names(text))
}

/// [`redact`] for the domain names only. A host that is removed later is not
/// known any more in the next run, so its name must not be kept with the log.
pub(crate) fn redact_host_names(text: &str) -> String {
    let names = HOST_NAMES.lock().unwrap_or_else(|p| p.into_inner()).clone();
    mask_names(text, &names)
}

/// Whether a lowercase host name leads somewhere outside the local network.
fn is_domain(name: &str) -> bool {
    const LOCAL: [&str; 3] = [".local", ".lan", ".home.arpa"];
    name.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        && name
            .rsplit_once('.')
            .is_some_and(|(_, tld)| tld.bytes().any(|b| b.is_ascii_alphabetic()))
        && !LOCAL.iter().any(|suffix| name.ends_with(suffix))
}

/// Length of the escaped character `bytes` starts with (`\n` in a string printed
/// with its escapes, `%2F` in a URL), or 0. Its letters belong to no word.
fn escape_len(bytes: &[u8]) -> usize {
    match bytes {
        [b'\\', b'n' | b'r' | b't', ..] => 2,
        [b'%', a, b, ..] if a.is_ascii_hexdigit() && b.is_ascii_hexdigit() => 3,
        _ => 0,
    }
}

fn mask_names(text: &str, names: &[String]) -> String {
    if names.is_empty() {
        return text.to_owned();
    }
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let in_word = |b: &u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_');
    let mut found: Vec<(Range<usize>, usize)> = Vec::new();
    for (name, number) in names.iter().zip(1..) {
        for (start, _) in lower.match_indices(name.as_str()) {
            let end = start + name.len();
            let continues = bytes.get(end).is_some_and(|b| {
                in_word(b) || (*b == b'.' && bytes.get(end + 1).is_some_and(|b| b.is_ascii_alphanumeric()))
            });
            let continued = start.checked_sub(1).is_some_and(|i| in_word(&bytes[i]))
                && !(2..=3).any(|n| start >= n && escape_len(&bytes[start - n..]) == n);
            if !continues && !continued {
                found.push((start..end, number));
            }
        }
    }
    // Where one name ends another (pc.example.net, example.net), the longer one.
    found.sort_by_key(|(range, _)| (range.start, std::cmp::Reverse(range.end)));
    let mut masked = Masked::<()>::new(text);
    // By its place in the list: the same one in every line masked by itself.
    for (range, number) in found {
        masked.put(range, "host name", number);
    }
    masked.finish()
}

/// Text being copied with some ranges replaced by numbered placeholders.
struct Masked<'a, K> {
    text: &'a str,
    out: String,
    copied: usize,
    numbers: HashMap<(&'static str, K), usize>,
}

impl<'a, K: std::hash::Hash + Eq> Masked<'a, K> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            out: String::with_capacity(text.len()),
            copied: 0,
            numbers: HashMap::new(),
        }
    }

    /// Numbered in the order of their first use.
    fn replace(&mut self, range: Range<usize>, kind: &'static str, key: K) {
        let next = self.numbers.keys().filter(|(k, _)| *k == kind).count() + 1;
        let number = *self.numbers.entry((kind, key)).or_insert(next);
        self.put(range, kind, number);
    }

    /// Ranges come in order; one that overlaps the last is ignored.
    fn put(&mut self, range: Range<usize>, kind: &'static str, number: usize) {
        if range.start < self.copied {
            return;
        }
        self.out += &self.text[self.copied..range.start];
        self.out += &format!("[{kind} {number}]");
        self.copied = range.end;
    }

    fn finish(mut self) -> String {
        self.out += &self.text[self.copied..];
        self.out
    }
}

/// What kind of private address `ip` is, and the address itself (the IPv4 one
/// inside a mapped or translated IPv6); None when it may be shown.
fn private_kind(ip: IpAddr) -> Option<(&'static str, IpAddr)> {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            let local = v4.is_private() || v4.is_loopback() || v4.is_link_local();
            if local || a == 0 || a >= 224 {
                None
            } else if a == 100 && (b & 0xc0) == 64 {
                Some(("CGNAT or Tailscale IPv4", ip))
            } else {
                Some(("public IPv4", ip))
            }
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            if matches!(
                s[..6],
                [0, 0, 0, 0, 0, 0] | [0, 0, 0, 0, 0, 0xffff] | [0x64, 0xff9b, 0, 0, 0, 0]
            ) {
                let [.., a, b, c, d] = v6.octets();
                private_kind(Ipv4Addr::new(a, b, c, d).into())
            } else if s[..3] == [0xfd7a, 0x115c, 0xa1e0] {
                Some(("Tailscale IPv6", ip))
            } else {
                // Global unicast is 2000::/3; `a::b` in a Rust path is not.
                ((s[0] & 0xe000) == 0x2000).then_some(("public IPv6", ip))
            }
        }
    }
}

fn mask_addresses(text: &str) -> String {
    let bytes = text.as_bytes();
    let in_token = |b: &u8| b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'-' | b'_');
    let mut masked = Masked::new(text);
    let mut at = 0;
    while at < bytes.len() {
        let start = at;
        at += bytes[at..].iter().take_while(|b| in_token(b)).count();
        if at == start {
            at += escape_len(&bytes[at..]).max(1);
            continue;
        }
        let token = &text[start..at];
        if !token.contains([':', '.']) {
            continue;
        }
        for (range, ip) in addresses_in(token) {
            let mut range = start + range.start..start + range.end;
            let Some((kind, key)) = private_kind(ip) else { continue };
            if ip.is_ipv6() {
                range = with_brackets(text, range);
            } else if is_version(text, &range) {
                continue;
            }
            masked.replace(range, kind, key);
        }
    }
    masked.finish()
}

/// The addresses in a run of letters, digits, `:`, `.`, `-` and `_`, such as
/// `203.0.113.7:47989` or `peer:2001:db8::1`.
fn addresses_in(token: &str) -> Vec<(Range<usize>, IpAddr)> {
    // The end of a sentence.
    let token = token.trim_end_matches(['.', '-']);
    let mut parts: Vec<Range<usize>> = Vec::new();
    let mut from = 0;
    for part in token.split(':') {
        parts.push(from..from + part.len());
        from += part.len() + 1;
    }
    let is_hex = |r: &Range<usize>| r.len() <= 4 && token[r.clone()].bytes().all(|b| b.is_ascii_hexdigit());
    let ipv4 = |r: &Range<usize>| token[r.clone()].parse::<Ipv4Addr>().ok();
    let mut found = Vec::new();
    let mut i = 0;
    while i < parts.len() {
        // The longest run that can be one IPv6 address: groups of hex digits,
        // then perhaps an IPv4 address.
        let mut end = i + parts[i..].iter().take_while(|r| is_hex(r)).count();
        if end > i && parts.get(end).is_some_and(|r| ipv4(r).is_some()) {
            end += 1;
        }
        // Whole, or without a final colon or port.
        let ipv6 = [end, end.saturating_sub(1)].into_iter().find_map(|end| {
            let last = parts.get(i..end)?.last()?;
            let rest = parts.get(end).map_or("", |r| &token[r.clone()]);
            let range = parts[i].start..last.end;
            let ip = token[range.clone()].parse::<Ipv6Addr>().ok()?;
            rest.bytes().all(|b| b.is_ascii_digit()).then_some((end, range, ip))
        });
        if let Some((end, range, ip)) = ipv6 {
            found.push((range, ip.into()));
            i = end;
            continue;
        }
        let end = end.max(i + 1);
        found.extend(parts[i..end].iter().filter_map(|r| Some((r.clone(), ipv4(r)?.into()))));
        i = end;
    }
    found
}

/// An IPv6 address with the brackets around it, if any, and the zone in them.
fn with_brackets(text: &str, range: Range<usize>) -> Range<usize> {
    if !text[..range.start].ends_with('[') {
        return range;
    }
    let rest = &text[range.end..];
    let zone = rest.strip_prefix('%').map_or(0, |zone| {
        1 + zone
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'%'))
            .count()
    });
    if rest[zone..].starts_with(']') {
        range.start - 1..range.end + zone + 1
    } else {
        range
    }
}

/// Whether what looks like an IPv4 address is a version with four numbers
/// ("GFE version  3.23.0.74"): it is named so, and has no port.
fn is_version(text: &str, range: &Range<usize>) -> bool {
    let line = text[..range.start].rfind('\n').map_or(0, |i| i + 1);
    let label = text[line..range.start]
        .trim_end_matches(|c: char| !c.is_alphanumeric())
        .to_ascii_lowercase();
    let port = text[range.end..]
        .strip_prefix(':')
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
    !port && (label.ends_with("version") || label.ends_with("gfe"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_private_addresses_wherever_they_are() {
        for (text, masked) in [
            ("rtspenc://[2001:db8:1:2::3]:48010", "rtspenc://[public IPv6 1]:48010"),
            ("http://203.0.113.7:47989/x", "http://[public IPv4 1]:47989/x"),
            ("at 203.0.113.7.", "at [public IPv4 1]."),
            (
                "(203.0.113.7), \"203.0.113.8\"",
                "([public IPv4 1]), \"[public IPv4 2]\"",
            ),
            (
                "2001:db8::1, 2001:DB8:0::1 and 2001:db8::2: refused",
                "[public IPv6 1], [public IPv6 1] and [public IPv6 2]: refused",
            ),
            (
                "::ffff:203.0.113.7 [::ffff:203.0.113.7]:80 203.0.113.7 ::ffff:cb00:7107",
                "[public IPv4 1] [public IPv4 1]:80 [public IPv4 1] [public IPv4 1]",
            ),
            ("64:ff9b::203.0.113.7", "[public IPv4 1]"),
            ("[2001:db8::1%3]:5353", "[public IPv6 1]:5353"),
            ("[2001:db8::1%25wlan0.2]:5353", "[public IPv6 1]:5353"),
            ("2001:db8::1%eth0 up", "[public IPv6 1]%eth0 up"),
            ("/2001:db8:0:0:0:0:0:1:47989", "/[public IPv6 1]:47989"),
            ("peer:2001:db8::1", "peer:[public IPv6 1]"),
            ("pending:203.0.113.7:47989", "pending:[public IPv4 1]:47989"),
            (
                "addresses [2001:db8::1, 2001:db8::2]",
                "addresses [[public IPv6 1], [public IPv6 2]]",
            ),
            (
                "100.64.0.1:5353 100.127.255.254 100.128.0.1",
                "[CGNAT or Tailscale IPv4 1]:5353 [CGNAT or Tailscale IPv4 2] [public IPv4 1]",
            ),
            ("[fd7a:115c:a1e0::5]:47989", "[Tailscale IPv6 1]:47989"),
            ("version at 203.0.113.7", "version at [public IPv4 1]"),
            ("version 203.0.113.7:80", "version [public IPv4 1]:80"),
            (
                r#""a\n203.0.113.7:80\r\n2001:db8::1\t203.0.113.8""#,
                r#""a\n[public IPv4 1]:80\r\n[public IPv6 1]\t[public IPv4 2]""#,
            ),
            (
                "http%3A%2F%2F203.0.113.7%3A80%2F",
                "http%3A%2F%2F[public IPv4 1]%3A80%2F",
            ),
            ("é203.0.113.7é", "é[public IPv4 1]é"),
        ] {
            assert_eq!(mask_addresses(text), masked);
            assert_eq!(mask_addresses(masked), masked, "masked twice");
        }
    }

    #[test]
    fn leaves_everything_else() {
        for text in [
            "192.168.1.20:47989 10.0.0.1 172.16.0.1 127.0.0.1 169.254.1.1 0.0.0.0 224.0.0.251 255.255.255.255",
            "[::1]:80 :: ::1 [fe80::1%3]:5353 fe80::a:b%wlan0 [fd12:3456::1]:80 ff02::fb ::ffff:192.168.1.2",
            "7.1.431.-1",
            "  GFE version  3.23.0.74",
            "<GfeVersion>3.23.0.74</GfeVersion> GFE 3.23.0.74, \"version\": \"3.23.0.74\"",
            "1.2.3 1.2.3.4.5 1.2.3.4-1ubuntu v1.2.3.4",
            "17:17:36 17:17:36.123 INFO  hestia_media::audio_fifo: ok 2026-12-24 +0:05.281",
            "c2.realtek.hevc.decoder OMX.google.h264.decoder com.mroz59.hestia.rs",
            "20:16:d8:aa:bb:cc 20:16:d8:ff:fe:aa:bb:cc",
            "2001:0db8:85a3:0000:0000:8a2e:0370:7334:2001:0db8:85a3:0000:0000:8a2e:0370:7334",
            "a::b add::dec 0x5 deadbeef std::net::Ipv6Addr crate::a::b hestia_core::redact:",
            "rtt 1±0 | 60.1 fps | hestia-aB(1::2",
            "",
        ] {
            assert_eq!(mask_addresses(text), text);
        }
    }

    #[test]
    fn masks_only_the_domain_names_of_hosts() {
        let names = ["pc.example.net".to_owned(), "example.net".to_owned()];
        assert_eq!(
            mask_names(
                "rtsp://PC.Example.net:48010 example.net, my.example.net. example.net.lan example.network myexample.net",
                &names
            ),
            "rtsp://[host name 1]:48010 [host name 2], my.[host name 2]. example.net.lan example.network myexample.net"
        );
        assert_eq!(
            mask_names(r"a\nexample.net http%3A%2F%2Fexample.net%3A80 \nnexample.net", &names),
            r"a\n[host name 2] http%3A%2F%2F[host name 2]%3A80 \nnexample.net"
        );
        assert!(is_domain("pc.tail1234.ts.net"));
        for local in [
            "cachy",
            "cachy.local",
            "pc.lan",
            "pc.home.arpa",
            "203.0.113.7",
            "2001:db8::1",
            "",
        ] {
            assert!(!is_domain(local), "{local}");
        }

        note_host_names(["Redact-Test.Example.org.".to_owned(), "redact-test.local".to_owned()]);
        // Other tests note names too, so its number is not known here.
        let masked = redact("redact-test.example.org is redact-test.local or 203.0.113.7");
        assert!(masked.starts_with("[host name "), "{masked}");
        assert!(
            masked.ends_with("] is redact-test.local or [public IPv4 1]"),
            "{masked}"
        );
    }
}
