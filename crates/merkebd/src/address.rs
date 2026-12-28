//! Working addresses for apps that have no domain of their own.
//!
//! A new app gets `<app>.<server ip>.sslip.io`. sslip.io is a public DNS
//! service that answers any such name with the address written inside it, so
//! the name needs no DNS setup and Caddy can obtain a certificate for it.

use std::net::{IpAddr, Ipv4Addr};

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

/// The public address of the machine an agent reported from.
///
/// An agent on another machine is known by the address it connected from.
/// One on the same machine connects over loopback, so it has the address
/// clients use for this server (`public_host`).
pub async fn agent_address(peer: Option<IpAddr>, public_host: Option<&str>) -> Option<String> {
    match peer {
        Some(ip) if !ip.to_canonical().is_loopback() => public_ipv4(ip).map(|ip| ip.to_string()),
        _ => resolve(public_host?).await.map(|ip| ip.to_string()),
    }
}

/// Turn a host name or address into a public IPv4 address.
async fn resolve(host: &str) -> Option<Ipv4Addr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return public_ipv4(ip);
    }
    tokio::net::lookup_host((host, 0))
        .await
        .ok()?
        .find_map(|address| public_ipv4(address.ip()))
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
    format!("{label}.{ip}.{ZONE}")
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
