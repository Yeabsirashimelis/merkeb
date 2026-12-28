//! Setting up servers over SSH: `merkeb setup`, `merkeb server add` and
//! `merkeb server upgrade`.

use crate::api::{ApiClient, ApiFailure};
use crate::auth::{self, Credentials, save_credentials};
use crate::cli::{InstallArgs, SetupArgs, SshArgs};
use crate::output;
use crate::releases;
use crate::ssh::{Remote, RemoteInfo, section, shell_quote, url_host};
use anyhow::{Context, Result, bail};
use reqwest::StatusCode;
use shared::{AgentStatus, AuthResponse, CreateServer, ServerInfo, ServerKey};
use std::io::Write;
use std::time::{Duration, Instant};

const INSTALL_SCRIPT: &str = include_str!("../../../../scripts/server-install.sh");

fn remote_of(args: &InstallArgs) -> Remote {
    Remote {
        target: args.target.clone(),
        port: args.ssh_port,
        identity: args.identity.clone(),
    }
}

/// Connect and make sure the machine is one the installer supports.
fn connect(remote: &Remote) -> Result<RemoteInfo> {
    output::info(&format!("Connecting to {}…", remote.target));
    let info = remote.inspect()?;
    if info.os != "Linux" {
        bail!(
            "{} runs {}, but the installer supports Linux servers only. See the README for running the agent by hand.",
            remote.target,
            info.os
        );
    }
    releases::asset_name(&info.os, &info.arch)?;
    Ok(info)
}

/// Settings that tell the install script where its binaries come from:
/// uploaded from `--from`, or downloaded from the release of this version.
async fn binary_source(
    remote: &Remote,
    info: &RemoteInfo,
    args: &InstallArgs,
    names: &[&str],
) -> Result<Vec<(&'static str, String)>> {
    let Some(dir) = &args.from else {
        let asset = releases::asset_name(&info.os, &info.arch)?;
        let url = releases::versioned_url(&asset);
        // The server checks what it downloads against the checksum this
        // computer read, so a download damaged on its way there is caught.
        let checksum = release_checksum(&url).await?;
        return Ok(vec![("DOWNLOAD_URL", url), ("DOWNLOAD_SHA256", checksum)]);
    };

    let upload_dir = format!("/tmp/merkeb-{}", uuid::Uuid::new_v4().simple());
    remote.run(&format!("mkdir -p {upload_dir} && chmod 700 {upload_dir}"))?;
    for name in names {
        let local = dir.join(name);
        if !local.is_file() {
            bail!(
                "{} not found. --from must point at a directory with Linux builds of {}.",
                local.display(),
                names.join(" and ")
            );
        }
        output::info(&format!("Uploading {name}…"));
        remote.put(&local, &format!("{upload_dir}/{name}"))?;
    }
    Ok(vec![("BIN_DIR", upload_dir)])
}

/// The published SHA-256 of a release archive.
async fn release_checksum(url: &str) -> Result<String> {
    let checksum_url = format!("{url}.sha256");
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        .user_agent(format!("merkeb/{}", releases::VERSION))
        .build()?;
    let response = http.get(&checksum_url).send().await.map_err(|_| {
        anyhow::anyhow!("Could not reach {checksum_url}. Check your internet connection.")
    })?;
    if response.status() == StatusCode::NOT_FOUND {
        bail!(
            "merkeb {} has no published release to install from ({checksum_url} does not exist). Use a released version of the CLI, or pass builds of your own with --from.",
            releases::VERSION
        );
    }
    if !response.status().is_success() {
        bail!("{checksum_url} answered {}", response.status());
    }
    releases::checksum_in(&response.text().await?)
        .with_context(|| format!("{checksum_url} is not a checksum"))
}

/// Put the settings in front of the install script and run it.
fn run_install(remote: &Remote, info: &RemoteInfo, settings: &[(&str, String)]) -> Result<String> {
    let mut script = String::new();
    for (name, value) in settings {
        script.push_str(&format!("export {name}={}\n", shell_quote(value)));
    }
    script.push_str(INSTALL_SCRIPT);
    remote.script_as_root(&script, info)
}

fn prompt(question: &str) -> Result<String> {
    print!("{question}");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    let answer = answer.trim().to_string();
    if answer.is_empty() {
        bail!("Nothing entered.");
    }
    Ok(answer)
}

/// The address an agent uses when it runs on the control server's own
/// machine: the same port, on the loopback address. `None` when `host` is
/// another machine.
fn local_control_url(control: &str, host: &str) -> Option<String> {
    let url = reqwest::Url::parse(control).ok()?;
    let control_host = url.host_str()?.trim_matches(|c| c == '[' || c == ']');
    if !control_host.eq_ignore_ascii_case(host) {
        return None;
    }
    let port = url.port_or_known_default()?;
    Some(format!("{}://127.0.0.1:{port}", url.scheme()))
}

fn is_local(url: &str) -> bool {
    ["//localhost", "//127.0.0.1", "//[::1]"]
        .iter()
        .any(|local| url.contains(local))
}

/// Register the server, or issue a new key when it already exists and the
/// caller asked to install again.
async fn server_key(client: &ApiClient, name: &str, reinstall: bool) -> Result<ServerKey> {
    let created = client
        .post::<_, ServerKey>(
            "/servers",
            &CreateServer {
                name: name.to_string(),
            },
        )
        .await;
    match created {
        Ok(key) => Ok(key),
        Err(e) => {
            let conflict = e
                .downcast_ref::<ApiFailure>()
                .is_some_and(|f| f.status == StatusCode::CONFLICT);
            if conflict && reinstall {
                client.post_empty(&format!("/servers/{name}/key")).await
            } else if conflict {
                bail!(
                    "A server named '{name}' already exists. Use another name, or --reinstall to set it up again with a new key."
                )
            } else {
                Err(e)
            }
        }
    }
}

async fn wait_online(client: &ApiClient, name: &str) -> Result<bool> {
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let servers: Vec<ServerInfo> = client.get("/servers").await?;
        if servers
            .iter()
            .any(|s| s.name == name && s.status == AgentStatus::ONLINE)
        {
            return Ok(true);
        }
        if Instant::now() > deadline {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_millis(700)).await;
    }
}

fn report_online(online: bool, name: &str, remote: &Remote) {
    if online {
        output::success(&format!("Server '{name}' is online and ready for apps."));
    } else {
        output::warn(&format!(
            "The agent was installed, but '{name}' has not connected yet."
        ));
        output::hint(&format!(
            "Check it with: ssh {} journalctl -u merkeb-agent -n 30",
            remote.target
        ));
    }
}

/// `merkeb setup user@host` — turn a fresh Linux machine into a complete
/// merkeb installation: control server, agent, proxy, admin account.
pub async fn setup(args: SetupArgs) -> Result<()> {
    let remote = remote_of(&args.install);
    let info = connect(&remote)?;
    let address = args.address.clone().unwrap_or_else(|| remote.address());

    let restoring = args.restore.is_some() || args.restore_offsite;
    if let Some(file) = &args.restore
        && !file.is_file()
    {
        bail!("{} not found.", file.display());
    }

    // Asked before anything is installed: a password the server would
    // refuse is found out now, not after minutes of installing.
    let username = match args.username.clone() {
        Some(username) => username,
        None if restoring => prompt("Administrator username on the server being brought back: ")?,
        None => prompt("Choose an administrator username: ")?,
    };
    let username = username.trim().to_string();
    if username.is_empty()
        || username.len() > 64
        || !username
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!("A username is 1 to 64 letters, digits, '-', '_' and '.'.");
    }
    let password = if restoring {
        auth::read_password(args.password.clone(), "Its password: ")?
    } else {
        auth::read_new_password(args.password.clone(), "Choose a password (8+ characters): ")?
    };
    let restore = restore_settings(&remote, &args)?;

    // 1. The control server.
    output::info("Installing the control server…");
    let mut settings = binary_source(&remote, &info, &args.install, &["merkebd"]).await?;
    settings.extend(restore);
    settings.push(("ROLE", "control".to_string()));
    settings.push(("PUBLIC_HOST", address.clone()));
    settings.push(("API_PORT", args.api_port.to_string()));
    let installed = run_install(&remote, &info, &settings)?;
    let certificate =
        section(&installed, "CERTIFICATE").context("The server did not return its certificate")?;
    let setup_token = section(&installed, "SETUP-TOKEN").unwrap_or_default();

    // 2. An account on it, from this machine, over the pinned certificate.
    let server_url = format!("https://{}:{}", url_host(&address), args.api_port);
    let mut creds = Credentials {
        server: Some(server_url.clone()),
        ca_cert: Some(certificate.clone()),
        ..Credentials::default()
    };
    let client = ApiClient::with_credentials(&creds)?
        .with_header(shared::SETUP_TOKEN_HEADER, setup_token.trim());
    if let Err(e) = reach(&client).await {
        let cert_path = auth::merkeb_home()?.join("server.crt");
        std::fs::create_dir_all(auth::merkeb_home()?)?;
        std::fs::write(&cert_path, &certificate)?;
        output::error(&format!("{e:#}"));
        output::hint(&format!(
            "The control server is installed but {server_url} is not reachable from here."
        ));
        output::hint(&format!(
            "Open port {} in the server's firewall, then run this command again.",
            args.api_port
        ));
        bail!("Setup is not complete.");
    }

    let login = shared::Credentials { username, password };
    let account: AuthResponse = match client.post("/auth/register", &login).await {
        Ok(account) => {
            output::success(&format!(
                "Administrator account '{}' created.",
                login.username
            ));
            account
        }
        // Set up before: the account exists, so log in with it instead.
        Err(e)
            if e.downcast_ref::<ApiFailure>().is_some_and(|f| {
                matches!(f.status, StatusCode::FORBIDDEN | StatusCode::CONFLICT)
            }) =>
        {
            match client.post("/auth/login", &login).await {
                Ok(account) => account,
                Err(login_error) if restoring => bail!(
                    "The server was brought back, but '{}' could not log in to it: {login_error:#}. Log in with `merkeb login --server {server_url}` as an administrator it had, then finish with `merkeb server add {} {} --reinstall`.",
                    login.username,
                    args.name,
                    remote.target
                ),
                Err(login_error) => bail!(
                    "This server was set up before and '{}' could not log in: {login_error:#}. Log in with the account it has, or reset its password with `merkeb server reset-password {} <username>`.",
                    login.username,
                    remote.target
                ),
            }
        }
        Err(e) => return Err(e),
    };
    creds.token = Some(account.token);
    creds.username = Some(account.username);
    creds.issued_at = Some(auth::now_secs());
    save_credentials(&creds)?;
    let client = ApiClient::with_credentials(&creds)?;

    // 3. The agent on the same machine, talking to merkebd locally.
    output::info("Installing the agent…");
    let key = server_key(&client, &args.name, true).await?;
    let mut settings = binary_source(&remote, &info, &args.install, &["merkeb-agent"]).await?;
    settings.push(("ROLE", "agent".to_string()));
    settings.push(("SERVER_URL", format!("https://127.0.0.1:{}", args.api_port)));
    settings.push(("API_KEY", key.api_key));
    settings.push(("CA_CERT", certificate));
    settings.push(("WITH_PROXY", proxy_setting(&args.install)));
    settings.push(("WITH_SWAP", swap_setting(&args.install)));
    email_setting(&args.install, &mut settings)?;
    run_install(&remote, &info, &settings)?;

    let online = wait_online(&client, &args.name).await?;
    report_online(online, &args.name, &remote);
    if !args.install.no_proxy {
        // The address people will use, which is not always the one SSH
        // was given.
        check_web_ports(&address).await;
    }
    println!();
    output::success(&format!("You are logged in to {server_url}."));
    if restoring {
        output::hint(
            "The apps are being started from the releases they ran, and the databases filled from their newest backups. `merkeb apps` and `merkeb db list` show how far that is.",
        );
        output::hint(
            "Apps with a domain of your own need its DNS record pointed at this server. Other servers of the old installation reach this one after `merkeb server add <name> user@host --reinstall`.",
        );
    } else {
        output::hint("Next: run `merkeb init` and `merkeb deploy` in a project directory.");
    }
    Ok(())
}

/// What the installer needs to put a snapshot back: the recovery key, and
/// either the uploaded file or where to fetch the newest copy from.
fn restore_settings(remote: &Remote, args: &SetupArgs) -> Result<Vec<(&'static str, String)>> {
    if args.restore.is_none() && !args.restore_offsite {
        return Ok(Vec::new());
    }
    let given = std::env::var("MERKEB_RECOVERY_KEY")
        .ok()
        .filter(|key| !key.trim().is_empty());
    let key: String = auth::read_password(given, "Recovery key: ")?
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    if key.len() != 64 || !key.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("The recovery key is 64 characters, digits and the letters a to f.");
    }
    let mut settings = vec![
        ("MERKEB_RECOVERY_KEY", key),
        ("RESTORE_SERVER", args.name.clone()),
    ];
    if let Some(file) = &args.restore {
        let upload_dir = format!("/tmp/merkeb-{}", uuid::Uuid::new_v4().simple());
        remote.run(&format!("mkdir -p {upload_dir} && chmod 700 {upload_dir}"))?;
        output::info("Uploading the snapshot…");
        remote.put(file, &format!("{upload_dir}/snapshot.mkb"))?;
        settings.push(("RESTORE_FILE", format!("{upload_dir}/snapshot.mkb")));
    } else {
        let secret = crate::commands::offsite_cmd::secret_key()?;
        settings.push(("RESTORE_OFFSITE", "yes".to_string()));
        settings.push((
            "MERKEB_OFFSITE_ENDPOINT",
            args.endpoint.clone().unwrap_or_default(),
        ));
        settings.push((
            "MERKEB_OFFSITE_BUCKET",
            args.bucket.clone().unwrap_or_default(),
        ));
        settings.push((
            "MERKEB_OFFSITE_REGION",
            args.region.clone().unwrap_or_default(),
        ));
        settings.push((
            "MERKEB_OFFSITE_PREFIX",
            args.prefix.clone().unwrap_or_default(),
        ));
        settings.push((
            "MERKEB_OFFSITE_ACCESS_KEY",
            args.access_key.clone().unwrap_or_default(),
        ));
        settings.push(("MERKEB_OFFSITE_SECRET_KEY", secret));
    }
    Ok(settings)
}

/// The address for the certificate authorities, when one was given.
fn email_setting(args: &InstallArgs, settings: &mut Vec<(&str, String)>) -> Result<()> {
    let Some(email) = args.email.as_deref().map(str::trim) else {
        return Ok(());
    };
    let plain = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-'))
    };
    match email.split_once('@') {
        Some((name, domain)) if plain(name) && plain(domain) && domain.contains('.') => {
            settings.push(("ACME_EMAIL", email.to_string()));
            Ok(())
        }
        _ => bail!("'{email}' is not an email address."),
    }
}

/// Say so when the web ports of a server that serves app addresses
/// cannot be reached: nothing on the server can tell.
async fn check_web_ports(host: &str) {
    let closed = crate::reach::closed_web_ports(host).await;
    if !closed.is_empty() {
        output::warn(&crate::reach::firewall_advice(host, &closed));
    }
}

fn proxy_setting(args: &InstallArgs) -> String {
    if args.no_proxy { "no" } else { "yes" }.to_string()
}

fn swap_setting(args: &InstallArgs) -> String {
    if args.no_swap { "no" } else { "yes" }.to_string()
}

async fn reach(client: &ApiClient) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match client.get::<serde_json::Value>("/health").await {
            Ok(_) => return Ok(()),
            Err(e) if Instant::now() > deadline => return Err(e),
            Err(_) => tokio::time::sleep(Duration::from_millis(700)).await,
        }
    }
}

/// `merkeb server add <name> user@host` — add another machine to run apps on.
pub async fn add_server(
    name: String,
    args: InstallArgs,
    server_url: Option<String>,
    reinstall: bool,
) -> Result<()> {
    let creds = auth::require_login()?;
    let client = ApiClient::with_credentials(&creds)?;
    let remote = remote_of(&args);
    let given = server_url.is_some();
    // On the machine the control server runs on, the agent talks to it
    // locally, as `merkeb setup` arranges it.
    let beside_control = local_control_url(client.server(), &remote.address());
    let server_url = server_url
        .or_else(|| beside_control.clone())
        .unwrap_or_else(|| client.server().to_string());

    if is_local(&server_url)
        && beside_control.is_none()
        && !is_local(&format!("//{}", remote.host()))
    {
        if given {
            bail!(
                "{server_url} is an address only the control server's own machine can reach, and {} is another machine. Pass the address it should use with --server-url.",
                remote.target
            );
        }
        bail!(
            "You are logged in to {server_url}, which another machine cannot reach. Pass the address servers should use with --server-url."
        );
    }

    let info = connect(&remote)?;
    let key = server_key(&client, &name, reinstall).await?;

    output::info("Installing the agent…");
    let mut settings = binary_source(&remote, &info, &args, &["merkeb-agent"]).await?;
    settings.push(("ROLE", "agent".to_string()));
    settings.push(("SERVER_URL", server_url));
    settings.push(("API_KEY", key.api_key));
    if let Some(certificate) = &creds.ca_cert {
        settings.push(("CA_CERT", certificate.clone()));
    }
    settings.push(("WITH_PROXY", proxy_setting(&args)));
    settings.push(("WITH_SWAP", swap_setting(&args)));
    email_setting(&args, &mut settings)?;
    run_install(&remote, &info, &settings)?;

    let online = wait_online(&client, &name).await?;
    report_online(online, &name, &remote);
    if !args.no_proxy {
        check_web_ports(&remote.address()).await;
    }
    if online {
        output::hint(&format!(
            "Deploy to it with `merkeb deploy --server {name}`."
        ));
    }
    Ok(())
}

/// `merkeb server upgrade user@host` — replace the merkeb programs on a
/// server with this CLI's version and restart them. Apps keep running.
pub async fn upgrade_server(args: InstallArgs) -> Result<()> {
    let remote = remote_of(&args);
    let info = connect(&remote)?;

    let installed = remote
        .run("ls /etc/systemd/system/merkebd.service /etc/systemd/system/merkeb-agent.service 2>/dev/null || true")?;
    let mut names = Vec::new();
    if installed.contains("merkebd.service") {
        names.push("merkebd");
    }
    if installed.contains("merkeb-agent.service") {
        names.push("merkeb-agent");
    }
    if names.is_empty() {
        bail!("merkeb is not installed on {}.", remote.target);
    }

    output::info(&format!(
        "Upgrading {} to {}…",
        names.join(" and "),
        releases::VERSION
    ));
    let mut settings = binary_source(&remote, &info, &args, &names).await?;
    settings.push(("ROLE", "upgrade".to_string()));
    settings.push(("WITH_SWAP", swap_setting(&args)));
    email_setting(&args, &mut settings)?;
    let said = run_install(&remote, &info, &settings)?;
    output::success(&format!("{} is upgraded.", remote.target));
    if said.contains("serves app domains") {
        check_web_ports(&remote.address()).await;
    }
    Ok(())
}

/// `merkeb server uninstall user@host` — take merkeb off a machine.
pub async fn uninstall(args: SshArgs, keep_data: bool, yes: bool) -> Result<()> {
    let remote = Remote {
        target: args.target,
        port: args.ssh_port,
        identity: args.identity,
    };
    let info = connect(&remote)?;
    let found = remote.run(
        "ls -d /etc/systemd/system/merkebd.service /etc/systemd/system/merkeb-agent.service /var/lib/merkeb /etc/merkeb 2>/dev/null || true",
    )?;
    if found.trim().is_empty() {
        bail!("merkeb is not installed on {}.", remote.target);
    }
    let control = found.contains("merkebd.service");
    let agent = found.contains("merkeb-agent.service");

    if !yes {
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() {
            bail!(
                "Uninstalling stops and removes everything merkeb runs on {}. Pass --yes to go ahead.",
                remote.target
            );
        }
        let mut goes = Vec::new();
        if agent {
            goes.push("every app that runs on it");
        }
        if control {
            goes.push("the control server, with its accounts and settings");
        }
        output::warn(&format!(
            "This stops and removes merkeb on {}: {}.",
            remote.target,
            if goes.is_empty() {
                "what is left of it".to_string()
            } else {
                goes.join(", and ")
            }
        ));
        if keep_data {
            output::hint(
                "The data stays: releases, backups, settings and the apps' databases (--keep-data).",
            );
        } else {
            output::warn(
                "The data goes too, and cannot be brought back: releases, files apps stored, backups kept on this machine, and the apps' PostgreSQL databases.",
            );
            output::hint(
                "To keep a copy first: `merkeb server backup` (the control server's data with the newest backup of every database). To leave the data where it is: --keep-data.",
            );
        }
        let answer = prompt("  Type the server's address to go ahead: ").unwrap_or_default();
        if answer != remote.target && answer != remote.address() {
            output::info("Nothing was removed.");
            return Ok(());
        }
    }

    output::info(&format!("Removing merkeb from {}…", remote.target));
    let settings = [
        ("ROLE", "uninstall".to_string()),
        (
            "KEEP_DATA",
            if keep_data { "yes" } else { "no" }.to_string(),
        ),
    ];
    // What it removes and what it leaves is shown as it goes.
    run_install(&remote, &info, &settings)?;
    output::success(&format!("merkeb is removed from {}.", remote.target));
    if agent && !control {
        output::hint(
            "The control server still lists this server and its apps. Forget them with `merkeb server remove <name> --force`.",
        );
    }
    if control {
        output::hint("This computer is still logged in to it: `merkeb logout` forgets the login.");
    }
    Ok(())
}

/// `merkeb server reset-password user@host <username>` — the way back in
/// for an administrator who lost their password. Being able to become root
/// on the control server is the proof of owning it.
pub async fn reset_password(args: SshArgs, username: String) -> Result<()> {
    let remote = Remote {
        target: args.target,
        port: args.ssh_port,
        identity: args.identity,
    };
    let info = connect(&remote)?;
    // Run the way the service runs: same user, same settings.
    let script = format!(
        r#"set -eu
[ -f /etc/systemd/system/merkebd.service ] || {{ echo "merkeb's control server is not installed on this machine" >&2; exit 1; }}
program="$(sed -n 's/^ExecStart=//p' /etc/systemd/system/merkebd.service | head -n 1)"
echo "-----MERKEB-PASSWORD-----"
systemd-run --quiet --wait --pipe --collect \
    -p User=merkeb -p EnvironmentFile=/etc/merkeb/merkebd.env \
    "$program" reset-password {}
echo "-----MERKEB-PASSWORD-END-----"
echo "-----MERKEB-DONE-----"
"#,
        shell_quote(&username)
    );
    let output = remote
        .script_as_root(&script, &info)
        .with_context(|| format!("Could not reset the password of '{username}'"))?;
    let answer = section(&output, "PASSWORD").unwrap_or_default();
    let password = answer
        .lines()
        .find_map(|line| line.split_once("': ").map(|(_, password)| password.trim()))
        .context("The server did not return a new password")?;
    output::success(&format!("'{username}' has a new password:"));
    println!();
    println!("  {password}");
    println!();
    output::hint(&format!(
        "Log in with `merkeb login -u {username}`, then choose your own with `merkeb password`."
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agent_beside_the_control_server_talks_to_it_locally() {
        assert_eq!(
            local_control_url("https://203.0.113.10:8443", "203.0.113.10").as_deref(),
            Some("https://127.0.0.1:8443")
        );
        assert_eq!(
            local_control_url("https://[2001:db8::1]:8443", "2001:db8::1").as_deref(),
            Some("https://127.0.0.1:8443")
        );
        assert_eq!(
            local_control_url("https://Example.com:8443", "example.com").as_deref(),
            Some("https://127.0.0.1:8443")
        );
        assert_eq!(
            local_control_url("https://203.0.113.10:8443", "203.0.113.11"),
            None
        );
    }
}
