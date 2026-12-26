use crate::api::{ApiClient, ApiFailure};
use crate::auth::{self, Credentials, DEFAULT_SERVER, credentials_path, save_credentials};
use crate::cli::LoginArgs;
use crate::output;
use anyhow::{Context, Result, bail};
use shared::AuthResponse;

/// Work out which server to talk to: the flag, then the stored login, then localhost.
fn target(args: &LoginArgs) -> Result<Credentials> {
    let stored = auth::load_credentials().unwrap_or_default();
    let server = args
        .server
        .clone()
        .or_else(|| stored.server.clone())
        .unwrap_or_else(|| DEFAULT_SERVER.to_string());
    let server = server.trim_end_matches('/').to_string();
    let same_server = stored.server.as_deref() == Some(server.as_str());

    let ca_cert = match &args.ca_cert {
        Some(path) => Some(
            std::fs::read_to_string(path)
                .with_context(|| format!("Failed to read certificate {}", path.display()))?,
        ),
        // A pinned certificate only applies to the server it came from.
        None if same_server => stored.ca_cert,
        None => None,
    };

    Ok(Credentials {
        server: Some(server),
        token: None,
        username: None,
        accept_invalid_certs: if args.insecure { Some(true) } else { None },
        ca_cert,
    })
}

async fn authenticate(path: &str, args: LoginArgs) -> Result<AuthResponse> {
    if args.username.trim().is_empty() {
        bail!("Username cannot be empty.");
    }
    let mut creds = target(&args)?;
    let password = auth::read_password(args.password, "Password: ")?;

    let client = ApiClient::with_credentials(&creds)?;
    let body = shared::Credentials {
        username: args.username.trim().to_string(),
        password,
    };

    let response: AuthResponse = match client.post(path, &body).await {
        Ok(response) => response,
        // The server's own message ("Invalid username or password") says it all.
        Err(e) => match e.downcast::<ApiFailure>() {
            Ok(failure) => bail!("{}", failure.message),
            Err(other) => return Err(other),
        },
    };

    creds.token = Some(response.token.clone());
    creds.username = Some(response.username.clone());
    save_credentials(&creds)?;
    Ok(response)
}

pub async fn register(args: LoginArgs) -> Result<()> {
    output::info("Creating account…");
    let response = authenticate("/auth/register", args).await?;

    if response.is_admin {
        output::success(&format!(
            "Account '{}' created. You are the administrator of this server.",
            response.username
        ));
    } else {
        output::success(&format!("Account '{}' created.", response.username));
    }
    output::hint(&format!("Login saved to {}", credentials_path()?.display()));
    Ok(())
}

pub async fn login(args: LoginArgs) -> Result<()> {
    let response = authenticate("/auth/login", args).await?;
    output::success(&format!("Logged in as '{}'.", response.username));
    Ok(())
}

pub fn logout() -> Result<()> {
    auth::clear_token()?;
    output::success("Logged out.");
    Ok(())
}

pub async fn whoami() -> Result<()> {
    let client = ApiClient::from_login()?;
    let me: serde_json::Value = client.get("/auth/me").await?;

    let username = me["username"].as_str().unwrap_or("unknown");
    let role = if me["is_admin"].as_bool().unwrap_or(false) {
        "administrator"
    } else {
        "user"
    };
    output::info(&format!("{username} ({role}) on {}", client.server()));
    Ok(())
}
