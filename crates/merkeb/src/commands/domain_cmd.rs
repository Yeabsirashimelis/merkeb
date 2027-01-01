use crate::api::ApiClient;
use crate::config;
use crate::output;
use anyhow::Result;
use shared::{DomainChange, DomainRequest, DomainServer};

fn warn_without_proxy(state: &DomainChange) {
    if !state.proxy && !state.domains.is_empty() {
        output::warn("This app's server has no reverse proxy, so domains are not served yet.");
        output::hint(
            "Servers set up with `merkeb server add` have one. See the README for manual setups.",
        );
    }
}

/// Which of an app's servers a domain leads to, by the addresses its DNS
/// gives: the names of those it does, and the servers it does not.
fn reached<'a>(
    found: &[std::net::IpAddr],
    servers: &'a [DomainServer],
) -> (Vec<&'a str>, Vec<&'a DomainServer>) {
    let leads = |server: &&DomainServer| {
        server
            .address
            .as_deref()
            .and_then(|address| address.parse::<std::net::IpAddr>().ok())
            .is_some_and(|address| found.iter().any(|ip| ip.to_canonical() == address))
    };
    (
        servers
            .iter()
            .filter(leads)
            .map(|server| server.name.as_str())
            .collect(),
        servers.iter().filter(|server| !leads(server)).collect(),
    )
}

/// What is said of one domain of an app on several servers. `found` is
/// what its DNS gives from here, or `None` when it could not be asked.
fn coverage(
    domain: &str,
    found: Option<&[std::net::IpAddr]>,
    servers: &[DomainServer],
) -> Option<String> {
    if servers.len() < 2 {
        return None;
    }
    if domain.to_ascii_lowercase().ends_with(".sslip.io") {
        return Some(format!(
            "the automatic address of {}: it is down when that server is",
            servers[0].name
        ));
    }
    let Some(found) = found else {
        return Some("has no DNS record that can be read from here".to_string());
    };
    let (led, missing) = reached(found, servers);
    if led.is_empty() {
        return Some("leads to none of the app's servers".to_string());
    }
    if missing.is_empty() {
        return Some(format!(
            "leads to {}: it works while any of them is up",
            led.join(", ")
        ));
    }
    let wanted: Vec<String> = missing
        .iter()
        .map(|server| match &server.address {
            Some(address) => format!("{address} for {}", server.name),
            None => format!("the address of {}", server.name),
        })
        .collect();
    Some(format!(
        "leads to {} only: a DNS record with {} keeps it working when {} down",
        led.join(", "),
        wanted.join(" and "),
        match led.len() {
            1 => format!("{} is", led[0]),
            _ => "they are".to_string(),
        }
    ))
}

/// The addresses the DNS of a domain gives from this computer.
async fn looked_up(domain: &str) -> Option<Vec<std::net::IpAddr>> {
    let found: Vec<std::net::IpAddr> = tokio::net::lookup_host((domain, 443))
        .await
        .ok()?
        .map(|address| address.ip())
        .collect();
    (!found.is_empty()).then_some(found)
}

/// Say which servers of the app do not answer for its domains.
fn warn_of_silent_servers(state: &DomainChange) {
    for server in state.servers.iter().filter(|server| !server.answers) {
        output::warn(&format!(
            "The server '{}' does not answer for this app's domains: it runs an older merkeb, or has no reverse proxy. `merkeb server upgrade user@host` brings it up to date.",
            server.name
        ));
    }
}

pub async fn add(domain: Option<String>) -> Result<()> {
    let automatic = domain.is_none();
    let domain = domain.unwrap_or_else(|| "auto".to_string());
    let client = ApiClient::from_login()?;
    let app_id = config::load_config()?.require_id()?;

    let state: DomainChange = client
        .post(
            &format!("/apps/{app_id}/domains"),
            &DomainRequest { domain },
        )
        .await?;
    let added = state.domains.last().cloned().unwrap_or_default();
    output::success(&format!("{added} now points at this app."));
    if state.proxy && automatic {
        output::hint(&format!(
            "https://{added} works once the certificate is issued, usually within a minute."
        ));
    } else if state.proxy {
        output::hint(&format!(
            "Point the domain's DNS at the server. https://{added} works once the certificate is issued, usually within a minute."
        ));
    }
    // An app on several servers: each answers for the domain.
    if state.proxy && !automatic && state.servers.len() > 1 {
        output::info(&format!(
            "This app runs on {} servers, and each of them answers for {added}. With a DNS record for each, it goes on working while any of them is up:",
            state.servers.len()
        ));
        let width = state
            .servers
            .iter()
            .map(|server| server.name.len())
            .max()
            .unwrap_or(0);
        for server in &state.servers {
            output::hint(&format!(
                "  {:<width$}  {}",
                server.name,
                server.address.as_deref().unwrap_or("(address not known)")
            ));
        }
        output::hint("`merkeb domain list` shows which of them it leads to.");
    }
    warn_of_silent_servers(&state);
    warn_without_proxy(&state);
    Ok(())
}

pub async fn list() -> Result<()> {
    let client = ApiClient::from_login()?;
    let app_id = config::load_config()?.require_id()?;

    let state: DomainChange = client.get(&format!("/apps/{app_id}/domains")).await?;
    if state.domains.is_empty() {
        output::info("No domains attached.");
        output::hint(
            "Add one with `merkeb domain add app.example.com`, or run `merkeb domain add` for an automatic address.",
        );
        return Ok(());
    }
    let width = state
        .domains
        .iter()
        .map(|domain| domain.len())
        .max()
        .unwrap_or(0);
    for domain in &state.domains {
        // Of an app on several servers: which of them the name leads to.
        let found = match state.servers.len() > 1 {
            true => looked_up(domain).await,
            false => None,
        };
        match coverage(domain, found.as_deref(), &state.servers) {
            Some(said) => println!("  https://{domain:<width$}  {said}"),
            None => println!("  https://{domain}"),
        }
    }
    warn_of_silent_servers(&state);
    warn_without_proxy(&state);
    Ok(())
}

pub async fn remove(domain: String) -> Result<()> {
    let client = ApiClient::from_login()?;
    let app_id = config::load_config()?.require_id()?;

    let _: DomainChange = client
        .delete_json(&format!("/apps/{app_id}/domains/{}", domain.trim()))
        .await?;
    output::success(&format!("{} removed.", domain.trim()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn servers() -> Vec<DomainServer> {
        [("main", "203.0.113.10"), ("second", "2001:db8::7")]
            .iter()
            .map(|(name, address)| DomainServer {
                name: name.to_string(),
                address: Some(address.to_string()),
                answers: true,
            })
            .collect()
    }

    fn ips(all: &[&str]) -> Vec<std::net::IpAddr> {
        all.iter().map(|ip| ip.parse().unwrap()).collect()
    }

    #[test]
    fn it_is_said_which_servers_a_domain_leads_to() {
        let servers = servers();
        let said = |found: Option<&[&str]>| {
            coverage("shop.example.com", found.map(ips).as_deref(), &servers).unwrap()
        };
        assert_eq!(
            said(Some(&["203.0.113.10", "2001:db8::7"])),
            "leads to main, second: it works while any of them is up"
        );
        assert_eq!(
            said(Some(&["203.0.113.10"])),
            "leads to main only: a DNS record with 2001:db8::7 for second keeps it working when main is down"
        );
        assert_eq!(
            said(Some(&["2001:db8:0:0::7", "198.51.100.1"])),
            "leads to second only: a DNS record with 203.0.113.10 for main keeps it working when second is down"
        );
        assert_eq!(
            said(Some(&["198.51.100.1"])),
            "leads to none of the app's servers"
        );
        assert_eq!(said(None), "has no DNS record that can be read from here");
        // An automatic address names its server: nothing can be added to it.
        assert_eq!(
            coverage(
                "shop.203.0.113.10.sslip.io",
                Some(&ips(&["203.0.113.10"])),
                &servers
            )
            .unwrap(),
            "the automatic address of main: it is down when that server is"
        );
        // An app on one server: nothing to say.
        assert_eq!(
            coverage(
                "shop.example.com",
                Some(&ips(&["203.0.113.10"])),
                &servers[..1]
            ),
            None
        );
        assert_eq!(coverage("shop.example.com", None, &[]), None);

        // Three servers, one without a record and one whose address is not known.
        let mut three = servers;
        three.push(DomainServer {
            name: "third".to_string(),
            address: None,
            answers: true,
        });
        assert_eq!(
            coverage("shop.example.com", Some(&ips(&["203.0.113.10"])), &three).unwrap(),
            "leads to main only: a DNS record with 2001:db8::7 for second and the address of third keeps it working when main is down"
        );
        assert_eq!(
            coverage(
                "shop.example.com",
                Some(&ips(&["203.0.113.10", "2001:db8::7"])),
                &three
            )
            .unwrap(),
            "leads to main, second only: a DNS record with the address of third keeps it working when they are down"
        );
    }
}
