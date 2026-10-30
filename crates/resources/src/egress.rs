//! Egress policy for connection endpoints. A connection URL must be https unless the operator
//! set `allow_private_network`. Link-local (which holds the cloud metadata service), unspecified,
//! multicast and broadcast addresses are always refused; private, loopback and shared ranges are
//! refused unless `allow_private_network` is set. IPv6 transition ranges (6to4, Teredo,
//! IPv4-compatible, SIIT, local-use NAT64) and site-local are always refused; IPv4-mapped and
//! well-known NAT64 addresses are checked as the IPv4 address they carry.
//!
//! Hostnames are checked when a connection is opened, not when it is saved: the HTTP client
//! resolves through [`Pinned`], which checks every resolved address and hands only those
//! addresses to the connector. The checked address is the one connected to, so a DNS answer
//! that changes between check and connect (rebinding) cannot reach a refused address. An IP
//! literal skips resolution, so [`check_url`] checks literals itself.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use url::{Host, Url};

/// Why an address or URL was refused. Fixed text: safe to log and to show an operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused(pub &'static str);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Refused {}

/// AWS instance metadata over IPv6. Inside fc00::/7, but refused even on private networks.
const IMDS_V6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254);

pub fn check_addr(ip: IpAddr, allow_private: bool) -> Result<(), Refused> {
    match ip.to_canonical() {
        IpAddr::V4(v4) => check_v4(v4, allow_private),
        IpAddr::V6(v6) => check_v6(v6, allow_private),
    }
}

fn check_v4(ip: Ipv4Addr, allow_private: bool) -> Result<(), Refused> {
    let [a, b, ..] = ip.octets();
    if a == 0 || ip.is_link_local() || ip.is_multicast() || ip.is_broadcast() || a >= 240 {
        return Err(Refused("address is link-local, unspecified or reserved"));
    }
    let shared = a == 100 && (64..128).contains(&b);
    if !allow_private && (ip.is_private() || ip.is_loopback() || shared) {
        return Err(Refused("address is private or loopback"));
    }
    Ok(())
}

fn check_v6(ip: Ipv6Addr, allow_private: bool) -> Result<(), Refused> {
    if ip.is_unspecified() || ip.is_unicast_link_local() || ip.is_multicast() || ip == IMDS_V6 {
        return Err(Refused("address is link-local, unspecified or reserved"));
    }
    let s = ip.segments();
    // Transition and deprecated ranges that tunnel or translate to an address this check would
    // not see: refused outright rather than decoded.
    let transition = s[0] == 0x2002 // 6to4, 2002::/16
        || (s[0] == 0x2001 && s[1] == 0) // Teredo, 2001::/32
        || (s[..6] == [0; 6] && !ip.is_loopback()) // IPv4-compatible, ::/96
        || s[..6] == [0, 0, 0, 0, 0xffff, 0] // SIIT IPv4-translated, ::ffff:0:0:0/96
        || s[..3] == [0x64, 0xff9b, 1] // local-use NAT64, 64:ff9b:1::/48
        || s[0] & 0xffc0 == 0xfec0; // site-local, fec0::/10
    if transition {
        return Err(Refused("address is a transition or deprecated IPv6 range"));
    }
    // NAT64 (64:ff9b::/96) carries an IPv4 address that the gateway connects to.
    if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        let [a, b, c, d] = ip.octets()[12..] else {
            return Err(Refused("address is malformed"));
        };
        return check_v4(Ipv4Addr::new(a, b, c, d), allow_private);
    }
    if !allow_private && (ip.is_loopback() || ip.is_unique_local()) {
        return Err(Refused("address is private or loopback"));
    }
    Ok(())
}

/// Check a connection base URL as saved: scheme, no credentials, query or fragment, and any
/// IP literal host. Hostnames are checked again at connect time by [`Pinned`].
pub fn check_url(raw: &str, allow_private: bool) -> Result<Url, Refused> {
    let url = Url::parse(raw).map_err(|_| Refused("base_url must be an absolute URL"))?;
    match url.scheme() {
        "https" => {}
        "http" if allow_private => {}
        "http" => {
            return Err(Refused(
                "base_url must use https unless allow_private_network is set",
            ));
        }
        _ => return Err(Refused("base_url must be http or https")),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Refused("base_url must not contain credentials"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(Refused("base_url must not have a query or fragment"));
    }
    match url.host() {
        Some(Host::Ipv4(ip)) => check_addr(IpAddr::V4(ip), allow_private)?,
        Some(Host::Ipv6(ip)) => check_addr(IpAddr::V6(ip), allow_private)?,
        Some(Host::Domain(d)) if !d.is_empty() => {}
        _ => return Err(Refused("base_url needs a host")),
    }
    Ok(url)
}

/// DNS resolver that refuses the whole answer when any resolved address breaks the policy.
/// A mixed public and private answer is the shape of a rebinding attempt, so it fails closed.
pub struct Pinned {
    pub allow_private: bool,
}

impl reqwest::dns::Resolve for Pinned {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        let allow = self.allow_private;
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|_| Box::new(Refused("name did not resolve")))?
                .collect();
            if addrs.is_empty() {
                return Err(Box::new(Refused("name resolved to no addresses")) as _);
            }
            for a in &addrs {
                check_addr(a.ip(), allow).map_err(Box::new)?;
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().expect("test address")
    }

    #[test]
    fn always_refused_even_on_private_networks() {
        for a in [
            "169.254.169.254",
            "169.254.1.1",
            "0.0.0.0",
            "0.1.2.3",
            "255.255.255.255",
            "224.0.0.1",
            "::",
            "fe80::1",
            "ff02::1",
            "fd00:ec2::254",
            "::ffff:169.254.169.254",
            "64:ff9b::a9fe:a9fe",
            // Transition and deprecated ranges, whatever they embed.
            "2002:a9fe:a9fe::1",
            "2002:808:808::1",
            "2001:0:4136:e378:8000:63bf:3fff:fdd2",
            "::a9fe:a9fe",
            "::808:808",
            "::ffff:0:a9fe:a9fe",
            "64:ff9b:1::a9fe:a9fe",
            "fec0::1",
            "feff::1",
        ] {
            assert!(check_addr(ip(a), true).is_err(), "{a} must always be refused");
        }
    }

    #[test]
    fn private_ranges_need_the_flag() {
        for a in [
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "127.0.0.1",
            "100.64.0.1",
            "::1",
            "fd12::1",
            "::ffff:10.0.0.1",
            "64:ff9b::7f00:1",
        ] {
            assert!(check_addr(ip(a), false).is_err(), "{a} refused without the flag");
            assert!(check_addr(ip(a), true).is_ok(), "{a} allowed with the flag");
        }
        for a in [
            "8.8.8.8",
            "2606:4700::1111",
            "2001:4860:4860::8888",
            "64:ff9b::808:808",
        ] {
            assert!(check_addr(ip(a), false).is_ok(), "{a} is public");
        }
    }

    #[tokio::test]
    async fn the_resolver_applies_the_policy_to_resolved_addresses() {
        use reqwest::dns::Resolve;
        let name = |s: &str| s.parse::<reqwest::dns::Name>().expect("name");
        let refused = Pinned { allow_private: false }.resolve(name("localhost")).await;
        assert!(refused.is_err(), "localhost resolves to loopback");
        let allowed = Pinned { allow_private: true }
            .resolve(name("localhost"))
            .await
            .expect("allowed with the flag");
        assert!(allowed.into_iter().all(|a| a.ip().is_loopback()));
    }

    #[test]
    fn urls_need_https_and_a_permitted_literal() {
        assert!(check_url("https://api.example.com/v1", false).is_ok());
        assert!(check_url("http://api.example.com/v1", false).is_err());
        assert!(check_url("http://127.0.0.1:11434/v1", true).is_ok());
        assert!(check_url("https://127.0.0.1/v1", false).is_err());
        assert!(check_url("https://[::1]/v1", false).is_err());
        assert!(check_url("https://169.254.169.254/latest", true).is_err());
        assert!(check_url("https://[fd00:ec2::254]/", true).is_err());
        assert!(check_url("https://user:pw@api.example.com/", false).is_err());
        assert!(check_url("https://api.example.com/v1?x=1", false).is_err());
        assert!(check_url("ftp://api.example.com/", true).is_err());
    }
}
