//! Notices when an app's address has no certificate, and says why.
//!
//! Caddy obtains certificates by itself and keeps trying when it is
//! refused, but it only says so in its own log. Somebody whose new app
//! does not open over HTTPS should be told the reason where they look:
//! in the app's log.

use crate::logs::LogSink;
use shared::{AppSpec, DesiredState};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Where Caddy keeps the certificates it obtained, depending on how it
/// was installed.
const STORES: &[&str] = &[
    "/var/lib/caddy/.local/share/caddy/certificates",
    "/var/lib/caddy/certificates",
    "/root/.local/share/caddy/certificates",
];
/// How often to look.
const EVERY: Duration = Duration::from_secs(60);
/// A certificate usually arrives within seconds of the address existing.
const PATIENCE: Duration = Duration::from_secs(120);
/// The same reason is not repeated sooner than this.
const REPEAT: Duration = Duration::from_secs(6 * 3600);

#[derive(Default)]
pub struct Certificates {
    looked: Option<Instant>,
    first_seen: HashMap<String, Instant>,
    told: HashMap<String, (String, Instant)>,
}

fn has_certificate(stores: &[PathBuf], domain: &str) -> bool {
    stores.iter().any(|store| {
        std::fs::read_dir(store).is_ok_and(|issuers| {
            issuers.filter_map(|issuer| issuer.ok()).any(|issuer| {
                issuer
                    .path()
                    .join(domain)
                    .join(format!("{domain}.crt"))
                    .is_file()
            })
        })
    })
}

/// The part of a name that certificate authorities count per: `sslip.io`
/// for `shop.1.2.3.4.sslip.io`.
fn zone(domain: &str) -> String {
    let labels: Vec<&str> = domain.rsplit('.').take(2).collect();
    labels.into_iter().rev().collect::<Vec<_>>().join(".")
}

/// What an error from a certificate authority means for the person
/// waiting for the address, when it is one of the usual ones.
fn known(error: &str, domain: &str) -> Option<String> {
    let lower = error.to_lowercase();
    if lower.contains("ratelimited") || lower.contains("too many certificates") {
        let zone = zone(domain);
        Some(format!(
            "Let's Encrypt has given out every certificate it allows in a week for names ending in {zone}, a number all users of {zone} share. Caddy keeps asking, and the address works once one is granted. A domain of your own has no such limit (`merkeb domain add`), and `merkeb server upgrade --email <your address>` lets a second certificate authority step in."
        ))
    } else if lower.contains("error:connection")
        || lower.contains("timeout during connect")
        || lower.contains("connection refused")
        || lower.contains("firewall")
    {
        Some("the certificate authority could not reach this server on ports 80 and 443. Open both (TCP) in the firewall of your hosting provider.".to_string())
    } else if lower.contains("error:dns")
        || lower.contains("nxdomain")
        || lower.contains("no valid a records")
        || lower.contains("no valid ip addresses")
    {
        Some(format!(
            "{domain} does not point at this server yet. Check its DNS record; a new one can take a while to be seen everywhere."
        ))
    } else {
        None
    }
}

/// Whether an error is the second authority saying it wants an email
/// address, which is not why the first one refused.
fn wants_email(error: &str) -> bool {
    error.contains("EAB credentials") || error.contains("zerossl")
}

/// Why Caddy has no certificate for `domain`, from what it logged.
pub fn reason(journal: &str, domain: &str) -> Option<String> {
    // Newest first. Caddy asks several authorities, so the last line is
    // not always the one that says what is wrong.
    let errors: Vec<String> = journal
        .lines()
        .rev()
        .filter(|line| line.contains(domain) && line.contains("\"level\":\"error\""))
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line)
                .ok()
                .and_then(|entry| entry.get("error")?.as_str().map(str::to_string))
                .unwrap_or_else(|| line.to_string())
        })
        .collect();
    if let Some(explained) = errors.iter().find_map(|error| known(error, domain)) {
        return Some(explained);
    }
    let first = errors
        .iter()
        .find(|error| !wants_email(error))
        .or(errors.first())?;
    let short: String = first.chars().take(300).collect();
    Some(format!("Caddy reports: {short}"))
}

async fn caddy_journal() -> String {
    let read = tokio::process::Command::new("journalctl")
        .args([
            "-u",
            "caddy",
            "--since",
            "-30 min",
            "--no-pager",
            "-o",
            "cat",
        ])
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(Duration::from_secs(15), read).await {
        Ok(Ok(output)) => String::from_utf8_lossy(&output.stdout).into_owned(),
        _ => String::new(),
    }
}

impl Certificates {
    /// The addresses in `specs` that have waited long enough for a
    /// certificate and have none.
    fn overdue(&mut self, specs: &[AppSpec], stores: &[PathBuf]) -> Vec<(Uuid, String)> {
        let served: Vec<(Uuid, String)> = specs
            .iter()
            .filter(|spec| spec.desired == DesiredState::Running && !spec.config.worker)
            .flat_map(|spec| {
                spec.domains
                    .iter()
                    .map(|domain| (spec.app_id, domain.clone()))
            })
            .collect();
        self.first_seen
            .retain(|domain, _| served.iter().any(|(_, served)| served == domain));
        self.told
            .retain(|domain, _| served.iter().any(|(_, served)| served == domain));

        let mut overdue = Vec::new();
        for (app_id, domain) in served {
            let seen = *self
                .first_seen
                .entry(domain.clone())
                .or_insert_with(Instant::now);
            if has_certificate(stores, &domain) {
                self.told.remove(&domain);
            } else if seen.elapsed() >= PATIENCE {
                overdue.push((app_id, domain));
            }
        }
        overdue
    }

    /// Look, at most once a minute, and write what is wrong into the log
    /// of each app concerned.
    pub async fn look(&mut self, specs: &[AppSpec], logs: &LogSink) {
        if self.looked.is_some_and(|at| at.elapsed() < EVERY) {
            return;
        }
        self.looked = Some(Instant::now());
        let stores: Vec<PathBuf> = STORES
            .iter()
            .map(Path::new)
            .filter(|store| store.is_dir())
            .map(Path::to_path_buf)
            .collect();
        // Caddy keeps its certificates somewhere else: nothing can be told.
        if stores.is_empty() {
            return;
        }
        let overdue = self.overdue(specs, &stores);
        if overdue.is_empty() {
            return;
        }
        let journal = caddy_journal().await;
        for (app_id, domain) in overdue {
            let why = reason(&journal, &domain).unwrap_or_else(|| {
                "Caddy has not obtained one, and gave no reason in the last half hour. `journalctl -u caddy` on the server has the whole story.".to_string()
            });
            let repeated = self
                .told
                .get(&domain)
                .is_some_and(|(told, at)| *told == why && at.elapsed() < REPEAT);
            if !repeated {
                logs.system(
                    app_id,
                    format!("https://{domain} has no certificate yet: {why}"),
                );
                self.told.insert(domain, (why, Instant::now()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::ReleaseConfig;

    fn spec(domain: &str) -> AppSpec {
        AppSpec {
            app_id: Uuid::new_v4(),
            name: "shop".to_string(),
            generation: 1,
            desired: DesiredState::Running,
            release_id: Uuid::new_v4(),
            release_version: 1,
            config: ReleaseConfig::default(),
            domains: vec![domain.to_string()],
            mounts: Vec::new(),
            released: false,
            backup_first: None,
            more_backups_first: Vec::new(),
            instance: false,
            peers: Vec::new(),
            spread: false,
            registries: Vec::new(),
            others: Vec::new(),
            first: None,
            behind: false,
        }
    }

    #[test]
    fn refusals_are_put_in_plain_words() {
        let journal = concat!(
            r#"{"level":"info","logger":"tls.obtain","msg":"obtaining certificate","identifier":"shop.1.2.3.4.sslip.io"}"#,
            "\n",
            r#"{"level":"error","logger":"tls.obtain","msg":"could not get certificate from issuer","identifier":"shop.1.2.3.4.sslip.io","issuer":"acme-v02.api.letsencrypt.org-directory","error":"HTTP 429 urn:ietf:params:acme:error:rateLimited - too many certificates (250000) already issued for \"sslip.io\" in the last 168h0m0s"}"#,
            "\n",
            r#"{"level":"error","logger":"tls.obtain","msg":"will retry","error":"[shop.example.com] Obtain: [shop.example.com] solving challenge: shop.example.com: [shop.example.com] authorization failed: HTTP 400 urn:ietf:params:acme:error:dns - DNS problem: NXDOMAIN looking up A for shop.example.com","attempt":1}"#,
            "\n",
            r#"{"level":"error","logger":"tls.obtain","msg":"will retry","error":"[api.example.com] authorization failed: HTTP 400 urn:ietf:params:acme:error:connection - 1.2.3.4: Fetching http://api.example.com/.well-known/acme-challenge/x: Timeout during connect (likely firewall problem)"}"#,
            "\n",
        );
        let limit = reason(journal, "shop.1.2.3.4.sslip.io").unwrap();
        assert!(limit.contains("names ending in sslip.io"), "{limit}");
        assert!(limit.contains("merkeb domain add"), "{limit}");
        assert!(
            reason(journal, "shop.example.com")
                .unwrap()
                .contains("does not point at this server")
        );
        assert!(
            reason(journal, "api.example.com")
                .unwrap()
                .contains("ports 80 and 443")
        );
        assert_eq!(reason(journal, "other.example.com"), None);

        // A second authority that only wants an email address is not the
        // reason, when the first one gave one.
        let two = concat!(
            r#"{"level":"error","identifier":"a.1.2.3.4.sslip.io","issuer":"acme-v02.api.letsencrypt.org-directory","error":"HTTP 429 urn:ietf:params:acme:error:rateLimited - too many certificates"}"#,
            "\n",
            r#"{"level":"error","identifier":"a.1.2.3.4.sslip.io","issuer":"acme.zerossl.com-v2-DV90","error":"account pre-registration callback: failed getting EAB credentials: HTTP 422"}"#,
            "\n",
            r#"{"level":"error","identifier":"b.1.2.3.4.sslip.io","issuer":"acme-v02.api.letsencrypt.org-directory","error":"no solvers available for remaining challenges"}"#,
            "\n",
            r#"{"level":"error","identifier":"b.1.2.3.4.sslip.io","issuer":"acme.zerossl.com-v2-DV90","error":"account pre-registration callback: failed getting EAB credentials: HTTP 422"}"#,
            "\n",
        );
        assert!(
            reason(two, "a.1.2.3.4.sslip.io")
                .unwrap()
                .contains("in a week")
        );
        assert_eq!(
            reason(two, "b.1.2.3.4.sslip.io").unwrap(),
            "Caddy reports: no solvers available for remaining challenges"
        );
        assert_eq!(zone("a.b.example.com"), "example.com");
    }

    #[test]
    fn only_addresses_that_waited_and_have_nothing_are_overdue() {
        let store = std::env::temp_dir().join(format!("merkeb-certs-{}", Uuid::new_v4()));
        let issued = store
            .join("acme-v02.api.letsencrypt.org-directory")
            .join("ok.example.com");
        std::fs::create_dir_all(&issued).unwrap();
        std::fs::write(issued.join("ok.example.com.crt"), "x").unwrap();
        let stores = vec![store.clone()];
        let specs = [spec("ok.example.com"), spec("waiting.example.com")];

        let mut certificates = Certificates::default();
        // Just seen: still within the time a certificate takes.
        assert!(certificates.overdue(&specs, &stores).is_empty());
        for seen in certificates.first_seen.values_mut() {
            *seen = Instant::now() - PATIENCE;
        }
        let overdue = certificates.overdue(&specs, &stores);
        assert_eq!(overdue.len(), 1);
        assert_eq!(overdue[0].1, "waiting.example.com");

        // A stopped app's address is not watched.
        let mut stopped = spec("waiting.example.com");
        stopped.desired = DesiredState::Stopped;
        assert!(certificates.overdue(&[stopped], &stores).is_empty());
        assert!(certificates.first_seen.is_empty());
        std::fs::remove_dir_all(store).ok();
    }
}
