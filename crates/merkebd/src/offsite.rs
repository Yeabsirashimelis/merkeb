//! Copies of backups somewhere other than this server.
//!
//! A backup kept on the disk of the machine whose database it saves is
//! lost together with it. An administrator can name a bucket at any
//! storage service that speaks the S3 protocol (Amazon S3, Backblaze B2,
//! Cloudflare R2, MinIO, …); every finished backup is then copied there,
//! and fetched back when it is needed and no longer here.

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

/// Files up to this size go up in one request; larger ones in parts.
const PART: u64 = 16 * 1024 * 1024;
/// How long one request with a body of at most a part may take.
const REQUEST_LIMIT: Duration = Duration::from_secs(900);
/// How long a download may stay silent.
const SILENCE_LIMIT: Duration = Duration::from_secs(120);
/// The most parts the protocol allows for one object.
const MAX_PARTS: u64 = 10_000;

/// Where copies go, and the key that may write there.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct Store {
    /// For example `https://s3.eu-central-1.amazonaws.com`.
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    /// Put in front of every object's name, so one bucket can hold more
    /// than this server's copies.
    #[serde(default)]
    pub prefix: String,
    pub access_key: String,
    pub secret_key: String,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hmac(key: &[u8], message: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("any key length is accepted");
    mac.update(message.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// Percent-encode the way request signing wants it.
fn encode(text: &str, keep_slash: bool) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            b'/' if keep_slash => out.push('/'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// The text between `<tag>` and `</tag>` in an answer.
fn element(xml: &str, tag: &str) -> Option<String> {
    let start = xml.find(&format!("<{tag}>"))? + tag.len() + 2;
    let end = xml[start..].find(&format!("</{tag}>"))? + start;
    Some(xml[start..end].to_string())
}

/// What a refused request said, in a line.
fn refusal(status: reqwest::StatusCode, body: &str) -> String {
    match (element(body, "Code"), element(body, "Message")) {
        (Some(code), Some(message)) => format!("{status}: {code}: {message}"),
        (Some(code), None) => format!("{status}: {code}"),
        _ => {
            let short: String = body.chars().take(200).collect();
            format!("{status} {short}").trim().to_string()
        }
    }
}

/// The object a release archive is copied to.
pub fn release_key(app_id: Uuid, release_id: Uuid) -> String {
    format!(
        "releases/{}/{}.tar.gz",
        app_id.simple(),
        release_id.simple()
    )
}

/// The object a database backup is copied to.
pub fn backup_key(database_id: Uuid, backup_id: Uuid) -> String {
    format!(
        "databases/{}/{}.dump",
        database_id.simple(),
        backup_id.simple()
    )
}

impl Store {
    /// Tidy what somebody typed, and refuse what cannot work.
    pub fn checked(mut self) -> Result<Self, String> {
        self.endpoint = self.endpoint.trim().trim_end_matches('/').to_string();
        if !self.endpoint.contains("://") {
            self.endpoint = format!("https://{}", self.endpoint);
        }
        let url = reqwest::Url::parse(&self.endpoint)
            .map_err(|_| format!("'{}' is not an address", self.endpoint))?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err(format!(
                "'{}' is not an http or https address",
                self.endpoint
            ));
        }
        if url.path() != "/" || url.query().is_some() {
            return Err(
                "Give the endpoint without a path: the bucket is named separately".to_string(),
            );
        }
        self.bucket = self.bucket.trim().to_string();
        let bucket_ok = (3..=63).contains(&self.bucket.len())
            && self
                .bucket
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '.'));
        if !bucket_ok {
            return Err(format!(
                "'{}' is not a bucket name: 3 to 63 lowercase letters, digits, '-' and '.'",
                self.bucket
            ));
        }
        self.prefix = self.prefix.trim().trim_matches('/').to_string();
        if !self
            .prefix
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '/'))
        {
            return Err("The prefix may hold letters, digits, '-', '_', '.' and '/'".to_string());
        }
        self.region = self.region.trim().to_string();
        if self.region.is_empty() {
            self.region = "us-east-1".to_string();
        }
        self.access_key = self.access_key.trim().to_string();
        self.secret_key = self.secret_key.trim().to_string();
        if self.access_key.is_empty() || self.secret_key.is_empty() {
            return Err("Both the access key and its secret are needed".to_string());
        }
        Ok(self)
    }

    fn path(&self, key: &str) -> String {
        if self.prefix.is_empty() {
            format!("/{}/{key}", self.bucket)
        } else {
            format!("/{}/{}/{key}", self.bucket, self.prefix)
        }
    }

    fn http() -> Result<reqwest::Client, String> {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .build()
            .map_err(|e| e.to_string())
    }

    /// A signed request for `key`. `query` is pairs of name and value.
    fn request(
        &self,
        http: &reqwest::Client,
        method: reqwest::Method,
        key: &str,
        query: &[(&str, &str)],
        payload_hash: &str,
    ) -> Result<reqwest::RequestBuilder, String> {
        let base = reqwest::Url::parse(&self.endpoint).map_err(|e| e.to_string())?;
        let host = match (base.host_str(), base.port()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            (Some(host), None) => host.to_string(),
            _ => return Err("The endpoint has no host".to_string()),
        };
        let path = encode(&self.path(key), true);
        let mut pairs: Vec<(String, String)> = query
            .iter()
            .map(|(name, value)| (encode(name, false), encode(value, false)))
            .collect();
        pairs.sort();
        let query = pairs
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("&");

        let now = chrono::Utc::now();
        let stamp = now.format("%Y%m%dT%H%M%SZ").to_string();
        let day = now.format("%Y%m%d").to_string();
        let signed = "host;x-amz-content-sha256;x-amz-date";
        let canonical = format!(
            "{method}\n{path}\n{query}\nhost:{host}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{stamp}\n\n{signed}\n{payload_hash}"
        );
        let scope = format!("{day}/{}/s3/aws4_request", self.region);
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}",
            sha256(canonical.as_bytes())
        );
        let mut signing = hmac(format!("AWS4{}", self.secret_key).as_bytes(), &day);
        for part in [self.region.as_str(), "s3", "aws4_request"] {
            signing = hmac(&signing, part);
        }
        let signature = hex(&hmac(&signing, &to_sign));
        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={signature}",
            self.access_key
        );

        let mut url = format!("{}{path}", self.endpoint);
        if !query.is_empty() {
            url = format!("{url}?{query}");
        }
        Ok(http
            .request(method, url)
            .header("x-amz-date", stamp)
            .header("x-amz-content-sha256", payload_hash)
            .header("authorization", authorization))
    }

    /// Send a request whose body, when it has one, is `body`. Returns the
    /// answer's `ETag` and text.
    async fn send(
        &self,
        http: &reqwest::Client,
        method: reqwest::Method,
        key: &str,
        query: &[(&str, &str)],
        body: Vec<u8>,
    ) -> Result<(String, String), String> {
        let request = self.request(http, method, key, query, &sha256(&body))?;
        let response = request
            .timeout(REQUEST_LIMIT)
            .body(body)
            .send()
            .await
            .map_err(|e| format!("{} could not be reached: {e}", self.endpoint))?;
        let status = response.status();
        let etag = response
            .headers()
            .get("etag")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(refusal(status, &text));
        }
        Ok((etag, text))
    }

    /// Store the bytes given under `key`.
    pub async fn put_bytes(&self, key: &str, bytes: Vec<u8>) -> Result<(), String> {
        let http = Self::http()?;
        self.send(&http, reqwest::Method::PUT, key, &[], bytes)
            .await
            .map(|_| ())
    }

    /// Copy the file at `path` to `key`.
    pub async fn put_file(&self, key: &str, path: &Path) -> Result<(), String> {
        let mut file = tokio::fs::File::open(path)
            .await
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let size = file.metadata().await.map_err(|e| e.to_string())?.len();
        let http = Self::http()?;
        if size <= PART {
            let mut bytes = Vec::with_capacity(size as usize);
            file.read_to_end(&mut bytes)
                .await
                .map_err(|e| e.to_string())?;
            return self
                .send(&http, reqwest::Method::PUT, key, &[], bytes)
                .await
                .map(|_| ());
        }

        // In parts, each checked on arrival, so that neither the file nor
        // a request has to fit in memory.
        let part_size = PART.max(size.div_ceil(MAX_PARTS));
        let (_, started) = self
            .send(
                &http,
                reqwest::Method::POST,
                key,
                &[("uploads", "")],
                Vec::new(),
            )
            .await?;
        let upload = element(&started, "UploadId")
            .ok_or("The storage did not say how to send the file in parts")?;
        let sent = async {
            let mut parts = String::new();
            let mut number = 0u64;
            let mut left = size;
            while left > 0 {
                number += 1;
                let take = left.min(part_size) as usize;
                let mut bytes = vec![0u8; take];
                file.read_exact(&mut bytes)
                    .await
                    .map_err(|e| e.to_string())?;
                left -= take as u64;
                let number_text = number.to_string();
                let query = [
                    ("partNumber", number_text.as_str()),
                    ("uploadId", upload.as_str()),
                ];
                // One part lost on the way is sent again, not the file.
                let mut tries = 0;
                let etag = loop {
                    tries += 1;
                    match self
                        .send(&http, reqwest::Method::PUT, key, &query, bytes.clone())
                        .await
                    {
                        Ok((etag, _)) => break etag,
                        Err(e) if tries >= 4 => return Err(e),
                        Err(_) => tokio::time::sleep(Duration::from_secs(3 * tries)).await,
                    }
                };
                parts.push_str(&format!(
                    "<Part><PartNumber>{number}</PartNumber><ETag>{etag}</ETag></Part>"
                ));
            }
            let body = format!("<CompleteMultipartUpload>{parts}</CompleteMultipartUpload>");
            let (_, answer) = self
                .send(
                    &http,
                    reqwest::Method::POST,
                    key,
                    &[("uploadId", upload.as_str())],
                    body.into_bytes(),
                )
                .await?;
            // This one request can say "200" and still carry a failure.
            if answer.contains("<Error>") {
                return Err(refusal(reqwest::StatusCode::OK, &answer));
            }
            Ok(())
        }
        .await;
        if sent.is_err() {
            // Parts of a file that never became one are not left to be
            // paid for.
            let _ = self
                .send(
                    &http,
                    reqwest::Method::DELETE,
                    key,
                    &[("uploadId", upload.as_str())],
                    Vec::new(),
                )
                .await;
        }
        sent
    }

    /// What is stored under `key`, when it is small.
    pub async fn get_bytes(&self, key: &str) -> Result<Vec<u8>, String> {
        let http = Self::http()?;
        let response = self
            .request(&http, reqwest::Method::GET, key, &[], &sha256(b""))?
            .timeout(REQUEST_LIMIT)
            .send()
            .await
            .map_err(|e| format!("{} could not be reached: {e}", self.endpoint))?;
        let status = response.status();
        if !status.is_success() {
            return Err(refusal(status, &response.text().await.unwrap_or_default()));
        }
        response
            .bytes()
            .await
            .map(|bytes| bytes.to_vec())
            .map_err(|e| e.to_string())
    }

    /// Fetch `key` into the file at `path`, which appears only when all
    /// of it has arrived.
    pub async fn get_file(&self, key: &str, path: &Path) -> Result<u64, String> {
        let http = Self::http()?;
        let mut response = self
            .request(&http, reqwest::Method::GET, key, &[], &sha256(b""))?
            .send()
            .await
            .map_err(|e| format!("{} could not be reached: {e}", self.endpoint))?;
        let status = response.status();
        if !status.is_success() {
            return Err(refusal(status, &response.text().await.unwrap_or_default()));
        }
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| e.to_string())?;
        }
        let temp = path.with_extension(format!("{}.part", Uuid::new_v4().simple()));
        let written = async {
            let mut file = tokio::fs::File::create(&temp).await?;
            let mut size = 0u64;
            while let Some(chunk) = tokio::time::timeout(SILENCE_LIMIT, response.chunk())
                .await
                .map_err(|_| std::io::Error::other("the storage stopped sending"))?
                .map_err(|e| std::io::Error::other(e.to_string()))?
            {
                size += chunk.len() as u64;
                file.write_all(&chunk).await?;
            }
            file.flush().await?;
            file.sync_all().await?;
            drop(file);
            tokio::fs::rename(&temp, path).await?;
            Ok::<u64, std::io::Error>(size)
        }
        .await;
        if written.is_err() {
            let _ = tokio::fs::remove_file(&temp).await;
        }
        written.map_err(|e| e.to_string())
    }

    /// Remove `key`. One that is not there counts as removed.
    pub async fn delete(&self, key: &str) -> Result<(), String> {
        let http = Self::http()?;
        self.send(&http, reqwest::Method::DELETE, key, &[], Vec::new())
            .await
            .map(|_| ())
    }

    /// Write, read back and remove a small object: what every copy and
    /// every fetch will need to be allowed to do.
    pub async fn check(&self) -> Result<(), String> {
        let key = format!("merkeb-check-{}", Uuid::new_v4().simple());
        let content = b"merkeb can write here".to_vec();
        self.put_bytes(&key, content.clone())
            .await
            .map_err(|e| format!("Writing to the bucket failed: {e}"))?;
        let read = self
            .get_bytes(&key)
            .await
            .map_err(|e| format!("Reading from the bucket failed: {e}"))?;
        self.delete(&key)
            .await
            .map_err(|e| format!("Removing from the bucket failed: {e}"))?;
        if read != content {
            return Err("The bucket gave back something other than what was stored".to_string());
        }
        Ok(())
    }
}

// ── Using the storage an administrator named ───────────────────────────────

use crate::repo::{databases, settings};
use crate::state::AppState;
use std::path::PathBuf;
use std::time::Instant;

/// How often the server's own data is copied when nothing changed.
const SNAPSHOT_EVERY: chrono::Duration = chrono::Duration::hours(24);
/// How soon after the last copy a change is worth another.
const SNAPSHOT_SETTLE: chrono::Duration = chrono::Duration::minutes(2);
/// How long to wait before trying a failed copy of it again.
const SNAPSHOT_RETRY: Duration = Duration::from_secs(3600);

/// The storage in use, if one is set.
pub async fn configured(state: &AppState) -> Option<Store> {
    let sealed = settings::get(&state.db, settings::OFFSITE).await.ok()??;
    let text = state.vault.unseal(&sealed).ok()?;
    serde_json::from_str(&text).ok()
}

/// The file of a backup on this server, fetched from its copy first when
/// it is no longer here.
pub async fn local_backup(
    state: &AppState,
    database_id: Uuid,
    backup_id: Uuid,
) -> Result<PathBuf, String> {
    let path = state.backup_path(database_id, backup_id);
    if path.is_file() {
        return Ok(path);
    }
    let copied = databases::is_copied(&state.db, backup_id)
        .await
        .map_err(|e| e.to_string())?;
    if copied && let Some(store) = configured(state).await {
        store
            .get_file(&backup_key(database_id, backup_id), &path)
            .await
            .map_err(|e| {
                format!(
                    "The backup's file is not on this server, and fetching its copy failed: {e}"
                )
            })?;
    }
    Ok(path)
}

/// The archive of a release on this server, fetched from its copy first
/// when it is no longer here.
pub async fn local_release(
    state: &AppState,
    app_id: Uuid,
    release_id: Uuid,
) -> Result<PathBuf, String> {
    let path = state.artifact_path(app_id, release_id);
    if path.is_file() {
        return Ok(path);
    }
    if let Some(store) = configured(state).await {
        store
            .get_file(&release_key(app_id, release_id), &path)
            .await
            .map_err(|e| {
                format!("The release is not on this server, and fetching its copy failed: {e}")
            })?;
    }
    Ok(path)
}

/// Keep a copy of the release each app runs, and of no other.
async fn copy_releases(state: &AppState, store: &Store) -> Result<(), String> {
    use sqlx::Row;
    let pairs = |rows: Vec<sqlx::sqlite::SqliteRow>, a: &str, b: &str| {
        rows.iter()
            .filter_map(|row| Some((row.try_get(a).ok()?, row.try_get(b).ok()?)))
            .collect::<Vec<(Uuid, Uuid)>>()
    };
    let wanted =
        sqlx::query("SELECT id, current_release_id FROM apps WHERE current_release_id IS NOT NULL")
            .fetch_all(&state.db)
            .await
            .map_err(|e| e.to_string())?;
    let wanted = pairs(wanted, "id", "current_release_id");
    let stored = sqlx::query("SELECT app_id, release_id FROM offsite_releases")
        .fetch_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;
    let stored = pairs(stored, "app_id", "release_id");

    for (app, release) in wanted.iter().filter(|pair| !stored.contains(pair)) {
        let path = state.artifact_path(*app, *release);
        if !path.is_file() {
            continue;
        }
        store.put_file(&release_key(*app, *release), &path).await?;
        sqlx::query("INSERT OR IGNORE INTO offsite_releases (app_id, release_id) VALUES ($1, $2)")
            .bind(app)
            .bind(release)
            .execute(&state.db)
            .await
            .map_err(|e| e.to_string())?;
    }
    for (app, release) in stored.iter().filter(|pair| !wanted.contains(pair)) {
        store.delete(&release_key(*app, *release)).await?;
        sqlx::query("DELETE FROM offsite_releases WHERE app_id = $1 AND release_id = $2")
            .bind(app)
            .bind(release)
            .execute(&state.db)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// One round of copying: removals first, then every backup that has no
/// copy yet, then the server's own data when that is due.
async fn round(state: &AppState, store: &Store, snapshot_tried: &mut Option<Instant>) {
    for key in databases::removals(&state.db).await.unwrap_or_default() {
        match store.delete(&key).await {
            Ok(()) => {
                let _ = databases::removal_done(&state.db, &key).await;
            }
            Err(e) => {
                eprintln!("Removing {key} from the backup storage failed: {e}");
                break;
            }
        }
    }

    let mut failed: Vec<Uuid> = Vec::new();
    while let Ok(Some((database_id, id))) = databases::next_uncopied(&state.db, &failed).await {
        let path = state.backup_path(database_id, id);
        let copied = if path.is_file() {
            store.put_file(&backup_key(database_id, id), &path).await
        } else {
            Err("its file is no longer on this server".to_string())
        };
        match copied {
            Ok(()) => {
                // Deleted while it was on its way: the copy goes too.
                let _ = databases::mark_copied(&state.db, id).await;
                state
                    .changed
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                if matches!(databases::backup_exists(&state.db, id).await, Ok(false)) {
                    let _ = store.delete(&backup_key(database_id, id)).await;
                }
            }
            Err(e) => {
                eprintln!("Copying backup {} off the server failed: {e}", id.simple());
                let _ = databases::copy_failed(&state.db, id, &e).await;
                failed.push(id);
                // The storage is unreachable or refuses: the rest would
                // fail the same way.
                if failed.len() >= 3 {
                    break;
                }
            }
        }
    }

    if let Err(e) = copy_releases(state, store).await {
        eprintln!("Copying the running releases off the server failed: {e}");
    }

    let last = settings::text(&state.db, settings::SNAPSHOT_AT)
        .await
        .ok()
        .flatten()
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(&text).ok());
    // The copy has to know of every backup and deploy since, or a server
    // brought back from it would not: one follows soon after a change.
    let changed = &state.changed;
    let age = last.map(|at| chrono::Utc::now() - at.to_utc());
    let due = age.is_none_or(|age| {
        age >= SNAPSHOT_EVERY
            || (age >= SNAPSHOT_SETTLE && changed.load(std::sync::atomic::Ordering::Relaxed))
    });
    let waited = snapshot_tried.is_none_or(|at| at.elapsed() >= SNAPSHOT_RETRY);
    if due && waited {
        *snapshot_tried = Some(Instant::now());
        let was_changed = changed.swap(false, std::sync::atomic::Ordering::Relaxed);
        let copied = crate::snapshot::copy_offsite(state, store).await;
        if copied.is_err() && was_changed {
            changed.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        match copied {
            Ok(()) => {
                let now = chrono::Utc::now().to_rfc3339();
                let _ = settings::set(&state.db, settings::SNAPSHOT_AT, now.as_bytes()).await;
                let _ = settings::remove(&state.db, settings::SNAPSHOT_ERROR).await;
                *snapshot_tried = None;
            }
            Err(e) => {
                eprintln!("Copying this server's own data off the server failed: {e}");
                let _ = settings::set(&state.db, settings::SNAPSHOT_ERROR, e.as_bytes()).await;
            }
        }
    }
}

/// Keep the storage in step with the backups, for as long as the server
/// runs.
pub async fn run(state: actix_web::web::Data<AppState>) {
    let mut snapshot_tried = None;
    let mut wake = state.offsite_wake.subscribe();
    loop {
        if let Some(store) = configured(&state).await {
            round(&state, &store, &mut snapshot_tried).await;
        } else {
            snapshot_tried = None;
        }
        // Sooner when a backup has just finished or the storage changed.
        let _ = tokio::time::timeout(Duration::from_secs(60), wake.changed()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Store {
        Store {
            endpoint: "s3.example.com/".to_string(),
            region: " ".to_string(),
            bucket: "my-backups".to_string(),
            prefix: "/merkeb/prod/".to_string(),
            access_key: "AKIDEXAMPLE".to_string(),
            secret_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_string(),
        }
    }

    #[test]
    fn what_was_typed_is_tidied_or_refused() {
        let tidy = store().checked().unwrap();
        assert_eq!(tidy.endpoint, "https://s3.example.com");
        assert_eq!(tidy.region, "us-east-1");
        assert_eq!(tidy.prefix, "merkeb/prod");
        assert_eq!(tidy.path("a/b.dump"), "/my-backups/merkeb/prod/a/b.dump");

        let mut bad = store();
        bad.bucket = "My Bucket".to_string();
        assert!(bad.checked().is_err());
        let mut bad = store();
        bad.endpoint = "https://s3.example.com/bucket".to_string();
        assert!(bad.checked().is_err());
        let mut bad = store();
        bad.secret_key = String::new();
        assert!(bad.checked().is_err());
        let mut bad = store();
        bad.endpoint = "ftp://s3.example.com".to_string();
        assert!(bad.checked().is_err());
    }

    #[test]
    fn signing_follows_the_published_example() {
        // The key derivation example from the AWS signing documentation.
        let mut signing = hmac(b"AWS4wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY", "20120215");
        for part in ["us-east-1", "iam", "aws4_request"] {
            signing = hmac(&signing, part);
        }
        assert_eq!(
            hex(&signing),
            "f4780e2d9f65fa895f9c67b32ce1baf0b0d8a43505a000a1a9e090d414db404d"
        );
        assert_eq!(encode("a b/c~d", true), "a%20b/c~d");
        assert_eq!(encode("a/b", false), "a%2Fb");
        assert_eq!(
            element("<R><UploadId>abc</UploadId></R>", "UploadId").unwrap(),
            "abc"
        );
        assert_eq!(
            refusal(
                reqwest::StatusCode::FORBIDDEN,
                "<Error><Code>AccessDenied</Code><Message>No</Message></Error>"
            ),
            "403 Forbidden: AccessDenied: No"
        );
    }

    /// Against a real storage service. Run with the service's address in
    /// MERKEB_TEST_S3 (`endpoint,bucket,access key,secret key`):
    /// `cargo test -p merkebd -- --ignored a_real_storage`.
    #[tokio::test]
    #[ignore = "needs a storage service"]
    async fn a_real_storage_takes_and_returns_files() {
        let given = std::env::var("MERKEB_TEST_S3").expect("MERKEB_TEST_S3 is not set");
        let parts: Vec<&str> = given.split(',').collect();
        let store = Store {
            endpoint: parts[0].to_string(),
            region: String::new(),
            bucket: parts[1].to_string(),
            prefix: "merkeb test/run".replace(' ', "-"),
            access_key: parts[2].to_string(),
            secret_key: parts[3].to_string(),
        }
        .checked()
        .unwrap();
        store.check().await.unwrap();

        let dir = std::env::temp_dir().join(format!("merkeb-s3-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        // One that goes up whole, and one that goes up in three parts.
        for (name, size) in [
            ("small.dump", 70_000usize),
            ("large.dump", 2 * PART as usize + 12_345),
        ] {
            let content: Vec<u8> = (0..size).map(|i| (i * 31 % 251) as u8).collect();
            let source = dir.join(name);
            std::fs::write(&source, &content).unwrap();
            let key = format!("databases/{name}");
            store.put_file(&key, &source).await.unwrap();
            let back = dir.join(format!("{name}.back"));
            assert_eq!(store.get_file(&key, &back).await.unwrap(), size as u64);
            assert!(
                std::fs::read(&back).unwrap() == content,
                "{name} came back changed"
            );
            store.delete(&key).await.unwrap();
            let gone = store.get_file(&key, &back).await.unwrap_err();
            assert!(gone.contains("404"), "{gone}");
            // Removing what is not there is not an error.
            store.delete(&key).await.unwrap();
        }

        // The wrong secret is refused, and the answer says so.
        let mut stranger = store.clone();
        stranger.secret_key = "not-the-secret".to_string();
        let refused = stranger.check().await.unwrap_err();
        assert!(refused.contains("403"), "{refused}");
        let _ = std::fs::remove_dir_all(dir);
    }
}
