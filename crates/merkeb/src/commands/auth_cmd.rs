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
        issued_at: None,
    })
}

async fn authenticate(path: &str, args: LoginArgs) -> Result<AuthResponse> {
    if args.username.trim().is_empty() {
        bail!("Username cannot be empty.");
    }
    let mut creds = target(&args)?;
    let password = if path == "/auth/register" {
        auth::read_new_password(args.password, "Choose a password (8+ characters): ")?
    } else {
        auth::read_password(args.password, "Password: ")?
    };

    let mut client = ApiClient::with_credentials(&creds)?;
    if let Some(token) = &args.setup_token {
        client = client.with_header(shared::SETUP_TOKEN_HEADER, token.trim());
    }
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
    creds.issued_at = Some(auth::now_secs());
    save_credentials(&creds)?;
    if creds.accept_invalid_certs == Some(true) {
        output::warn(
            "Logged in with --insecure: the server's certificate is not checked, now or by later commands, until you log in again without it.",
        );
    }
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

pub async fn logout(everywhere: bool) -> Result<()> {
    if everywhere {
        let client = ApiClient::from_login()?;
        let _: serde_json::Value = client.post_empty("/auth/logout-everywhere").await?;
        auth::clear_token()?;
        output::success("Logged out, here and on every other computer.");
        output::hint("Access tokens are separate: see `merkeb token list`.");
        return Ok(());
    }
    auth::clear_token()?;
    output::success("Logged out.");
    Ok(())
}

/// `merkeb password` — change one's own password.
pub async fn password() -> Result<()> {
    let mut creds = auth::require_login()?;
    let client = ApiClient::with_credentials(&creds)?;
    let current = auth::read_password(None, "Current password: ")?;
    let new = auth::read_new_password(None, "New password (8+ characters): ")?;
    let response: AuthResponse = match client
        .post("/auth/password", &shared::PasswordChange { current, new })
        .await
    {
        Ok(response) => response,
        Err(e) => match e.downcast::<ApiFailure>() {
            Ok(failure) => bail!("{}", failure.message),
            Err(other) => return Err(other),
        },
    };
    // The change ended every login, this one included: keep the new one.
    creds.token = Some(response.token);
    creds.issued_at = Some(auth::now_secs());
    save_credentials(&creds)?;
    output::success(
        "Password changed. Other computers logged in to this account have to log in again.",
    );
    Ok(())
}

/// Trade a login that is a day old for a new one, so that using merkeb
/// keeps one logged in. Any failure is left for the command itself to report.
pub async fn renew_login() {
    let Some(mut creds) = auth::renewal_due() else {
        return;
    };
    let Ok(client) = ApiClient::with_credentials(&creds) else {
        return;
    };
    if let Ok(response) = client.post_empty::<AuthResponse>("/auth/refresh").await {
        creds.token = Some(response.token);
        creds.issued_at = Some(auth::now_secs());
        let _ = save_credentials(&creds);
    }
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
