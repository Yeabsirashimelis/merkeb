//! `merkeb github` — deploy on every push, through GitHub Actions.
//!
//! GitHub runs `merkeb deploy` itself on each push: a workflow file in the
//! repository says how, and an access token, kept as a secret of the
//! repository, lets it in. The server asks nothing of GitHub and is never
//! given the repository.

use crate::api::ApiClient;
use crate::config::{self, CONFIG_FILE};
use crate::{auth, output, project};
use anyhow::{Context, Result, bail};
use shared::{CreateToken, NewToken, TokenInfo};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The workflow, from the root of the repository.
const WORKFLOW: &str = ".github/workflows/merkeb.yml";
/// The repository secret that holds the access token.
const SECRET: &str = "MERKEB_TOKEN";
const INSTALLER: &str =
    "https://raw.githubusercontent.com/Yeabsirashimelis/merkeb/master/install.sh";

/// What git prints for a command run in `dir`, when the command worked.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// `owner/name` of the GitHub repository a remote address points at.
fn repository(remote: &str) -> Option<String> {
    let remote = remote.trim().trim_end_matches('/');
    let remote = remote.strip_suffix(".git").unwrap_or(remote);
    let path = if let Some((_, path)) = remote.split_once("github.com:") {
        path
    } else {
        remote.split_once("github.com/")?.1
    };
    let mut parts = path.split('/');
    let (owner, name) = (parts.next()?, parts.next()?);
    (!owner.is_empty() && !name.is_empty() && parts.next().is_none())
        .then(|| format!("{owner}/{name}"))
}

/// A name the server takes for the token of a repository.
fn token_name(repository: &str) -> String {
    let name = repository.rsplit('/').next().unwrap_or(repository);
    let mut cleaned: String = name
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    cleaned.truncate(40);
    format!("github-{cleaned}")
}

/// A string as YAML takes it whatever is in it.
fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The workflow that deploys the project in `dir` (from the root of the
/// repository, empty for the root itself) on every push to `branch`.
fn workflow(branch: &str, dir: &str, server: &str, certificate: Option<&str>) -> String {
    let mut text = format!(
        "# Written by `merkeb github`. Deploys this project to your merkeb server on\n\
         # every push to {branch}. Run `merkeb github` again to write it anew, and\n\
         # `merkeb github --remove` to stop.\n\
         name: Deploy\n\
         \n\
         on:\n\
         \x20 push:\n\
         \x20   branches: [{branch_quoted}]\n\
         \x20 # Also from the Actions page, by hand.\n\
         \x20 workflow_dispatch:\n\
         \n\
         # One deploy at a time: a second push waits for the first to finish.\n\
         concurrency:\n\
         \x20 group: merkeb-deploy\n\
         \x20 cancel-in-progress: false\n\
         \n\
         jobs:\n\
         \x20 deploy:\n\
         \x20   runs-on: ubuntu-latest\n\
         \x20   steps:\n\
         \x20     - uses: actions/checkout@v4\n\
         \x20     - name: Install merkeb\n\
         \x20       run: |\n\
         \x20         curl -fsSL {INSTALLER} | MERKEB_INSTALL_DIR=\"$RUNNER_TEMP/merkeb\" sh\n\
         \x20         echo \"$RUNNER_TEMP/merkeb\" >> \"$GITHUB_PATH\"\n\
         \x20     - name: Deploy\n",
        branch_quoted = quoted(branch),
    );
    if !dir.is_empty() {
        text.push_str(&format!("        working-directory: {}\n", quoted(dir)));
    }
    text.push_str(&format!(
        "        env:\n\
         \x20         MERKEB_SERVER: {}\n\
         \x20         MERKEB_TOKEN: ${{{{ secrets.{SECRET} }}}}\n",
        quoted(server)
    ));
    match certificate {
        Some(certificate) => {
            text.push_str(
                "          # The server's own certificate. merkeb talks to nothing that\n\
                 \x20         # shows another one. It is not a secret.\n\
                 \x20         SERVER_CERTIFICATE: |\n",
            );
            for line in certificate.lines().filter(|line| !line.trim().is_empty()) {
                text.push_str(&format!("            {}\n", line.trim()));
            }
            text.push_str(
                "        run: |\n\
                 \x20         printf '%s\\n' \"$SERVER_CERTIFICATE\" > \"$RUNNER_TEMP/merkeb-server.pem\"\n\
                 \x20         MERKEB_CA_CERT=\"$RUNNER_TEMP/merkeb-server.pem\" merkeb deploy\n",
            );
        }
        None => text.push_str("        run: merkeb deploy\n"),
    }
    text
}

/// Whether an address is one only this computer or its own network reaches.
fn out_of_reach(server: &str) -> bool {
    let rest = server.split_once("://").map_or(server, |(_, rest)| rest);
    let authority = rest.split('/').next().unwrap_or(rest);
    let host = match authority.strip_prefix('[') {
        Some(bracketed) => bracketed.split(']').next().unwrap_or(bracketed),
        None => authority.split(':').next().unwrap_or(authority),
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        Ok(std::net::IpAddr::V6(ip)) => ip.is_loopback(),
        Err(_) => false,
    }
}

/// Where a repository is and where in it this project lies.
struct Place {
    root: PathBuf,
    /// The project's directory from the root, with `/` between its parts
    /// and none at the ends; empty for the root.
    dir: String,
    repository: String,
}

fn place(here: &Path) -> Result<Place> {
    let Some(prefix) = git(here, &["rev-parse", "--show-prefix"]) else {
        bail!(
            "This directory is not in a git repository. `merkeb github` deploys what is pushed to GitHub: put the project there first."
        );
    };
    let dir = prefix.trim_matches('/').to_string();
    let mut root = here.to_path_buf();
    for _ in dir.split('/').filter(|part| !part.is_empty()) {
        root.pop();
    }
    let remote = git(here, &["remote", "get-url", "origin"]).context(
        "This repository has no remote named 'origin'. Add the GitHub repository with `git remote add origin <address>`.",
    )?;
    let repository = repository(&remote)
        .with_context(|| format!("The remote 'origin' ({remote}) is not a GitHub repository."))?;
    Ok(Place {
        root,
        dir,
        repository,
    })
}

/// The branch whose pushes are deployed when none was named: the one
/// GitHub shows first, or else the one checked out here.
fn default_branch(here: &Path) -> String {
    git(
        here,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    )
    .and_then(|name| name.strip_prefix("origin/").map(str::to_string))
    .or_else(|| git(here, &["branch", "--show-current"]))
    .filter(|name| !name.is_empty())
    .unwrap_or_else(|| "main".to_string())
}

/// Every `merkeb.toml` of the project in `here`. Each has to be one of an
/// app that exists: a workflow that created apps would create them again
/// on every push, as what it writes to `merkeb.toml` is not kept.
fn config_files(here: &Path) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    match project::load(here)? {
        Some(project) => {
            for service in project.names() {
                dirs.push(project.dir(here, &service));
            }
        }
        None => dirs.push(here.to_path_buf()),
    }
    let mut files = vec![here.join(CONFIG_FILE)];
    for dir in dirs {
        let file = dir.join(CONFIG_FILE);
        let deployed = file.exists() && config::load_config_in(&dir)?.id.is_some();
        if !deployed {
            bail!(
                "This project has not been deployed yet. Run `merkeb deploy` here once, then `merkeb github`."
            );
        }
        if !files.contains(&file) {
            files.push(file);
        }
    }
    Ok(files)
}

/// A path as git names it, from the root of the repository.
fn from_root(place: &Place, file: &Path) -> String {
    file.strip_prefix(&place.root)
        .unwrap_or(file)
        .components()
        .map(|part| part.as_os_str().to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join("/")
}

/// Store the token as a secret of the repository with the GitHub CLI.
/// False when that is not installed, not logged in or not allowed to.
fn store_secret(repository: &str, token: &str) -> bool {
    let Ok(mut child) = Command::new("gh")
        .args(["secret", "set", SECRET, "--repo", repository])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let written = child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(token.as_bytes()).is_ok());
    child.wait().is_ok_and(|status| status.success()) && written
}

/// Whether the repository has the secret. `None` when the GitHub CLI is not
/// there to say.
fn has_secret(repository: &str) -> Option<bool> {
    let output = Command::new("gh")
        .args([
            "secret", "list", "--repo", repository, "--json", "name", "--jq", ".[].name",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output.status.success().then(|| {
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|name| name.trim() == SECRET)
    })
}

fn remove_secret(repository: &str) -> bool {
    Command::new("gh")
        .args(["secret", "delete", SECRET, "--repo", repository])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

async fn remove_token(client: &ApiClient, name: &str) -> Result<bool> {
    let tokens: Vec<TokenInfo> = client.get("/auth/tokens").await?;
    if !tokens.iter().any(|token| token.name == name) {
        return Ok(false);
    }
    client.delete(&format!("/auth/tokens/{name}")).await?;
    Ok(true)
}

pub async fn connect(branch: Option<String>) -> Result<()> {
    let here = std::env::current_dir()?;
    let place = place(&here)?;
    let files = config_files(&here)?;
    for file in &files {
        let name = from_root(&place, file);
        if git(&place.root, &["check-ignore", "-q", "--", &name]).is_some() {
            bail!(
                "{name} is ignored by git, so GitHub would not have it and could not tell which app to deploy. Take it out of .gitignore."
            );
        }
    }

    let login = auth::require_login()?;
    if login.accept_invalid_certs == Some(true) {
        bail!(
            "This login accepts any certificate (`--insecure`), which a workflow should not. Log in again without it, with `--ca-cert` when the server has its own certificate."
        );
    }
    let client = ApiClient::with_credentials(&login)?;
    if out_of_reach(client.server()) {
        output::warn(&format!(
            "{} is an address only this computer or its network reaches. GitHub's machines have to reach the server to deploy to it.",
            client.server()
        ));
    }

    let branch = branch.unwrap_or_else(|| default_branch(&here));
    let path = place.root.join(WORKFLOW);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create {}", parent.display()))?;
    }
    std::fs::write(
        &path,
        workflow(
            &branch,
            &place.dir,
            client.server(),
            login.ca_cert.as_deref(),
        ),
    )
    .with_context(|| format!("Failed to write {}", path.display()))?;
    output::success(&format!("Wrote {WORKFLOW}"));

    // A token of that name is from an earlier run. Its value cannot be
    // read back, so it is replaced.
    let name = token_name(&place.repository);
    remove_token(&client, &name).await?;
    let created: NewToken = client
        .post("/auth/tokens", &CreateToken { name: name.clone() })
        .await?;

    if store_secret(&place.repository, &created.token) {
        output::success(&format!(
            "Created the access token '{name}' and stored it as the secret {SECRET} of {}",
            place.repository
        ));
    } else {
        output::success(&format!("Created the access token '{name}':"));
        println!();
        println!("  {}", created.token);
        println!();
        output::warn(&format!(
            "It is shown this once, and could not be stored for you (that takes the GitHub CLI, `gh`, logged in). Add it as a repository secret named {SECRET}:"
        ));
        output::hint(&format!(
            "  https://github.com/{}/settings/secrets/actions/new",
            place.repository
        ));
    }

    let mut to_commit = vec![WORKFLOW.to_string()];
    for file in &files {
        let name = from_root(&place, file);
        let committed = git(&place.root, &["ls-files", "--error-unmatch", "--", &name]).is_some()
            && git(&place.root, &["status", "--porcelain", "--", &name])
                .is_some_and(|changes| changes.is_empty());
        if !committed {
            to_commit.push(name);
        }
    }
    println!();
    output::info(&format!(
        "Every push to '{branch}' deploys once this is committed and pushed:"
    ));
    for name in &to_commit {
        output::hint(&format!("  {name}"));
    }
    output::hint(&format!(
        "Each deploy and its output is on https://github.com/{}/actions",
        place.repository
    ));
    Ok(())
}

pub async fn remove() -> Result<()> {
    let here = std::env::current_dir()?;
    let place = place(&here)?;

    let path = place.root.join(WORKFLOW);
    let had_workflow = path.exists();
    if had_workflow {
        std::fs::remove_file(&path)
            .with_context(|| format!("Failed to remove {}", path.display()))?;
        output::success(&format!("Removed {WORKFLOW}"));
    }

    let client = ApiClient::from_login()?;
    let name = token_name(&place.repository);
    let had_token = remove_token(&client, &name).await?;
    if had_token {
        output::success(&format!(
            "Removed the access token '{name}'. GitHub can no longer deploy."
        ));
    }
    let had_secret = has_secret(&place.repository);
    match had_secret {
        Some(true) if remove_secret(&place.repository) => output::success(&format!(
            "Removed the secret {SECRET} of {}",
            place.repository
        )),
        Some(false) => {}
        _ => output::hint(&format!(
            "The secret {SECRET} of {} was not removed (that takes the GitHub CLI, `gh`, logged in). It opens nothing any more.",
            place.repository
        )),
    }
    if !had_workflow && !had_token && had_secret == Some(false) {
        output::info(
            "Pushes to this repository were not being deployed: there was nothing to remove.",
        );
    }
    if had_workflow {
        output::info(&format!(
            "Commit and push the removal of {WORKFLOW} to stop the workflow on GitHub."
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_repository_is_read_from_every_form_of_address() {
        for remote in [
            "https://github.com/ada/shop.git",
            "https://github.com/ada/shop",
            "https://ada@github.com/ada/shop/",
            "git@github.com:ada/shop.git",
            "ssh://git@github.com/ada/shop.git",
        ] {
            assert_eq!(repository(remote).as_deref(), Some("ada/shop"), "{remote}");
        }
        assert_eq!(repository("https://gitlab.com/ada/shop.git"), None);
        assert_eq!(repository("https://github.com/ada"), None);
    }

    #[test]
    fn a_token_is_named_as_the_server_allows() {
        assert_eq!(token_name("ada/Shop.API"), "github-shop-api");
        let long = token_name(&format!("ada/{}", "x".repeat(100)));
        assert_eq!(long.len(), 47);
    }

    #[test]
    fn a_server_on_this_computer_is_out_of_reach_of_github() {
        for server in [
            "http://127.0.0.1:8080",
            "https://localhost:8443",
            "https://192.168.1.20:8443",
            "https://[::1]:8443",
        ] {
            assert!(out_of_reach(server), "{server}");
        }
        for server in ["https://203.0.113.10:8443", "https://merkeb.example.com"] {
            assert!(!out_of_reach(server), "{server}");
        }
    }

    #[test]
    fn the_workflow_deploys_from_where_the_project_is_with_the_servers_certificate() {
        let text = workflow(
            "main",
            "apps/shop",
            "https://203.0.113.10:8443",
            Some("-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n"),
        );
        assert!(text.contains("    branches: [\"main\"]\n"));
        assert!(text.contains("        working-directory: \"apps/shop\"\n"));
        assert!(text.contains("          MERKEB_SERVER: \"https://203.0.113.10:8443\"\n"));
        assert!(text.contains("          MERKEB_TOKEN: ${{ secrets.MERKEB_TOKEN }}\n"));
        assert!(text.contains(
            "          SERVER_CERTIFICATE: |\n            -----BEGIN CERTIFICATE-----\n            AAAA\n            -----END CERTIFICATE-----\n        run: |\n"
        ));
        assert!(text.contains("MERKEB_CA_CERT=\"$RUNNER_TEMP/merkeb-server.pem\" merkeb deploy\n"));
        // No tabs, and nothing but spaces before each line: it is YAML.
        assert!(!text.contains('\t'));
    }

    #[test]
    fn the_workflow_of_a_project_in_the_root_names_no_directory_or_certificate() {
        let text = workflow("release/1", "", "https://merkeb.example.com", None);
        assert!(!text.contains("working-directory"));
        assert!(!text.contains("SERVER_CERTIFICATE"));
        assert!(text.ends_with("        run: merkeb deploy\n"));
    }
}
