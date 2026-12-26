//! Which network should carry traffic to a host.
//!
//! Android sends an app's traffic over the *default* network. When the
//! Wi-Fi has no internet access, the default network becomes mobile data,
//! and connections to a LAN host (192.168.x.x) go out over 4G/5G and time
//! out, even though the phone is on the host's Wi-Fi. So before connecting
//! to a local address we look for the Wi-Fi/Ethernet network whose subnet
//! holds it and, if that isn't the default network, route the app through it.
//! When the default is a VPN, Android handles routing and split-tunnel rules,
//! and [`vpn_path`] tells which way it sends a host's traffic: a VPN such as
//! Tailscale leaves addresses it has no route for to the network below it.

#![cfg_attr(not(target_os = "android"), allow(dead_code))]

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};

/// A connected network, as Android's ConnectivityManager reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetInfo {
    /// Wi-Fi, Ethernet… (not mobile data, not a VPN).
    pub local_transport: bool,
    /// The system's default network.
    pub active: bool,
    /// Interface addresses with their prefix lengths.
    pub addresses: Vec<(IpAddr, u8)>,
}

/// Private, link-local or unique-local: only reachable on a local network.
pub fn is_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
        }
    }
}

/// Whether `ip` lies in `net/prefix`.
pub fn in_subnet(ip: IpAddr, net: IpAddr, prefix: u8) -> bool {
    fn masked(bytes: &[u8], prefix: usize) -> Vec<u8> {
        bytes
            .iter()
            .enumerate()
            .map(|(i, b)| {
                let keep = prefix.saturating_sub(i * 8).min(8);
                if keep == 0 { 0 } else { b & (0xffu8 << (8 - keep)) }
            })
            .collect()
    }
    let (a, b) = match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(b)) => (a.octets().to_vec(), b.octets().to_vec()),
        (IpAddr::V6(a), IpAddr::V6(b)) => (a.octets().to_vec(), b.octets().to_vec()),
        _ => return false,
    };
    let prefix = usize::from(prefix).min(a.len() * 8);
    masked(&a, prefix) == masked(&b, prefix)
}

/// The address in Java's `InetAddress.getAddress()` bytes.
pub fn ip_from_bytes(bytes: &[u8]) -> Option<IpAddr> {
    match bytes.len() {
        4 => Some(IpAddr::V4(Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]))),
        16 => {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(bytes);
            Some(IpAddr::V6(Ipv6Addr::from(octets)))
        }
        _ => None,
    }
}

/// The network to bind the app to for `target`: `Some(index)` when a local
/// network that isn't the default one holds it, `None` to follow the
/// system default (including a VPN whose local subnet overlaps Wi-Fi).
pub fn choose(target: IpAddr, networks: &[NetInfo], default_is_vpn: bool) -> Option<usize> {
    if default_is_vpn || !is_local(target) {
        return None;
    }
    let index = networks
        .iter()
        .position(|n| n.local_transport && n.addresses.iter().any(|&(net, prefix)| in_subnet(target, net, prefix)))?;
    (!networks[index].active).then_some(index)
}

/// A route of the VPN.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VpnRoute {
    pub net: IpAddr,
    pub prefix: u8,
    /// The VPN leaves these addresses to the network below it
    /// (`VpnService.Builder.excludeRoute`, Android 13+).
    pub excluded: bool,
}

/// The VPN that is the app's default network.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VpnInfo {
    pub addresses: Vec<IpAddr>,
    pub routes: Vec<VpnRoute>,
}

impl VpnInfo {
    /// Whether the VPN takes traffic to `ip`: its most specific route decides.
    fn claims(&self, ip: IpAddr) -> bool {
        self.routes
            .iter()
            .filter(|r| in_subnet(ip, r.net, r.prefix))
            .max_by_key(|r| (r.prefix, !r.excluded))
            .is_some_and(|r| !r.excluded)
    }
}

/// Which way traffic to a host goes while a VPN is the default network.
/// The numbers are indices into the networks given to [`vpn_path`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VpnPath {
    Through,
    /// Straight over Wi-Fi or Ethernet.
    PastLocal(usize),
    /// Straight over mobile data.
    PastMobile(usize),
    /// Treated like [`Through`](Self::Through).
    Unknown,
}

impl VpnPath {
    /// For the stream report.
    pub fn label(self) -> &'static str {
        match self {
            Self::Through => "through the VPN",
            Self::PastLocal(_) => "directly over Wi-Fi or Ethernet (a VPN is on, but doesn't carry this host)",
            Self::PastMobile(_) => "directly over mobile data (a VPN is on, but doesn't carry this host)",
            Self::Unknown => "a VPN is on; treated as through it (could not tell)",
        }
    }
}

/// Which way traffic to `target` goes, from the local address the system
/// picks for it (`source`). Past the VPN only when both signs agree: no route
/// of the VPN covers the target, and the source address is another network's.
/// The source alone isn't enough: for a VPN without an address of the
/// target's family, the system can pick the Wi-Fi's.
pub fn vpn_path(target: IpAddr, source: Option<IpAddr>, vpn: &VpnInfo, networks: &[NetInfo]) -> VpnPath {
    let target = target.to_canonical();
    if vpn.claims(target) || source.is_some_and(|s| vpn.addresses.contains(&s)) {
        return VpnPath::Through;
    }
    let found = networks
        .iter()
        .position(|n| n.addresses.iter().any(|&(ip, _)| Some(ip) == source));
    match found {
        Some(i) if networks[i].local_transport => VpnPath::PastLocal(i),
        Some(i) => VpnPath::PastMobile(i),
        None => VpnPath::Unknown,
    }
}

/// The local address the system uses toward `target`. Connecting a UDP
/// socket looks up the route, by the app's own rules, and sends nothing.
pub fn source_address(target: IpAddr) -> io::Result<IpAddr> {
    let target = target.to_canonical();
    let any: IpAddr = match target {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    let socket = UdpSocket::bind((any, 0))?;
    socket.connect((target, 47989))?;
    Ok(socket.local_addr()?.ip())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn wifi(active: bool) -> NetInfo {
        NetInfo {
            local_transport: true,
            active,
            addresses: vec![(ip("192.168.1.42"), 24), (ip("fe80::1"), 64)],
        }
    }

    fn mobile(active: bool) -> NetInfo {
        NetInfo {
            local_transport: false,
            active,
            addresses: vec![(ip("10.120.3.7"), 30)],
        }
    }

    #[test]
    fn subnets() {
        assert!(in_subnet(ip("192.168.1.205"), ip("192.168.1.42"), 24));
        assert!(!in_subnet(ip("192.168.2.205"), ip("192.168.1.42"), 24));
        assert!(in_subnet(ip("10.1.2.3"), ip("10.200.0.1"), 8));
        assert!(in_subnet(ip("172.16.5.9"), ip("172.16.4.1"), 23));
        assert!(!in_subnet(ip("172.16.6.9"), ip("172.16.4.1"), 23));
        assert!(in_subnet(ip("fe80::abcd"), ip("fe80::1"), 64));
        assert!(!in_subnet(ip("192.168.1.205"), ip("fe80::1"), 64));
        assert!(in_subnet(ip("8.8.8.8"), ip("1.2.3.4"), 0));
    }

    #[test]
    fn local_addresses() {
        for local in [
            "192.168.1.205",
            "10.0.0.2",
            "172.20.1.1",
            "169.254.3.4",
            "fd12::1",
            "fe80::2",
        ] {
            assert!(is_local(ip(local)), "{local}");
        }
        for public in ["8.8.8.8", "100.101.102.103", "2001:db8::1"] {
            assert!(!is_local(ip(public)), "{public}");
        }
    }

    #[test]
    fn routes_lan_hosts_through_wifi_when_mobile_data_is_default() {
        // Wi-Fi without internet: mobile data is the default network.
        let nets = [mobile(true), wifi(false)];
        assert_eq!(choose(ip("192.168.1.205"), &nets, false), Some(1));
        // Public hosts keep the default route.
        assert_eq!(choose(ip("203.0.113.9"), &nets, false), None);
        // A LAN address no local network holds (e.g. behind a VPN): default.
        assert_eq!(choose(ip("10.8.0.1"), &nets, false), None);
        // Wi-Fi already default: nothing to do.
        assert_eq!(choose(ip("192.168.1.205"), &[mobile(false), wifi(true)], false), None);
        // Mobile data's own subnet never wins.
        assert_eq!(choose(ip("10.120.3.5"), &nets, false), None);
    }

    #[test]
    fn defers_to_default_vpn_even_when_wifi_matches_the_host_subnet() {
        // Android may omit the VPN from getAllNetworks. A matching Wi-Fi
        // subnet alone cannot tell the home network from an away network.
        let nets = [wifi(false)];
        assert_eq!(choose(ip("192.168.1.102"), &nets, true), None);
        assert_eq!(choose(ip("fd12::1"), &nets, true), None);
        assert_eq!(choose(ip("fe80::205"), &nets, true), None);
        assert_eq!(choose(ip("192.168.1.102"), &nets, false), Some(0));
    }

    fn route(net: &str, prefix: u8) -> VpnRoute {
        VpnRoute {
            net: ip(net),
            prefix,
            excluded: false,
        }
    }

    /// Like Tailscale: its own range only, plus `routes`.
    fn vpn(routes: &[VpnRoute]) -> VpnInfo {
        let own = [route("100.64.0.0", 10), route("fd7a:115c:a1e0::", 48)];
        VpnInfo {
            addresses: vec![ip("100.101.102.103"), ip("fd7a:115c:a1e0::1")],
            routes: own.iter().chain(routes).cloned().collect(),
        }
    }

    const LAN_HOST: &str = "192.168.1.205";
    const WIFI: &str = "192.168.1.42";
    const TUNNEL: &str = "100.101.102.103";

    fn path(target: &str, source: &str, vpn: &VpnInfo) -> VpnPath {
        vpn_path(ip(target), Some(ip(source)), vpn, &[mobile(false), wifi(false)])
    }

    #[test]
    fn a_split_vpn_leaves_the_lan_to_wifi() {
        assert_eq!(path(LAN_HOST, WIFI, &vpn(&[])), VpnPath::PastLocal(1));
        assert_eq!(path("::ffff:192.168.1.205", WIFI, &vpn(&[])), VpnPath::PastLocal(1));
        assert_eq!(path("fe80::205", "fe80::1", &vpn(&[])), VpnPath::PastLocal(1));
        // Its own addresses go through it.
        assert_eq!(path("100.64.0.9", TUNNEL, &vpn(&[])), VpnPath::Through);
        assert_eq!(
            path("fd7a:115c:a1e0::9", "fd7a:115c:a1e0::1", &vpn(&[])),
            VpnPath::Through
        );
        // Away from home, a LAN address falls to mobile data: not local.
        assert_eq!(path(LAN_HOST, "10.120.3.7", &vpn(&[])), VpnPath::PastMobile(0));
    }

    #[test]
    fn a_vpn_that_covers_the_lan_carries_it() {
        // An exit node or full tunnel, and a subnet route to the home network.
        for routes in [[route("0.0.0.0", 0)], [route("192.168.1.0", 24)]] {
            assert_eq!(path(LAN_HOST, TUNNEL, &vpn(&routes)), VpnPath::Through);
            // The route decides, even if the source address looks like Wi-Fi's.
            assert_eq!(path(LAN_HOST, WIFI, &vpn(&routes)), VpnPath::Through);
        }
        // Another home's subnet route doesn't matter.
        assert_eq!(
            path(LAN_HOST, WIFI, &vpn(&[route("192.168.7.0", 24)])),
            VpnPath::PastLocal(1)
        );
        // An IPv6 full tunnel says nothing about IPv4.
        assert_eq!(path(LAN_HOST, WIFI, &vpn(&[route("::", 0)])), VpnPath::PastLocal(1));
    }

    #[test]
    fn a_full_tunnel_can_leave_out_the_lan() {
        let lan = VpnRoute {
            excluded: true,
            ..route("192.168.0.0", 16)
        };
        let split = vpn(&[route("0.0.0.0", 0), lan.clone()]);
        assert_eq!(path(LAN_HOST, WIFI, &split), VpnPath::PastLocal(1));
        assert_eq!(path("203.0.113.9", TUNNEL, &split), VpnPath::Through);
        // A more specific route takes part of it back.
        let back = vpn(&[route("0.0.0.0", 0), lan, route("192.168.1.0", 24)]);
        assert_eq!(path(LAN_HOST, WIFI, &back), VpnPath::Through);
    }

    #[test]
    fn a_tunnel_address_in_the_lan_range_is_still_the_tunnel() {
        let overlapping = VpnInfo {
            addresses: vec![ip("192.168.1.77")],
            routes: Vec::new(),
        };
        assert_eq!(path(LAN_HOST, "192.168.1.77", &overlapping), VpnPath::Through);
        assert_eq!(path(LAN_HOST, WIFI, &overlapping), VpnPath::PastLocal(1));
    }

    #[test]
    fn unclear_paths_stay_with_the_vpn() {
        let nets = [wifi(false)];
        // No route (a lockdown VPN that is down), or an address nobody has.
        assert_eq!(vpn_path(ip(LAN_HOST), None, &vpn(&[]), &nets), VpnPath::Unknown);
        assert_eq!(path(LAN_HOST, "192.0.0.4", &vpn(&[])), VpnPath::Unknown);
        assert_eq!(vpn_path(ip(LAN_HOST), Some(ip(WIFI)), &vpn(&[]), &[]), VpnPath::Unknown);
    }

    #[test]
    fn asks_the_system_for_the_source_address() {
        assert_eq!(source_address(ip("127.0.0.1")).unwrap(), ip("127.0.0.1"));
        assert_eq!(source_address(ip("::ffff:127.0.0.1")).unwrap(), ip("127.0.0.1"));
    }

    #[test]
    fn java_address_bytes() {
        assert_eq!(ip_from_bytes(&[192, 168, 1, 205]), Some(ip("192.168.1.205")));
        assert_eq!(ip_from_bytes(&[0; 16]), Some(ip("::")));
        assert_eq!(ip_from_bytes(&[1, 2, 3]), None);
    }
}
