//! The addresses a host is known by.
//!
//! One PC is often reachable several ways: its LAN address, a VPN such as
//! Tailscale, a DNS name. Its LAN address can also change with a new DHCP
//! lease. The pairing (the pinned certificate) belongs to the host, which is
//! identified by its GameStream unique id, never to an address. So a host
//! record keeps every address the host has been reached at, and each check
//! asks all of them at once and keeps the best answer: the LAN first, IPv6
//! before IPv4 on the same kind of network.

use std::fmt;
use std::net::IpAddr;

use hestia_discovery::netif;
use serde::{Deserialize, Serialize};

/// How many addresses a host record keeps (see [`trim`] for which).
pub const MAX_ADDRESSES: usize = 8;

/// One way to reach a host's GameStream HTTP port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostAddress {
    /// IP address (IPv6 without brackets) or DNS name.
    pub address: String,
    pub http_port: u16,
    /// User-supplied label for this connection, independent of the host name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Where an address leads, best first: when several of a host's addresses
/// answer, the local network wins over a VPN, which wins over the internet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AddressKind {
    /// On a network this device is attached to (an IPv6 global address of
    /// the home network included), or a private, link-local, unique-local or
    /// loopback IP, or a `.local` name.
    Lan,
    /// Tailscale: the 100.64.0.0/10 shared range, its IPv6 prefix
    /// fd7a:115c:a1e0::/48 and MagicDNS `.ts.net` names.
    Vpn,
    /// Public IPs and other DNS names.
    Other,
}

impl HostAddress {
    pub fn new(address: impl Into<String>, http_port: u16) -> Self {
        Self {
            address: address.into(),
            http_port,
            label: None,
        }
    }

    /// Same address, whatever the port: a record has one entry per address.
    pub fn is(&self, address: &str) -> bool {
        self.address.eq_ignore_ascii_case(address)
    }

    /// Same address and port. Two hosts can share an address (two servers on
    /// one PC, or behind one router), never the port too.
    pub fn is_exactly(&self, other: &HostAddress) -> bool {
        self.http_port == other.http_port && self.is(&other.address)
    }

    /// The address as an IP, when it is one rather than a DNS name.
    pub fn ip(&self) -> Option<IpAddr> {
        self.address.trim_start_matches('[').trim_end_matches(']').parse().ok()
    }

    /// The kind of network the address leads to, from its range alone.
    pub fn kind(&self) -> AddressKind {
        self.kind_with(|_| false)
    }

    /// Like [`kind`](Self::kind), with `on_link` telling which IPs share a
    /// network with this device: those are on the LAN whatever their range.
    pub fn kind_with(&self, on_link: impl Fn(IpAddr) -> bool) -> AddressKind {
        if let Some(ip) = self.ip() {
            return if on_link(ip) { AddressKind::Lan } else { ip_kind(ip) };
        }
        let name = self.address.trim_end_matches('.').to_ascii_lowercase();
        if name == "localhost" || name.ends_with(".local") {
            AddressKind::Lan
        } else if name.ends_with(".ts.net") {
            AddressKind::Vpn
        } else {
            AddressKind::Other
        }
    }

    /// Preference between address families on the same kind of network,
    /// lower first (see [`netif::family_rank`]). Names rank with IPv4: the
    /// connection itself tries IPv6 first.
    pub fn family_rank(&self) -> u8 {
        let ipv4 = netif::family_rank(std::net::Ipv4Addr::UNSPECIFIED.into());
        self.ip().map_or(ipv4, netif::family_rank)
    }
}

/// `host:port`, with IPv6 in brackets.
impl fmt::Display for HostAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self.ip() {
            Some(IpAddr::V6(v6)) => format!("[{v6}]:{}", self.http_port),
            _ => format!("{}:{}", self.address, self.http_port),
        };
        f.pad(&text)
    }
}

/// Whether `ip` is in a VPN's own range. Its packets go through a tunnel, so
/// they have to be smaller than the ones on a local network.
pub fn in_vpn_range(ip: IpAddr) -> bool {
    ip_kind(ip) == AddressKind::Vpn
}

fn ip_kind(ip: IpAddr) -> AddressKind {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            if v4.is_private() || v4.is_loopback() || v4.is_link_local() {
                AddressKind::Lan
            } else if a == 100 && (b & 0xc0) == 64 {
                AddressKind::Vpn
            } else {
                AddressKind::Other
            }
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return ip_kind(IpAddr::V4(v4));
            }
            let s = v6.segments();
            if s[..3] == [0xfd7a, 0x115c, 0xa1e0] {
                AddressKind::Vpn
            } else if v6.is_loopback() || (s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfe80 {
                AddressKind::Lan
            } else {
                AddressKind::Other
            }
        }
    }
}

/// Whether an address learned from the network (mDNS) is worth remembering:
/// not unspecified or loopback, and not IPv6 link-local, which can't be
/// reached without the interface it was seen on.
pub fn worth_keeping(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !v4.is_unspecified() && !v4.is_loopback() && !v4.is_broadcast(),
        IpAddr::V6(v6) => !v6.is_unspecified() && !v6.is_loopback() && (v6.segments()[0] & 0xffc0) != 0xfe80,
    }
}

/// Keeps `list` within [`MAX_ADDRESSES`]. The addresses a network hands out
/// go first, the least recently used before the others: they come and go (a
/// home with IPv6 has new ones all the time) and discovery finds them again.
/// Nothing brings back a name, a VPN address, a public IPv4 or one with a
/// label, and those are missed only once away from home.
fn trim(list: &mut Vec<HostAddress>) {
    let comes_back = |a: &HostAddress| {
        a.label.is_none()
            && a.ip().is_some_and(|ip| match a.kind() {
                AddressKind::Lan => true,
                AddressKind::Vpn => false,
                AddressKind::Other => ip.is_ipv6(),
            })
    };
    while list.len() > MAX_ADDRESSES {
        // Never the first one: it is in use.
        let last = list.len() - 1;
        let index = (1..=last).rev().find(|&i| comes_back(&list[i])).unwrap_or(last);
        list.remove(index);
    }
}

/// Puts `address` first in `list` (the address in use), adding it or
/// updating its port.
pub fn promote(list: &mut Vec<HostAddress>, mut address: HostAddress) {
    if let Some(index) = list.iter().position(|saved| saved.is(&address.address)) {
        address.label = address.label.or(list.remove(index).label);
    }
    list.insert(0, address);
    trim(list);
}

/// Adds `address` right after the address in use, or updates the port of the
/// entry it already has. Returns whether `list` changed.
pub fn remember(list: &mut Vec<HostAddress>, address: HostAddress) -> bool {
    if let Some(known) = list.iter_mut().find(|a| a.is(&address.address)) {
        let label_changed = address.label.is_some() && known.label != address.label;
        let port_changed = known.http_port != address.http_port;
        if label_changed {
            known.label = address.label;
        }
        known.http_port = address.http_port;
        return label_changed || port_changed;
    }
    let name = address.address.clone();
    list.insert(list.len().min(1), address);
    trim(list);
    list.iter().any(|a| a.is(&name))
}

/// Drops `address` (whatever its port).
pub fn forget(list: &mut Vec<HostAddress>, address: &str) {
    list.retain(|a| !a.is(address));
}

/// Appends the addresses of `other` that `list` lacks, after its own.
pub fn union(list: &mut Vec<HostAddress>, other: &[HostAddress]) {
    for a in other {
        if let Some(known) = list.iter_mut().find(|known| known.is(&a.address)) {
            if known.label.is_none() {
                known.label.clone_from(&a.label);
            }
        } else {
            list.push(a.clone());
        }
    }
    trim(list);
}

/// One address's answer to a check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Answer {
    /// Position in the record's address list (0 = the address in use).
    pub index: usize,
    pub kind: AddressKind,
    /// [`HostAddress::family_rank`].
    pub family: u8,
    /// Came over HTTPS with the pinned certificate, so its pair status is real.
    pub verified: bool,
    /// Answered with the record's unique id (always, before the id is known).
    pub same_host: bool,
}

impl Answer {
    fn key(&self) -> (bool, bool, AddressKind, u8, usize) {
        (!self.same_host, !self.verified, self.kind, self.family, self.index)
    }

    /// Nothing else is worth waiting for: this host, with a real pair status
    /// when we have one to check, on the best `(kind, family)` any of its
    /// addresses could offer.
    pub fn is_ideal(&self, pinned: bool, best: (AddressKind, u8)) -> bool {
        self.same_host && (self.verified || !pinned) && (self.kind, self.family) <= best
    }
}

/// Which answer to use (an index into `answers`): one from this host,
/// verified first, then by [`AddressKind`], then by address family, then in
/// the record's order. An
/// answer with another unique id is only taken from the address in use, when
/// no other address answered as this host: it was reinstalled and got a new id,
/// or another system or PC is there now.
pub fn pick(answers: &[Answer]) -> Option<usize> {
    answers
        .iter()
        .enumerate()
        .filter(|(_, a)| a.same_host || a.index == 0)
        .min_by_key(|(_, a)| a.key())
        .map(|(i, _)| i)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(address: &str) -> HostAddress {
        HostAddress::new(address, 47989)
    }

    fn names(list: &[HostAddress]) -> Vec<&str> {
        list.iter().map(|a| a.address.as_str()).collect()
    }

    #[test]
    fn kinds() {
        for lan in [
            "192.168.0.10",
            "10.1.2.3",
            "172.20.0.5",
            "169.254.1.1",
            "fe80::1",
            "fd00::5",
            "cachy.local",
            "::ffff:192.168.0.10",
        ] {
            assert_eq!(a(lan).kind(), AddressKind::Lan, "{lan}");
        }
        for vpn in [
            "100.101.102.103",
            "100.64.0.1",
            "fd7a:115c:a1e0::1",
            "cachy.tail1234.ts.net",
            "[fd7a:115c:a1e0::2]",
        ] {
            assert_eq!(a(vpn).kind(), AddressKind::Vpn, "{vpn}");
        }
        for other in [
            "8.8.8.8",
            "100.128.0.1",
            "100.63.255.255",
            "2001:db8::1",
            "pc.example.com",
            "cachy",
        ] {
            assert_eq!(a(other).kind(), AddressKind::Other, "{other}");
        }
    }

    #[test]
    fn on_link_is_lan() {
        let home = |ip: IpAddr| ip.to_string().starts_with("2001:db8:1:");
        assert_eq!(a("2001:db8:1::20").kind(), AddressKind::Other);
        assert_eq!(a("2001:db8:1::20").kind_with(home), AddressKind::Lan);
        assert_eq!(a("2001:db8:9::20").kind_with(home), AddressKind::Other);
        assert_eq!(a("[2001:db8:1::20]").kind_with(home), AddressKind::Lan);
        // Ranges still classify what isn't on a local network.
        assert_eq!(a("100.101.102.103").kind_with(home), AddressKind::Vpn);
        assert_eq!(a("192.168.0.10").kind_with(|_| false), AddressKind::Lan);
        assert_eq!(a("cachy.local").kind_with(|_| true), AddressKind::Lan);
    }

    #[test]
    fn families_and_display() {
        assert!(a("fd00::20").family_rank() < a("2001:db8::20").family_rank());
        assert!(a("2001:db8::20").family_rank() < a("192.168.0.20").family_rank());
        assert_eq!(a("cachy.local").family_rank(), a("192.168.0.20").family_rank());
        assert_eq!(a("fd00::20").to_string(), "[fd00::20]:47989");
        assert_eq!(a("[fd00::20]").to_string(), "[fd00::20]:47989");
        assert_eq!(a("192.168.0.20").to_string(), "192.168.0.20:47989");
        assert_eq!(HostAddress::new("pc.local", 48000).to_string(), "pc.local:48000");
        assert_eq!(format!("{:<16}|", a("fd00::20")), "[fd00::20]:47989|");
        assert_eq!(format!("{:<20}|", a("10.0.0.1")), "10.0.0.1:47989      |");
    }

    #[test]
    fn keeping() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(worth_keeping(ip("192.168.0.10")));
        assert!(worth_keeping(ip("100.101.102.103")));
        assert!(worth_keeping(ip("fd00::5")));
        assert!(!worth_keeping(ip("fe80::1")));
        assert!(!worth_keeping(ip("127.0.0.1")));
        assert!(!worth_keeping(ip("0.0.0.0")));
        assert!(!worth_keeping(ip("::")));
    }

    #[test]
    fn list_operations() {
        let mut list = vec![a("192.168.0.10")];
        assert!(remember(&mut list, a("100.101.102.103")));
        assert!(!remember(&mut list, a("100.101.102.103")));
        assert!(remember(&mut list, HostAddress::new("100.101.102.103", 48000)));
        assert_eq!(list[1].http_port, 48000);
        // New addresses go right after the one in use.
        assert!(remember(&mut list, a("PC.local")));
        assert_eq!(names(&list), ["192.168.0.10", "PC.local", "100.101.102.103"]);
        assert!(!remember(&mut list, a("pc.LOCAL")));

        promote(&mut list, a("100.101.102.103"));
        assert_eq!(names(&list), ["100.101.102.103", "192.168.0.10", "PC.local"]);
        assert_eq!(list[0].http_port, 47989);

        forget(&mut list, "pc.local");
        assert_eq!(names(&list), ["100.101.102.103", "192.168.0.10"]);

        union(&mut list, &[a("192.168.0.10"), a("192.168.0.11")]);
        assert_eq!(names(&list), ["100.101.102.103", "192.168.0.10", "192.168.0.11"]);

        let mut empty = Vec::new();
        assert!(remember(&mut empty, a("192.168.0.10")));
        assert_eq!(names(&empty), ["192.168.0.10"]);
    }

    #[test]
    fn bounded() {
        let mut list = vec![a("10.0.0.0")];
        for i in 1..20 {
            remember(&mut list, a(&format!("10.0.0.{i}")));
            promote(&mut list, a("10.0.0.0"));
        }
        assert_eq!(list.len(), MAX_ADDRESSES);
        assert_eq!(list[0].address, "10.0.0.0");
        // The newest stay; the oldest fell off the end.
        assert_eq!(list[1].address, "10.0.0.19");
        union(&mut list, &[a("10.0.1.1")]);
        assert_eq!(list.len(), MAX_ADDRESSES);
    }

    #[test]
    fn what_a_network_hands_out_makes_room_first() {
        let named = HostAddress {
            label: Some("Office".into()),
            ..a("192.168.7.5")
        };
        let mut list = vec![a("192.168.0.10"), a("pc.example.com"), named];
        union(&mut list, &[a("100.101.102.103"), a("203.0.113.9")]);
        // A home whose IPv6 addresses change every day.
        for i in 0..20 {
            assert!(remember(&mut list, a(&format!("2001:db8::{i:x}"))));
        }
        assert_eq!(
            names(&list),
            [
                "192.168.0.10",
                "2001:db8::13",
                "2001:db8::12",
                "2001:db8::11",
                "pc.example.com",
                "192.168.7.5",
                "100.101.102.103",
                "203.0.113.9"
            ]
        );
        // The one in use stays, whatever it is.
        promote(&mut list, a("2001:db8::ff"));
        assert_eq!(names(&list)[..2], ["2001:db8::ff", "192.168.0.10"]);
        assert!(list.iter().any(|a| a.is("203.0.113.9")));

        // Nothing but names: a new address finds no room, and says so.
        let mut full: Vec<_> = (0..8).map(|i| a(&format!("pc{i}.example.com"))).collect();
        assert!(!remember(&mut full, a("192.168.0.10")));
        assert_eq!(full.len(), MAX_ADDRESSES);
        assert!(remember(&mut full, a("pc8.example.com")));
        assert_eq!(names(&full)[..2], ["pc0.example.com", "pc8.example.com"]);
    }

    fn answer(index: usize, kind: AddressKind, verified: bool, same_host: bool) -> Answer {
        Answer {
            index,
            kind,
            family: 2,
            verified,
            same_host,
        }
    }

    fn v6(index: usize, kind: AddressKind, family: u8) -> Answer {
        Answer {
            family,
            ..answer(index, kind, true, true)
        }
    }

    #[test]
    fn picking() {
        use AddressKind::*;
        assert_eq!(pick(&[]), None);

        // At home: the LAN beats Tailscale even when Tailscale is in use.
        let home = [answer(0, Vpn, true, true), answer(1, Lan, true, true)];
        assert_eq!(pick(&home), Some(1));

        // A verified answer beats one that fell back to plain HTTP.
        let busy = [answer(0, Lan, false, true), answer(1, Vpn, true, true)];
        assert_eq!(pick(&busy), Some(1));

        // Same kind: the record's order (the address in use first).
        let two_lans = [answer(2, Lan, true, true), answer(1, Lan, true, true)];
        assert_eq!(pick(&two_lans), Some(1));

        // An old LAN address now held by another PC never wins over this host.
        let reused = [answer(1, Lan, true, false), answer(2, Other, true, true)];
        assert_eq!(pick(&reused), Some(1));
        assert_eq!(pick(&[answer(1, Lan, false, false)]), None);

        // A new id on the address in use, and nothing else: reinstalled host.
        assert_eq!(pick(&[answer(0, Lan, false, false)]), Some(0));
        let reinstalled_but_seen = [answer(0, Lan, false, false), answer(1, Vpn, true, true)];
        assert_eq!(pick(&reinstalled_but_seen), Some(1));

        // Dual stack at home: unique-local IPv6, then global IPv6, then IPv4.
        let dual = [answer(0, Lan, true, true), v6(1, Lan, 1), v6(2, Lan, 0)];
        assert_eq!(pick(&dual), Some(2));
        let no_ula = [answer(0, Lan, true, true), v6(1, Lan, 1)];
        assert_eq!(pick(&no_ula), Some(1));
        // The family never beats the kind of network: LAN IPv4 over Tailscale IPv6.
        let away = [v6(0, Vpn, 0), answer(1, Lan, true, true)];
        assert_eq!(pick(&away), Some(1));
    }

    #[test]
    fn ideal() {
        use AddressKind::*;
        let lan_v4 = (Lan, 2);
        assert!(answer(1, Lan, true, true).is_ideal(true, lan_v4));
        assert!(answer(1, Lan, false, true).is_ideal(false, lan_v4));
        assert!(!answer(1, Lan, false, true).is_ideal(true, lan_v4));
        assert!(!answer(0, Vpn, true, true).is_ideal(true, lan_v4));
        assert!(!answer(0, Lan, true, false).is_ideal(true, lan_v4));
        // With a unique-local address in the list, IPv4 isn't worth stopping for.
        assert!(!answer(1, Lan, true, true).is_ideal(true, (Lan, 0)));
        assert!(v6(2, Lan, 0).is_ideal(true, (Lan, 0)));
        // Off the LAN, the best a VPN-only host offers is enough.
        assert!(answer(0, Vpn, true, true).is_ideal(true, (Vpn, 2)));
    }
}
