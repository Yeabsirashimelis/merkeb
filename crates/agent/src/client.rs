use crate::config::AgentConfig;
use anyhow::{Context, Result};
use futures_util::StreamExt;
use reqwest::{Client, RequestBuilder, Response};
use shared::database::{DatabaseReport, JobResult};
use shared::{AGENT_KEY_HEADER, AgentReport, ErrorBody, LogLine, SpecResponse};
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

/// Longest silence accepted in the middle of a download.
const STALL: Duration = Duration::from_secs(60);

/// The server answered, and the answer was a refusal.
#[derive(Debug)]
pub struct Rejected {
    pub status: reqwest::StatusCode,
    pub message: String,
}

impl Rejected {
    /// Whether sending the same request again can never work.
    pub fn is_final(&self) -> bool {
        self.status.is_client_error() && !matches!(self.status.as_u16(), 401 | 403 | 408 | 429)
    }
}

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "server answered {}: {}", self.status, self.message)
    }
}

impl std::error::Error for Rejected {}

/// HTTP client for the agent side of the merkebd API.
#[derive(Clone)]
pub struct ServerClient {
    http: Client,
    base: String,
    api_key: String,
}

impl ServerClient {
    pub fn new(config: &AgentConfig) -> Result<Self> {
        let mut builder = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .danger_accept_invalid_certs(config.insecure);

        if let Some(path) = &config.ca_cert {
            let pem = std::fs::read(path)
                .with_context(|| format!("Failed to read CA certificate {}", path.display()))?;
            let cert = reqwest::Certificate::from_pem(&pem)
                .with_context(|| format!("Invalid CA certificate {}", path.display()))?;
            // That certificate and no other.
            builder = builder
                .tls_built_in_root_certs(false)
                .add_root_certificate(cert);
        }

        Ok(Self {
            http: builder.build().context("Failed to build HTTP client")?,
            base: config.server.clone(),
            api_key: config.api_key.clone(),
        })
    }

    fn request(&self, builder: RequestBuilder) -> RequestBuilder {
        builder.header(AGENT_KEY_HEADER, &self.api_key)
    }

    /// Turn a non-success response into an error carrying the server's message.
    async fn check(response: Response) -> Result<Response> {
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status();
        let message = match response.json::<ErrorBody>().await {
            Ok(body) => body.error,
            Err(_) => "no details".to_string(),
        };
        Err(Rejected { status, message }.into())
    }

    /// Fetch what this agent should run. With a `revision` the server holds
    /// the request open for up to `wait_secs` until something changes.
    pub async fn spec(&self, revision: Option<u64>, wait_secs: u64) -> Result<SpecResponse> {
        let mut url = format!("{}/agent/spec?wait={wait_secs}", self.base);
        if let Some(revision) = revision {
            url.push_str(&format!("&revision={revision}"));
        }
        let response = self
            .request(self.http.get(url))
            .timeout(Duration::from_secs(wait_secs + 15))
            .send()
            .await?;
        Ok(Self::check(response).await?.json().await?)
    }

    pub async fn report(&self, report: &AgentReport) -> Result<()> {
        let response = self
            .request(self.http.post(format!("{}/agent/report", self.base)))
            .timeout(Duration::from_secs(20))
            .json(report)
            .send()
            .await?;
        Self::check(response).await?;
        Ok(())
    }

    pub async fn push_logs(&self, lines: &[LogLine]) -> Result<()> {
        let response = self
            .request(self.http.post(format!("{}/agent/logs", self.base)))
            .timeout(Duration::from_secs(20))
            .json(lines)
            .send()
            .await?;
        Self::check(response).await?;
        Ok(())
    }

    /// Download a release archive to `dest`.
    pub async fn download_release(&self, release_id: Uuid, dest: &Path) -> Result<u64> {
        self.download(
            format!("{}/agent/releases/{release_id}/artifact", self.base),
            dest,
        )
        .await
    }

    /// Download a database backup to `dest`.
    pub async fn download_backup(&self, backup_id: Uuid, dest: &Path) -> Result<u64> {
        self.download(format!("{}/agent/backups/{backup_id}", self.base), dest)
            .await
    }

    /// Send a finished database backup.
    pub async fn upload_backup(&self, backup_id: Uuid, file: &Path) -> Result<()> {
        let body = tokio::fs::File::open(file)
            .await
            .with_context(|| format!("Failed to open {}", file.display()))?;
        // Generous, but finite: ten minutes, plus time for the size at a
        // slow 100 KB a second.
        let size = body.metadata().await.map(|meta| meta.len()).unwrap_or(0);
        let limit = Duration::from_secs(600 + size / 100_000);
        let response = self
            .request(
                self.http
                    .put(format!("{}/agent/backups/{backup_id}", self.base)),
            )
            .body(body)
            .timeout(limit)
            .send()
            .await?;
        Self::check(response).await?;
        Ok(())
    }

    async fn post_json<T: serde::Serialize>(&self, path: String, body: &T) -> Result<()> {
        let response = self
            .request(self.http.post(format!("{}{path}", self.base)))
            .timeout(Duration::from_secs(20))
            .json(body)
            .send()
            .await?;
        Self::check(response).await?;
        Ok(())
    }

    /// Say how a run of a scheduled job ended.
    pub async fn job_run(&self, report: &shared::JobRunReport) -> Result<()> {
        self.post_json("/agent/jobs/runs".to_string(), report).await
    }

    pub async fn database_status(
        &self,
        database_id: Uuid,
        status: &str,
        message: Option<String>,
        port: Option<i64>,
    ) -> Result<()> {
        let report = DatabaseReport {
            status: status.to_string(),
            message,
            port,
        };
        self.post_json(format!("/agent/databases/{database_id}/status"), &report)
            .await
    }

    /// How far a backup is, or `None` when the server no longer has it.
    pub async fn backup_state(
        &self,
        backup_id: Uuid,
    ) -> Result<Option<shared::database::BackupState>> {
        let response = self
            .request(
                self.http
                    .get(format!("{}/agent/backups/{backup_id}/state", self.base)),
            )
            .timeout(Duration::from_secs(20))
            .send()
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(Self::check(response).await?.json().await?))
    }

    pub async fn backup_failed(&self, backup_id: Uuid, message: String) -> Result<()> {
        let result = JobResult {
            ok: false,
            message: Some(message),
        };
        self.post_json(format!("/agent/backups/{backup_id}/failed"), &result)
            .await
    }

    /// Ask whether a restore may take the step that cannot be taken back.
    /// `false` when it was cancelled meanwhile.
    pub async fn restore_begin(&self, restore_id: Uuid) -> Result<bool> {
        let response = self
            .request(
                self.http
                    .post(format!("{}/agent/restores/{restore_id}/begin", self.base)),
            )
            .timeout(Duration::from_secs(20))
            .send()
            .await?;
        match Self::check(response).await {
            Ok(_) => Ok(true),
            Err(e) => match e.downcast_ref::<Rejected>() {
                // A control server from before restores could be cancelled
                // has no such address, and says so without a message of
                // its own. There is nothing to ask it.
                Some(rejected)
                    if rejected.status.as_u16() == 404 && rejected.message == "no details" =>
                {
                    Ok(true)
                }
                Some(rejected) if rejected.is_final() => Ok(false),
                _ => Err(e),
            },
        }
    }

    pub async fn restore_done(
        &self,
        restore_id: Uuid,
        ok: bool,
        message: Option<String>,
    ) -> Result<()> {
        self.post_json(
            format!("/agent/restores/{restore_id}"),
            &JobResult { ok, message },
        )
        .await
    }

    async fn download(&self, url: String, dest: &Path) -> Result<u64> {
        let sent = tokio::time::timeout(STALL, self.request(self.http.get(url)).send())
            .await
            .context("The server did not answer")??;
        let response = Self::check(sent).await?;

        let mut file = tokio::fs::File::create(dest)
            .await
            .with_context(|| format!("Failed to create {}", dest.display()))?;
        let mut stream = response.bytes_stream();
        let mut size = 0u64;
        loop {
            let next = tokio::time::timeout(STALL, stream.next())
                .await
                .context("Download stalled")?;
            let Some(chunk) = next else { break };
            let chunk = chunk.context("Download interrupted")?;
            size += chunk.len() as u64;
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        Ok(size)
    }
}
