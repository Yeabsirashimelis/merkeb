use crate::api::ApiClient;
use crate::config;
use crate::output;
use anyhow::Result;
use shared::{DomainChange, DomainRequest};

fn warn_without_proxy(state: &DomainChange) {
    if !state.proxy && !state.domains.is_empty() {
        output::warn("This app's server has no reverse proxy, so domains are not served yet.");
        output::hint(
            "Servers set up with `merkeb server add` have one. See the README for manual setups.",
        );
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
    for domain in &state.domains {
        println!("  https://{domain}");
    }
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
