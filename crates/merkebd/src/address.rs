//! Working addresses for apps that have no domain of their own.
//!
//! A new app gets `<app>.<server ip>.sslip.io` (an IPv6 address is written
//! with dashes for its colons). sslip.io is a public DNS
//! service that answers any such name with the address written inside it, so
//! the name needs no DNS setup and Caddy can obtain a certificate for it.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// The DNS zone that resolves `<anything>.<ipv4>.<zone>` to that address.
pub const ZONE: &str = "sslip.io";

/// `ip` as an address the internet can reach, if it is one.
pub fn public_ipv4(ip: IpAddr) -> Option<Ipv4Addr> {
    let IpAddr::V4(v4) = ip.to_canonical() else {
        return None;
    };
    let [a, b, ..] = v4.octets();
    let carrier_nat = a == 100 && (64..128).contains(&b);
    let reachable = !(v4.is_private()
        || v4.is_loopback()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_documentation()
        || carrier_nat);
    reachable.then_some(v4)
}

/// The address a request came from. What its headers claim counts only
/// behind a reverse proxy, where every request comes from the proxy: the
/// last address in `X-Forwarded-For` is then the one the proxy saw.
pub fn client(request: &actix_web::HttpRequest, config: &crate::config::Config) -> Option<IpAddr> {
    let peer = request.peer_addr().map(|address| address.ip());
    if !config.behind_proxy {
        return peer;
    }
    request
        .headers()
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
        .and_then(|list| list.rsplit(',').next())
        .and_then(|last| last.trim().parse().ok())
        .or(peer)
}

/// `ip` as an IPv6 address the internet can reach, if it is one.
pub fn public_ipv6(ip: IpAddr) -> Option<Ipv6Addr> {
    let IpAddr::V6(v6) = ip.to_canonical() else {
        return None;
    };
    let first = v6.segments()[0];
    // Global unicast, without the range kept for examples.
    let global = first & 0xe000 == 0x2000;
    let documentation = first == 0x2001 && v6.segments()[1] == 0x0db8;
    (global && !documentation).then_some(v6)
}

/// `ip` as text, when the internet can reach it.
fn public(ip: IpAddr) -> Option<String> {
    public_ipv4(ip)
        .map(|v4| v4.to_string())
        .or_else(|| public_ipv6(ip).map(|v6| v6.to_string()))
}

/// The public address of the machine an agent reported from.
///
/// An agent on another machine is known by the address it connected from.
/// One on the same machine connects over loopback, so it has the address
/// clients use for this server (`public_host`).
pub async fn agent_address(peer: Option<IpAddr>, public_host: Option<&str>) -> Option<String> {
    match peer {
        Some(ip) if !ip.to_canonical().is_loopback() => public(ip),
        _ => resolve(public_host?).await,
    }
}

/// Where another server finds the one that connected from `peer`: there,
/// private network or not. One on this machine connects over loopback,
/// which is no address for anybody else.
pub fn between_servers(peer: Option<IpAddr>) -> Option<String> {
    let ip = peer?.to_canonical();
    (!ip.is_loopback() && !ip.is_unspecified()).then(|| ip.to_string())
}

/// Turn a host name or address into a public address, IPv4 when it has
/// both.
async fn resolve(host: &str) -> Option<String> {
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        return public(ip);
    }
    let found: Vec<IpAddr> = tokio::net::lookup_host((host, 0))
        .await
        .ok()?
        .map(|address| address.ip())
        .collect();
    found
        .iter()
        .find_map(|ip| public_ipv4(*ip).map(|v4| v4.to_string()))
        .or_else(|| found.iter().find_map(|ip| public(*ip)))
}

/// Whether the DNS record of `domain` leads to the server at `ip`.
pub async fn points_at(domain: &str, ip: &str) -> bool {
    let Ok(wanted) = ip.parse::<IpAddr>() else {
        return false;
    };
    match tokio::net::lookup_host((domain, 0)).await {
        Ok(mut found) => found.any(|address| address.ip().to_canonical() == wanted),
        Err(_) => false,
    }
}

/// Whether a domain is one of the automatic addresses, which name the
/// server they lead to.
pub fn is_automatic(domain: &str) -> bool {
    domain.to_ascii_lowercase().ends_with(&format!(".{ZONE}"))
}

/// How an address is written inside a name of the zone.
pub fn label(ip: &str) -> String {
    ip.replace(':', "-")
}

/// The address offered to an app named `app` on the server at `ip`.
/// `attempt` 0 is the plain name; later attempts add a number for when the
/// name is already taken by another user's app.
pub fn automatic_domain(app: &str, ip: &str, attempt: u32) -> String {
    let mut label: String = app
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    label = label.trim_matches('-').to_string();
    if label.is_empty() {
        label = "app".to_string();
    }
    if attempt > 0 {
        label = format!("{label}-{}", attempt + 1);
    }
    format!("{label}.{}.{ZONE}", self::label(ip))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn only_internet_addresses_count_as_public() {
        assert_eq!(
            public_ipv4(ip("9.205.251.88")),
            Some(Ipv4Addr::new(9, 205, 251, 88))
        );
        assert_eq!(
            public_ipv4(ip("::ffff:9.205.251.88")),
            Some(Ipv4Addr::new(9, 205, 251, 88))
        );
        for private in [
            "10.0.0.4",
            "192.168.1.20",
            "172.20.0.2",
            "127.0.0.1",
            "169.254.1.1",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "2001:db8::1",
        ] {
            assert_eq!(public_ipv4(ip(private)), None, "{private}");
        }
    }

    #[tokio::test]
    async fn a_server_with_only_ipv6_gets_addresses_too() {
        assert_eq!(
            agent_address(Some(ip("2a01:4f8:c17:b8f::2")), None).await,
            Some("2a01:4f8:c17:b8f::2".to_string())
        );
        // Not reachable from the internet: local, private, for examples.
        for private in ["fe80::1", "fd00::1", "2001:db8::1", "::1"] {
            assert_eq!(
                agent_address(Some(ip(private)), None).await,
                None,
                "{private}"
            );
        }
        assert_eq!(
            automatic_domain("shop", "2a01:4f8:c17:b8f::2", 0),
            "shop.2a01-4f8-c17-b8f--2.sslip.io"
        );
        assert_eq!(
            agent_address(Some(ip("127.0.0.1")), Some("[2a01:4f8::1]")).await,
            Some("2a01:4f8::1".to_string())
        );
        assert!(points_at("127.0.0.1", "127.0.0.1").await);
        assert!(!points_at("127.0.0.1", "9.9.9.9").await);
    }

    #[tokio::test]
    async fn a_local_agent_takes_the_address_of_this_server() {
        assert_eq!(
            agent_address(Some(ip("127.0.0.1")), Some("9.205.251.88")).await,
            Some("9.205.251.88".to_string())
        );
        assert_eq!(agent_address(Some(ip("127.0.0.1")), None).await, None);
        assert_eq!(
            agent_address(Some(ip("127.0.0.1")), Some("10.0.0.4")).await,
            None
        );
    }

    #[tokio::test]
    async fn a_remote_agent_is_known_by_where_it_connects_from() {
        assert_eq!(
            agent_address(Some(ip("20.1.2.3")), Some("9.205.251.88")).await,
            Some("20.1.2.3".to_string())
        );
        // Behind the same private network: no public address to offer.
        assert_eq!(
            agent_address(Some(ip("10.0.0.7")), Some("9.205.251.88")).await,
            None
        );
    }

    #[test]
    fn automatic_domains_are_valid_host_names() {
        assert_eq!(
            automatic_domain("shop", "9.205.251.88", 0),
            "shop.9.205.251.88.sslip.io"
        );
        assert_eq!(
            automatic_domain("My_App", "1.2.3.4", 0),
            "my-app.1.2.3.4.sslip.io"
        );
        assert_eq!(
            automatic_domain("shop", "1.2.3.4", 1),
            "shop-2.1.2.3.4.sslip.io"
        );
        assert_eq!(automatic_domain("__", "1.2.3.4", 0), "app.1.2.3.4.sslip.io");
    }
}
