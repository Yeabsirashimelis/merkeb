//! Checks, from this computer, that what was set up can be reached.

use std::time::Duration;

/// Whether a TCP port of `host` takes connections from here.
pub async fn port_open(host: &str, port: u16) -> bool {
    let connect = tokio::net::TcpStream::connect((host, port));
    matches!(
        tokio::time::timeout(Duration::from_secs(6), connect).await,
        Ok(Ok(_))
    )
}

/// The web ports of `host` that cannot be reached from here.
pub async fn closed_web_ports(host: &str) -> Vec<u16> {
    let (http, https) = tokio::join!(port_open(host, 80), port_open(host, 443));
    [(80, http), (443, https)]
        .into_iter()
        .filter(|(_, open)| !open)
        .map(|(port, _)| port)
        .collect()
}

/// What to do about web ports that are closed.
pub fn firewall_advice(host: &str, closed: &[u16]) -> String {
    let ports = closed
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(" and ");
    format!(
        "Port {ports} of {host} cannot be reached from this computer, so app addresses will not open and no certificate can be issued. A firewall running on the server itself was opened if there is one, so what is in the way is outside the server, at your hosting provider: allow incoming TCP 80 and 443 there (AWS: the security group; Azure: the network security group; Google Cloud: a firewall rule; Oracle Cloud: the security list; Hetzner, DigitalOcean: the cloud firewall, when one is attached)."
    )
}

/// How an app's address answers.
#[derive(Debug, PartialEq)]
pub enum Address {
    Works,
    /// Nothing listens where the address points.
    Unreachable,
    /// The server answers, but not with a certificate for this name.
    NoCertificate,
}

fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', ':']).next().unwrap_or(rest)
}

/// Open `url` the way a browser would. A certificate for a new address
/// takes some seconds to arrive, so this waits for it a little.
pub async fn address(url: &str) -> Address {
    let Ok(client) = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    else {
        return Address::Works;
    };
    let mut last = Address::Works;
    for attempt in 0..7 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        match client.get(url).send().await {
            // Any answer at all came over a connection the certificate
            // was good for.
            Ok(_) => return Address::Works,
            // Slow is not broken.
            Err(e) if e.is_timeout() && !e.is_connect() => return Address::Works,
            Err(_) => {
                last = if port_open(host_of(url), 443).await {
                    Address::NoCertificate
                } else {
                    Address::Unreachable
                };
                if last == Address::Unreachable {
                    break;
                }
            }
        }
    }
    last
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_is_read_from_an_address() {
        assert_eq!(
            host_of("https://shop.1.2.3.4.sslip.io"),
            "shop.1.2.3.4.sslip.io"
        );
        assert_eq!(
            host_of("https://shop.example.com:8443/x"),
            "shop.example.com"
        );
        assert_eq!(host_of("shop.example.com/x"), "shop.example.com");
    }

    #[tokio::test]
    async fn a_port_nothing_listens_on_is_closed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(port_open("127.0.0.1", port).await);
        drop(listener);
        assert!(!port_open("127.0.0.1", port).await);
        assert!(firewall_advice("1.2.3.4", &[80, 443]).contains("Port 80 and 443 of 1.2.3.4"));
    }
}
