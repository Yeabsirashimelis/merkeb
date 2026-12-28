//! `merkeb token …` — access tokens for scripts and CI.

use crate::api::ApiClient;
use crate::output;
use anyhow::Result;
use shared::{CreateToken, NewToken, TokenInfo};

pub async fn create(name: String) -> Result<()> {
    let client = ApiClient::from_login()?;
    let created: NewToken = client.post("/auth/tokens", &CreateToken { name }).await?;

    output::success(&format!("Access token '{}' created.", created.name));
    println!();
    println!("  {}", created.token);
    println!();
    output::warn("It is shown this once. Store it now, as a secret of your CI.");
    output::hint("A script uses it through two variables:");
    output::hint(&format!("  MERKEB_SERVER={}", client.server()));
    output::hint("  MERKEB_TOKEN=<the token>");
    output::hint(
        "With a self-signed certificate, also MERKEB_CA_CERT=<path of the server's certificate>.",
    );
    output::hint(&format!(
        "It does not expire. Take it back with `merkeb token remove {}`.",
        created.name
    ));
    Ok(())
}

pub async fn list() -> Result<()> {
    let client = ApiClient::from_login()?;
    let tokens: Vec<TokenInfo> = client.get("/auth/tokens").await?;
    if tokens.is_empty() {
        output::info("You have no access tokens.");
        output::hint("Create one for a script or CI with `merkeb token create <name>`.");
        return Ok(());
    }
    let width = tokens
        .iter()
        .map(|token| token.name.len())
        .max()
        .unwrap_or(4)
        .max(4);
    println!(
        "  {:<width$}  {:<17} LAST USED (UTC)",
        "NAME", "CREATED (UTC)"
    );
    for token in tokens {
        println!(
            "  {:<width$}  {:<17} {}",
            token.name,
            token.created_at.format("%Y-%m-%d %H:%M"),
            token
                .last_used_at
                .map(|at| at.format("%Y-%m-%d %H:%M").to_string())
                .unwrap_or_else(|| "never".to_string())
        );
    }
    Ok(())
}

pub async fn remove(name: String) -> Result<()> {
    let client = ApiClient::from_login()?;
    client.delete(&format!("/auth/tokens/{name}")).await?;
    output::success(&format!(
        "Access token '{name}' removed. Whatever used it can no longer log in."
    ));
    Ok(())
}
