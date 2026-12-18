//! Who is asking: the client address a request is counted against.
//!
//! The client is the TCP peer, unless the peer is a trusted proxy
//! (`TRUSTED_PROXIES`, for Caddy in front of the server), in which case it is
//! the address the proxy says it forwarded for. Addresses only ever live in
//! memory: they are never logged or written anywhere.

use std::{
    fmt,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    str::FromStr,
};

use axum::http::HeaderMap;

/// An IP network, like `10.0.0.0/8` or `fd00::/8`. A bare address is a
/// network of one.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    net: IpAddr,
    prefix: u8,
}

impl fmt::Debug for Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.net, self.prefix)
    }
}

impl FromStr for Cidr {
    type Err = String;

    fn from_str(s: &str) -> Result<Cidr, String> {
        let (addr, prefix) = s.split_once('/').map_or((s, None), |(a, p)| (a, Some(p)));
        let net: IpAddr = addr
            .parse()
            .map_err(|_| "not an IP address or CIDR".to_owned())?;
        let net = canonical(net);
        let max = if net.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            None => max,
            Some(p) => p
                .parse::<u8>()
                .ok()
                .filter(|p| *p <= max)
                .ok_or_else(|| format!("prefix must be 0 to {max}"))?,
        };
        Ok(Cidr {
            net: mask(net, prefix),
            prefix,
        })
    }
}

impl Cidr {
    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = canonical(ip);
        ip.is_ipv4() == self.net.is_ipv4() && mask(ip, self.prefix) == self.net
    }
}

/// IPv4-mapped IPv6 (`::ffff:1.2.3.4`, what a dual-stack socket reports for
/// an IPv4 peer) as plain IPv4, so one client has one form.
fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

/// `ip` with all but its first `prefix` bits cleared.
fn mask(ip: IpAddr, prefix: u8) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => {
            let bits = u32::from(v4);
            let keep = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
            IpAddr::V4((bits & keep).into())
        }
        IpAddr::V6(v6) => {
            let bits = u128::from(v6);
            let keep = u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0);
            IpAddr::V6(Ipv6Addr::from(bits & keep))
        }
    }
}

/// What requests are counted against: an IPv4 address, or an IPv6 /64 (one
/// home or phone network is handed a whole /64, so counting single IPv6
/// addresses would let one client be millions).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClientKey(IpAddr);

impl ClientKey {
    pub fn of(ip: IpAddr) -> ClientKey {
        let ip = canonical(ip);
        ClientKey(match ip {
            IpAddr::V4(_) => ip,
            IpAddr::V6(_) => mask(ip, 64),
        })
    }

    /// For a request whose peer isn't known (only in tests that call the
    /// router directly).
    pub const UNKNOWN: ClientKey = ClientKey(IpAddr::V6(Ipv6Addr::UNSPECIFIED));
}

/// Never prints the address, so a stray `{:?}` can't put one in the log.
impl fmt::Debug for ClientKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ClientKey(..)")
    }
}

/// The client of one request, put in its extensions by
/// [`identify`](super::identify) for any later layer or handler to read.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Client {
    /// What limits count against.
    pub key: ClientKey,
    /// The client's own address (not grouped), when the peer is known.
    pub ip: Option<IpAddr>,
    /// Came straight from this machine (a loopback peer) with no
    /// forwarding headers. A request through a proxy, even one running on
    /// this machine, is never local.
    pub local: bool,
}

/// Never prints the address.
impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("local", &self.local)
            .finish_non_exhaustive()
    }
}

/// Header names that mean a request went through a proxy.
const FORWARDING: [&str; 3] = ["x-forwarded-for", "forwarded", "x-real-ip"];

impl Client {
    /// The client of a request from `peer` (unknown when the router is
    /// called without a socket) with these headers.
    pub fn resolve(peer: Option<SocketAddr>, headers: &HeaderMap, trusted: &[Cidr]) -> Client {
        let Some(peer) = peer.map(|p| canonical(p.ip())) else {
            return Client {
                key: ClientKey::UNKNOWN,
                ip: None,
                local: false,
            };
        };
        let forwarded = FORWARDING.iter().any(|h| headers.contains_key(*h));
        let is_trusted = |ip: IpAddr| trusted.iter().any(|c| c.contains(ip));
        let ip = if is_trusted(peer) {
            forwarded_for(headers, is_trusted).unwrap_or(peer)
        } else {
            peer
        };
        Client {
            key: ClientKey::of(ip),
            ip: Some(canonical(ip)),
            local: peer.is_loopback() && !forwarded,
        }
    }
}

/// The client a chain of trusted proxies forwarded for: walking
/// `X-Forwarded-For` from the right (the hop nearest us), the first address
/// that isn't a trusted proxy. Everything to the left of it was written by
/// the client and proves nothing. If every hop is trusted, the leftmost is
/// the client. A hop that isn't an address ends the walk at the last good
/// one, since nothing past it can be believed either.
fn forwarded_for(headers: &HeaderMap, is_trusted: impl Fn(IpAddr) -> bool) -> Option<IpAddr> {
    let hops: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .collect();
    let mut last = None;
    for hop in hops.iter().rev() {
        let Some(ip) = parse_hop(hop) else {
            break;
        };
        if !is_trusted(ip) {
            return Some(ip);
        }
        last = Some(ip);
    }
    last
}

/// `1.2.3.4`, `1.2.3.4:5678`, `2001:db8::1` or `[2001:db8::1]:5678`.
fn parse_hop(hop: &str) -> Option<IpAddr> {
    if let Ok(ip) = hop.parse::<IpAddr>() {
        return Some(ip);
    }
    hop.parse::<SocketAddr>().ok().map(|s| s.ip())
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn cidrs(list: &[&str]) -> Vec<Cidr> {
        list.iter().map(|c| c.parse().unwrap()).collect()
    }

    fn peer(s: &str) -> Option<SocketAddr> {
        Some(SocketAddr::new(s.parse().unwrap(), 50000))
    }

    fn xff(values: &[&str]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for v in values {
            h.append("x-forwarded-for", HeaderValue::from_str(v).unwrap());
        }
        h
    }

    fn key(s: &str) -> ClientKey {
        ClientKey::of(s.parse().unwrap())
    }

    #[test]
    fn cidrs_parse_and_match() {
        let net: Cidr = "10.1.2.3/8".parse().unwrap();
        assert_eq!(format!("{net:?}"), "10.0.0.0/8");
        assert!(net.contains("10.200.0.1".parse().unwrap()));
        assert!(!net.contains("11.0.0.1".parse().unwrap()));
        assert!(net.contains("::ffff:10.0.0.1".parse().unwrap()), "mapped");
        let one: Cidr = "127.0.0.1".parse().unwrap();
        assert!(one.contains("127.0.0.1".parse().unwrap()));
        assert!(!one.contains("127.0.0.2".parse().unwrap()));
        let v6: Cidr = "fd00::/8".parse().unwrap();
        assert!(v6.contains("fd12::1".parse().unwrap()));
        assert!(!v6.contains("10.0.0.1".parse().unwrap()));
        let all: Cidr = "0.0.0.0/0".parse().unwrap();
        assert!(all.contains("8.8.8.8".parse().unwrap()));
        assert!(!all.contains("::1".parse().unwrap()), "v4 never matches v6");
        let all6: Cidr = "::/0".parse().unwrap();
        assert!(all6.contains("2001:db8::1".parse().unwrap()));
        assert!("10.0.0.0/33".parse::<Cidr>().is_err());
        assert!("::/129".parse::<Cidr>().is_err());
        assert!("caddy".parse::<Cidr>().is_err());
        assert!("10.0.0.0/x".parse::<Cidr>().is_err());
    }

    #[test]
    fn ipv6_clients_are_grouped_per_64() {
        assert_eq!(key("2001:db8:1:2:aaaa::1"), key("2001:db8:1:2:bbbb::9"));
        assert_ne!(key("2001:db8:1:2::1"), key("2001:db8:1:3::1"));
        assert_ne!(key("10.0.0.1"), key("10.0.0.2"), "IPv4 is per address");
        assert_eq!(key("::ffff:10.0.0.1"), key("10.0.0.1"));
    }

    #[test]
    fn the_key_never_prints_its_address() {
        let shown = format!("{:?}", key("203.0.113.7"));
        assert!(!shown.contains("203"), "{shown}");
    }

    #[test]
    fn a_client_never_prints_its_address() {
        let c = Client::resolve(peer("203.0.113.7"), &HeaderMap::new(), &[]);
        let shown = format!("{c:?}");
        assert!(!shown.contains("203"), "{shown}");
    }

    #[test]
    fn the_client_keeps_its_own_address_besides_the_key() {
        let trusted = cidrs(&["::1"]);
        let c = Client::resolve(peer("::1"), &xff(&["2001:db8::7"]), &trusted);
        assert_eq!(c.ip, Some("2001:db8::7".parse().unwrap()));
        assert_eq!(c.key, key("2001:db8::"));
        let c = Client::resolve(peer("::ffff:198.51.100.1"), &HeaderMap::new(), &[]);
        assert_eq!(c.ip, Some("198.51.100.1".parse().unwrap()));
    }

    #[test]
    fn an_untrusted_peer_is_the_client_whatever_it_claims() {
        let c = Client::resolve(peer("203.0.113.7"), &xff(&["198.51.100.1"]), &[]);
        assert_eq!(c.key, key("203.0.113.7"));
        assert!(!c.local);
    }

    #[test]
    fn a_trusted_proxy_names_the_client() {
        let trusted = cidrs(&["127.0.0.1"]);
        let c = Client::resolve(peer("127.0.0.1"), &xff(&["198.51.100.1"]), &trusted);
        assert_eq!(c.key, key("198.51.100.1"));
        assert!(!c.local, "a forwarded request is never local");
    }

    #[test]
    fn only_the_hops_trusted_proxies_added_are_believed() {
        let trusted = cidrs(&["127.0.0.1", "10.0.0.0/8"]);
        // The client wrote "6.6.6.6" itself; 198.51.100.1 is what our first
        // proxy saw; 10.0.0.2 is a second proxy of ours.
        let c = Client::resolve(
            peer("127.0.0.1"),
            &xff(&["6.6.6.6, 198.51.100.1", "10.0.0.2"]),
            &trusted,
        );
        assert_eq!(c.key, key("198.51.100.1"));
    }

    #[test]
    fn hops_with_ports_and_brackets_parse() {
        let trusted = cidrs(&["::1"]);
        let c = Client::resolve(peer("::1"), &xff(&["[2001:db8::7]:4444"]), &trusted);
        assert_eq!(c.key, key("2001:db8::"));
        let c = Client::resolve(peer("::1"), &xff(&["198.51.100.1:80"]), &trusted);
        assert_eq!(c.key, key("198.51.100.1"));
    }

    #[test]
    fn all_trusted_hops_give_the_leftmost() {
        let trusted = cidrs(&["10.0.0.0/8"]);
        let c = Client::resolve(peer("10.0.0.1"), &xff(&["10.0.0.9, 10.0.0.5"]), &trusted);
        assert_eq!(c.key, key("10.0.0.9"));
    }

    #[test]
    fn a_garbage_hop_stops_the_walk() {
        let trusted = cidrs(&["10.0.0.0/8"]);
        let c = Client::resolve(
            peer("10.0.0.1"),
            &xff(&["198.51.100.1, unknown, 10.0.0.5"]),
            &trusted,
        );
        assert_eq!(c.key, key("10.0.0.5"), "198.51.100.1 is past the garbage");
        let c = Client::resolve(peer("10.0.0.1"), &xff(&["nonsense"]), &trusted);
        assert_eq!(c.key, key("10.0.0.1"), "nothing believable: the proxy");
    }

    #[test]
    fn a_trusted_proxy_without_the_header_is_the_client() {
        let trusted = cidrs(&["10.0.0.0/8"]);
        let c = Client::resolve(peer("10.0.0.1"), &HeaderMap::new(), &trusted);
        assert_eq!(c.key, key("10.0.0.1"));
    }

    #[test]
    fn loopback_without_forwarding_headers_is_local() {
        for p in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            let c = Client::resolve(peer(p), &HeaderMap::new(), &[]);
            assert!(c.local, "{p}");
        }
        assert!(!Client::resolve(peer("192.168.1.5"), &HeaderMap::new(), &[]).local);
        for h in FORWARDING {
            let mut headers = HeaderMap::new();
            headers.insert(h, HeaderValue::from_static("for=1.2.3.4"));
            let c = Client::resolve(peer("127.0.0.1"), &headers, &[]);
            assert!(!c.local, "{h}: forwarded even if not trusted");
        }
    }

    #[test]
    fn no_peer_is_unknown_and_not_local() {
        let c = Client::resolve(None, &HeaderMap::new(), &cidrs(&["0.0.0.0/0"]));
        assert_eq!(c.key, ClientKey::UNKNOWN);
        assert!(!c.local);
    }
}
