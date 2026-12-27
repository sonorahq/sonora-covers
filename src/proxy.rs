//! Which address a request really came from. The server stands behind a reverse proxy, which
//! tells it the address it was reached from in `X-Forwarded-For`. When that address belongs to
//! Cloudflare, Cloudflare's own `CF-Connecting-IP` names the client. Anyone could write either
//! header themselves, so the first is only believed from a private address, where a reverse proxy
//! stands, or a trusted proxy, and the second only from a trusted proxy. In a request a
//! Cloudflare Worker sends, the second does not name a client, so it is not read there.

use std::net::IpAddr;
use std::sync::Once;

use anyhow::{Context as _, Result};
use axum::http::HeaderMap;

/// Cloudflare's ranges, as https://www.cloudflare.com/ips lists them. `TRUSTED_PROXIES` replaces
/// them for a server behind another proxy.
const CLOUDFLARE: [&str; 22] = [
    "173.245.48.0/20",
    "103.21.244.0/22",
    "103.22.200.0/22",
    "103.31.4.0/22",
    "141.101.64.0/18",
    "108.162.192.0/18",
    "190.93.240.0/20",
    "188.114.96.0/20",
    "197.234.240.0/22",
    "198.41.128.0/17",
    "162.158.0.0/15",
    "104.16.0.0/13",
    "104.24.0.0/14",
    "172.64.0.0/13",
    "131.0.72.0/22",
    "2400:cb00::/32",
    "2606:4700::/32",
    "2803:f800::/32",
    "2405:b500::/32",
    "2405:8100::/32",
    "2a06:98c0::/29",
    "2c0f:f248::/32",
];

/// The proxies whose word on the client's address is taken.
pub struct Trusted(Vec<(IpAddr, u8)>);

impl Trusted {
    /// Cloudflare's ranges, or the comma-separated ranges `TRUSTED_PROXIES` names instead. An
    /// empty `TRUSTED_PROXIES` trusts no proxy.
    pub fn from_env() -> Result<Self> {
        let ranges = match std::env::var("TRUSTED_PROXIES") {
            Ok(listed) => listed
                .split(',')
                .map(str::trim)
                .filter(|range| !range.is_empty())
                .map(range)
                .collect::<Result<_>>()?,
            Err(_) => CLOUDFLARE.into_iter().map(range).collect::<Result<_>>()?,
        };
        Ok(Self(ranges))
    }

    fn contains(&self, ip: IpAddr) -> bool {
        self.0.iter().any(|&(base, bits)| within(ip, base, bits))
    }

    /// The client's address. The proxy in front of the server says in `X-Forwarded-For` where it
    /// was reached from, or `peer` is it when no proxy is in front. Only when that is a trusted
    /// proxy is its `CF-Connecting-IP` taken over it, unless a Worker sent the request.
    pub fn client(&self, headers: &HeaderMap, peer: IpAddr) -> IpAddr {
        let header = |name: &str| {
            let last = headers.get_all(name).iter().next_back();
            last.and_then(|value| value.to_str().ok())
        };
        let peer = peer.to_canonical();
        let forwarded = header("x-forwarded-for");
        let reached = match private(peer) || self.contains(peer) {
            true => forwarded
                .and_then(|forwarded| forwarded.rsplit(',').next()?.trim().parse().ok())
                .unwrap_or(peer)
                .to_canonical(),
            false => {
                if forwarded.is_some() {
                    static TOLD: Once = Once::new();
                    TOLD.call_once(|| {
                        tracing::warn!(
                            "ignoring X-Forwarded-For from a public address. If that is your \
                             reverse proxy, add its range to TRUSTED_PROXIES"
                        );
                    });
                }
                peer
            }
        };
        if !self.contains(reached) || headers.contains_key("cf-worker") {
            return reached;
        }
        header("cf-connecting-ip")
            .and_then(|ip| ip.trim().parse().ok())
            .unwrap_or(reached)
    }
}

/// Whether `ip` is an address of this machine or of a network around it, container networks and
/// tunnels included, which nobody on the internet can connect from.
fn private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [first, second, ..] = ip.octets();
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || (first == 100 && second & 0xc0 == 64)
        }
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

/// A range written as `address/bits`.
fn range(written: &str) -> Result<(IpAddr, u8)> {
    let (base, bits) = written
        .split_once('/')
        .with_context(|| format!("{written} is not a range"))?;
    let base: IpAddr = base
        .parse()
        .with_context(|| format!("cannot read {written}"))?;
    let bits: u8 = bits
        .parse()
        .with_context(|| format!("cannot read {written}"))?;
    let most = match base {
        IpAddr::V4(_) => 32,
        IpAddr::V6(_) => 128,
    };
    anyhow::ensure!(bits <= most, "{written} has too many bits");
    Ok((base, bits))
}

/// Whether `ip` lies in the range `base/bits`. Addresses of the other family never do.
fn within(ip: IpAddr, base: IpAddr, bits: u8) -> bool {
    match (ip, base) {
        (IpAddr::V4(ip), IpAddr::V4(base)) => {
            let mask = u32::MAX.checked_shl(32 - u32::from(bits)).unwrap_or(0);
            u32::from(ip) & mask == u32::from(base) & mask
        }
        (IpAddr::V6(ip), IpAddr::V6(base)) => {
            let mask = u128::MAX.checked_shl(128 - u32::from(bits)).unwrap_or(0);
            u128::from(ip) & mask == u128::from(base) & mask
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trusting(ranges: &[&str]) -> Trusted {
        Trusted(
            ranges
                .iter()
                .map(|written| range(written).unwrap())
                .collect(),
        )
    }

    fn client(trusted: &Trusted, peer: &str, headers: &[(&'static str, &str)]) -> String {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.append(*name, value.parse().unwrap());
        }
        trusted.client(&map, peer.parse().unwrap()).to_string()
    }

    const FORWARDED: &str = "x-forwarded-for";
    const CONNECTING: &str = "cf-connecting-ip";

    #[test]
    fn a_public_peer_cannot_name_another_address() {
        let trusted = trusting(&CLOUDFLARE);
        let headers = [(FORWARDED, "9.9.9.9"), (CONNECTING, "9.9.9.9")];
        assert_eq!(client(&trusted, "203.0.113.7", &headers), "203.0.113.7");
        assert_eq!(client(&trusted, "2001:db8::7", &headers), "2001:db8::7");
    }

    #[test]
    fn a_reverse_proxy_beside_the_server_names_the_client() {
        let trusted = trusting(&CLOUDFLARE);
        for peer in [
            "127.0.0.1",
            "172.18.0.2",
            "::ffff:10.0.0.3",
            "100.64.0.9",
            "fd00::2",
        ] {
            // the proxy adds its own word after whatever the client claimed
            let joined = [(FORWARDED, "9.9.9.9, 203.0.113.7")];
            let apart = [(FORWARDED, "9.9.9.9"), (FORWARDED, "203.0.113.7")];
            assert_eq!(client(&trusted, peer, &joined), "203.0.113.7", "{peer}");
            assert_eq!(client(&trusted, peer, &apart), "203.0.113.7", "{peer}");
        }
        assert_eq!(client(&trusted, "127.0.0.1", &[]), "127.0.0.1");
    }

    #[test]
    fn cloudflare_names_the_client_behind_a_reverse_proxy() {
        let trusted = trusting(&CLOUDFLARE);
        let through = [(FORWARDED, "104.16.0.1"), (CONNECTING, "203.0.113.7")];
        assert_eq!(client(&trusted, "172.18.0.2", &through), "203.0.113.7");
        let around = [(FORWARDED, "203.0.113.8"), (CONNECTING, "9.9.9.9")];
        assert_eq!(client(&trusted, "172.18.0.2", &around), "203.0.113.8");
        let worker = [through[0], through[1], ("cf-worker", "example.com")];
        assert_eq!(client(&trusted, "172.18.0.2", &worker), "104.16.0.1");
    }

    #[test]
    fn a_public_proxy_is_believed_once_it_is_listed() {
        let trusted = trusting(&["198.51.100.0/24"]);
        let headers = [(FORWARDED, "203.0.113.7")];
        assert_eq!(client(&trusted, "198.51.100.4", &headers), "203.0.113.7");
        assert_eq!(client(&trusted, "198.51.101.4", &headers), "198.51.101.4");
    }
}
