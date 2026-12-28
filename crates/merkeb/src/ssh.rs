//! Running things on a server through the system's `ssh` command, so the
//! user's own keys, agent and `~/.ssh/config` apply.

use crate::output;
use anyhow::{Context, Result, bail};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub struct Remote {
    /// `user@host` or a host alias from `~/.ssh/config`.
    pub target: String,
    pub port: Option<u16>,
    pub identity: Option<PathBuf>,
}

/// What kind of machine is at the other end.
pub struct RemoteInfo {
    pub is_root: bool,
    pub os: String,
    pub arch: String,
}

/// How often a connection that could not be made is tried again. Setting a
/// server up takes several connections, and on a poor line one of them
/// failing must not undo the rest.
const ATTEMPTS: u32 = 4;
/// The exit status `ssh` keeps for its own failures, as opposed to those of
/// the command it ran.
const SSH_FAILED: i32 = 255;

fn pause_before(attempt: u32) {
    std::thread::sleep(std::time::Duration::from_secs(u64::from(attempt) * 3));
}

/// Quote a value for a POSIX shell.
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

impl Remote {
    /// The host part of the target, without the user.
    pub fn host(&self) -> &str {
        self.target
            .rsplit_once('@')
            .map(|(_, host)| host)
            .unwrap_or(&self.target)
    }

    /// The name or address `ssh` really connects to: for an alias from
    /// `~/.ssh/config`, the `HostName` behind it. An alias means nothing
    /// to anything but ssh, so it cannot be the server's address.
    pub fn address(&self) -> String {
        let mut command = Command::new("ssh");
        command.arg("-G");
        if let Some(port) = self.port {
            command.arg("-p").arg(port.to_string());
        }
        command.arg(&self.target);
        let resolved = command
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .find_map(|line| line.strip_prefix("hostname ").map(|h| h.trim().to_string()))
            })
            .filter(|host| !host.is_empty());
        let host = resolved.unwrap_or_else(|| self.host().to_string());
        host.trim_matches(|c| c == '[' || c == ']').to_string()
    }

    fn ssh(&self) -> Command {
        let mut command = Command::new("ssh");
        command
            .arg("-o")
            .arg("StrictHostKeyChecking=accept-new")
            .arg("-o")
            .arg("ConnectTimeout=15")
            .arg("-o")
            .arg("ConnectionAttempts=2")
            // Notice a line that went dead instead of waiting on it forever.
            .arg("-o")
            .arg("ServerAliveInterval=15")
            .arg("-o")
            .arg("ServerAliveCountMax=4");
        if let Some(port) = self.port {
            command.arg("-p").arg(port.to_string());
        }
        if let Some(identity) = &self.identity {
            command.arg("-i").arg(identity);
        }
        command.arg(&self.target);
        command
    }

    fn spawn_error(e: std::io::Error) -> anyhow::Error {
        if e.kind() == std::io::ErrorKind::NotFound {
            anyhow::anyhow!("The `ssh` command was not found. Install OpenSSH and try again.")
        } else {
            anyhow::anyhow!("Could not run ssh: {e}")
        }
    }

    /// Run a command and return what it printed.
    pub fn run(&self, command: &str) -> Result<String> {
        let mut attempt = 1;
        let output = loop {
            let output = self
                .ssh()
                .arg(command)
                .stdin(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .map_err(Self::spawn_error)?;
            if output.status.code() != Some(SSH_FAILED) || attempt >= ATTEMPTS {
                break output;
            }
            pause_before(attempt);
            attempt += 1;
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "Could not connect to {} over SSH: {}",
                self.target,
                stderr.trim().lines().last().unwrap_or("no details")
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    pub fn inspect(&self) -> Result<RemoteInfo> {
        let answer = self.run(
            "id -u; uname -s; uname -m; if [ \"$(id -u)\" = 0 ] || sudo -n true 2>/dev/null; then echo root-ok; else echo root-no; fi",
        )?;
        let mut lines = answer.lines().map(str::trim);
        match (lines.next(), lines.next(), lines.next(), lines.next()) {
            (Some(uid), Some(os), Some(arch), Some(root)) => {
                if root != "root-ok" {
                    bail!(
                        "{} cannot use sudo without a password. Connect as root, or allow passwordless sudo for that user.",
                        self.target
                    );
                }
                Ok(RemoteInfo {
                    is_root: uid == "0",
                    os: os.to_string(),
                    arch: arch.to_string(),
                })
            }
            _ => bail!("{} gave an unexpected answer: {answer}", self.target),
        }
    }

    /// Copy a local file to the server by streaming it through ssh.
    pub fn put(&self, local: &Path, remote_path: &str) -> Result<()> {
        let mut attempt = 1;
        let status = loop {
            let file = std::fs::File::open(local)
                .with_context(|| format!("Failed to open {}", local.display()))?;
            // Written whole or not at all, so a copy that was cut short is
            // never taken for the file.
            let status = self
                .ssh()
                .arg(format!(
                    "cat > {path}.part && mv -f {path}.part {path}",
                    path = shell_quote(remote_path)
                ))
                .stdin(Stdio::from(file))
                .status()
                .map_err(Self::spawn_error)?;
            if status.code() != Some(SSH_FAILED) || attempt >= ATTEMPTS {
                break status;
            }
            output::warn("The connection dropped. Trying again…");
            pause_before(attempt);
            attempt += 1;
        };
        if !status.success() {
            bail!("Could not copy {} to the server", local.display());
        }
        Ok(())
    }

    /// Run a bash script as root, showing its progress lines. Lines between
    /// `-----MERKEB-…-----` markers are data for the caller and are
    /// returned, not shown.
    pub fn script_as_root(&self, script: &str, info: &RemoteInfo) -> Result<String> {
        let shell = if info.is_root {
            "bash -s"
        } else {
            "sudo -n bash -s"
        };
        let mut attempt = 1;
        let (status, captured, errors) = loop {
            let (status, captured, errors) = self.script_once(script, shell)?;
            // Tried again only when the script never started: one that was
            // cut off halfway has already changed the server.
            let never_started = status.code() == Some(SSH_FAILED) && captured.is_empty();
            if !never_started || attempt >= ATTEMPTS {
                break (status, captured, errors);
            }
            output::warn("The connection dropped. Trying again…");
            pause_before(attempt);
            attempt += 1;
        };

        if !status.success() || !captured.contains("-----MERKEB-DONE-----") {
            if errors.iter().any(|l| l.contains("sudo:")) {
                bail!(
                    "{} cannot use sudo without a password. Connect as root, or allow passwordless sudo for that user.",
                    self.target
                );
            }
            if status.code() == Some(SSH_FAILED) && !captured.is_empty() {
                bail!(
                    "The connection to {} dropped while it was being set up. Run the same command again: it picks up where things are.",
                    self.target
                );
            }
            bail!("The installation on {} did not finish.", self.target);
        }
        Ok(captured)
    }

    fn script_once(
        &self,
        script: &str,
        shell: &str,
    ) -> Result<(std::process::ExitStatus, String, Vec<String>)> {
        let mut child = self
            .ssh()
            .arg(shell)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(Self::spawn_error)?;

        // Feed the script from another thread so a full pipe cannot stall us.
        let mut stdin = child.stdin.take().context("ssh stdin")?;
        let body = script.replace("\r\n", "\n");
        let writer = std::thread::spawn(move || {
            let _ = stdin.write_all(body.as_bytes());
        });
        let stderr = child.stderr.take().context("ssh stderr")?;
        let errors = std::thread::spawn(move || {
            let mut lines = Vec::new();
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("  {line}");
                lines.push(line);
            }
            lines
        });

        let mut captured = String::new();
        let mut in_data = false;
        let stdout = child.stdout.take().context("ssh stdout")?;
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line.starts_with("-----MERKEB-") {
                in_data = !line.contains("-END-") && !line.contains("-DONE-");
            } else if !in_data {
                output::hint(line.trim_start_matches("==> "));
            }
            captured.push_str(&line);
            captured.push('\n');
        }

        let status = child.wait().context("waiting for ssh")?;
        let _ = writer.join();
        let errors = errors.join().unwrap_or_default();
        Ok((status, captured, errors))
    }
}

/// A host as it is written in a URL: an IPv6 address goes in brackets.
pub fn url_host(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

/// The text between a pair of data markers in a script's output.
pub fn section(output: &str, name: &str) -> Option<String> {
    let start = format!("-----MERKEB-{name}-----");
    let end = format!("-----MERKEB-{name}-END-----");
    let from = output.find(&start)? + start.len();
    let to = output[from..].find(&end)? + from;
    Some(output[from..to].trim().to_string() + "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv6_addresses_are_bracketed_in_urls() {
        assert_eq!(url_host("203.0.113.10"), "203.0.113.10");
        assert_eq!(url_host("example.com"), "example.com");
        assert_eq!(url_host("2001:db8::1"), "[2001:db8::1]");
        assert_eq!(url_host("[2001:db8::1]"), "[2001:db8::1]");
    }

    #[test]
    fn quoting_survives_quotes_and_spaces() {
        assert_eq!(shell_quote("plain"), "'plain'");
        assert_eq!(shell_quote("two words"), "'two words'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote("$(rm -rf /)"), "'$(rm -rf /)'");
    }

    #[test]
    fn host_is_taken_from_the_target() {
        let remote = |target: &str| Remote {
            target: target.to_string(),
            port: None,
            identity: None,
        };
        assert_eq!(remote("root@203.0.113.10").host(), "203.0.113.10");
        assert_eq!(
            remote("deploy@merkeb.example.com").host(),
            "merkeb.example.com"
        );
        assert_eq!(remote("myserver").host(), "myserver");
    }

    #[test]
    fn sections_are_extracted_from_script_output() {
        let output = "==> working\n-----MERKEB-CERTIFICATE-----\nLINE1\nLINE2\n-----MERKEB-CERTIFICATE-END-----\n-----MERKEB-DONE-----\n";
        assert_eq!(section(output, "CERTIFICATE").unwrap(), "LINE1\nLINE2\n");
        assert!(section(output, "MISSING").is_none());
    }
}
