use crate::auth::{self, Credentials, DEFAULT_SERVER};
use anyhow::{Context, Result, anyhow};
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;
use shared::ErrorBody;
use std::fmt;
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

/// A request the server rejected, with the message it gave.
#[derive(Debug)]
pub struct ApiFailure {
    pub status: StatusCode,
    pub message: String,
    /// The version the server said it is. `None` from a server that does
    /// not say, which is one from before 1.2.
    pub server_version: Option<String>,
}

impl ApiFailure {
    /// What to do when this failure may come from the CLI and the server
    /// being different versions: one of them asked for, or answered with,
    /// something the other does not know.
    pub fn version_advice(&self) -> Option<String> {
        if !matches!(
            self.status,
            StatusCode::NOT_FOUND
                | StatusCode::METHOD_NOT_ALLOWED
                | StatusCode::BAD_REQUEST
                | StatusCode::UNPROCESSABLE_ENTITY
                | StatusCode::UPGRADE_REQUIRED
                | StatusCode::NOT_IMPLEMENTED
        ) {
            return None;
        }
        let mine = crate::releases::VERSION;
        match self.server_version.as_deref() {
            None => Some(format!(
                "The server is an older version than this CLI ({mine}), which may be why. Upgrade it with `merkeb server upgrade <user@host>`."
            )),
            Some(theirs) if crate::releases::minor_is_newer(mine, theirs) => Some(format!(
                "The server runs merkeb {theirs}, older than this CLI ({mine}), which may be why. Upgrade it with `merkeb server upgrade <user@host>`."
            )),
            Some(theirs) if crate::releases::minor_is_newer(theirs, mine) => Some(format!(
                "The server runs merkeb {theirs}, newer than this CLI ({mine}), which may be why. Upgrade the CLI with `merkeb upgrade`."
            )),
            Some(_) => None,
        }
    }
}

impl fmt::Display for ApiFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ApiFailure {}

/// Build an HTTP client that trusts what the stored login says to trust.
pub fn http_client(creds: &Credentials) -> Result<Client> {
    let mut builder = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .danger_accept_invalid_certs(creds.accept_invalid_certs.unwrap_or(false));

    if let Some(pem) = &creds.ca_cert {
        let cert = reqwest::Certificate::from_pem(pem.as_bytes())
            .context("The stored server certificate is invalid. Log in again.")?;
        // That certificate and no other: one a public authority issued
        // for the same name is not what was pinned.
        builder = builder
            .tls_built_in_root_certs(false)
            .add_root_certificate(cert);
    }
    builder.build().context("Failed to build HTTP client")
}

/// How often a connection that could not be made is tried again.
const CONNECT_ATTEMPTS: u64 = 4;

/// Client for the merkebd API.
pub struct ApiClient {
    http: Client,
    base: String,
    token: Option<String>,
    /// Sent with every request, besides the login.
    headers: Vec<(&'static str, String)>,
}

impl ApiClient {
    /// A client for the server and account of the stored login.
    pub fn from_login() -> Result<Self> {
        let creds = auth::require_login()?;
        Self::with_credentials(&creds)
    }

    pub fn with_credentials(creds: &Credentials) -> Result<Self> {
        Ok(Self {
            http: http_client(creds)?,
            base: creds
                .server
                .clone()
                .unwrap_or_else(|| DEFAULT_SERVER.to_string())
                .trim_end_matches('/')
                .to_string(),
            token: creds.token.clone(),
            headers: Vec::new(),
        })
    }

    /// Send a header with every request.
    pub fn with_header(mut self, name: &'static str, value: &str) -> Self {
        self.headers.push((name, value.to_string()));
        self
    }

    pub fn server(&self) -> &str {
        &self.base
    }

    /// Pass a request on and give back the server's answer as it is, a
    /// refusal included. The dashboard's page talks to the server this way.
    pub async fn forward(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<(u16, Vec<u8>)> {
        let mut builder = self.request(method, path);
        if let Some(body) = body {
            builder = builder
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body);
        }
        match self.send(builder).await {
            Ok(response) => {
                let status = response.status().as_u16();
                let body = response
                    .bytes()
                    .await
                    .context("The server's answer broke off")?;
                Ok((status, body.to_vec()))
            }
            Err(e) => match e.downcast_ref::<ApiFailure>() {
                Some(refused) => Ok((
                    refused.status.as_u16(),
                    serde_json::to_vec(&ErrorBody {
                        error: refused.message.clone(),
                    })?,
                )),
                None => Err(e),
            },
        }
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        let mut builder = self
            .http
            .request(method, format!("{}{}", self.base, path))
            .timeout(Duration::from_secs(30))
            .header(shared::VERSION_HEADER, crate::releases::VERSION);
        for (name, value) in &self.headers {
            builder = builder.header(*name, value);
        }
        match &self.token {
            Some(token) => builder.bearer_auth(token),
            None => builder,
        }
    }

    async fn send(&self, mut builder: RequestBuilder) -> Result<Response> {
        // A connection that could not be made sent nothing, so whatever the
        // request was, it is safe to make it again. On a poor line this is
        // the difference between a deploy that works and one that does not.
        let mut attempt: u64 = 1;
        let sent = loop {
            let again = builder.try_clone();
            match (builder.send().await, again) {
                (Err(e), Some(again)) if e.is_connect() && attempt < CONNECT_ATTEMPTS => {
                    tokio::time::sleep(Duration::from_secs(attempt)).await;
                    attempt += 1;
                    builder = again;
                }
                (result, _) => break result,
            }
        };
        self.settle(sent).await
    }

    /// Turn what came back, or did not, into a response or the reason.
    async fn settle(&self, sent: reqwest::Result<Response>) -> Result<Response> {
        let response = sent.map_err(|e| {
            let detail = error_chain(&e);
            if detail.contains("certificate") {
                anyhow!(
                    "The server at {} uses a certificate this computer does not trust.\n  Log in again with `--ca-cert <file>` (the server's certificate), or run `merkeb server add` to fetch it.",
                    self.base
                )
            } else if detail.contains("invalid HTTP version") && self.base.starts_with("http://") {
                anyhow!(
                    "The server at {} did not answer in plain HTTP. It probably uses HTTPS: log in with an https:// address.",
                    self.base
                )
            } else if e.is_connect() || e.is_timeout() {
                anyhow!(
                    "Cannot reach the server at {}. Check your connection and that the server is running.",
                    self.base
                )
            } else {
                anyhow!("Request to {} failed: {e}", self.base)
            }
        })?;

        if response.status().is_success() {
            return Ok(response);
        }

        let status = response.status();
        let server_version = response
            .headers()
            .get(shared::VERSION_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let message = match response.json::<ErrorBody>().await {
            Ok(body) => body.error,
            Err(_) => format!("The server answered {status}"),
        };
        Err(ApiFailure {
            status,
            message,
            server_version,
        }
        .into())
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let response = self.send(self.request(Method::GET, path)).await?;
        response
            .json()
            .await
            .context("Unexpected response from the server")
    }

    pub async fn post<B: Serialize, T: DeserializeOwned>(&self, path: &str, body: &B) -> Result<T> {
        let response = self
            .send(self.request(Method::POST, path).json(body))
            .await?;
        response
            .json()
            .await
            .context("Unexpected response from the server")
    }

    /// POST with one more header.
    pub async fn post_with<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
        header: (&str, String),
    ) -> Result<T> {
        let response = self
            .send(
                self.request(Method::POST, path)
                    .header(header.0, header.1)
                    .json(body),
            )
            .await?;
        response
            .json()
            .await
            .context("Unexpected response from the server")
    }

    /// POST with no request body.
    pub async fn post_empty<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let response = self.send(self.request(Method::POST, path)).await?;
        response
            .json()
            .await
            .context("Unexpected response from the server")
    }

    pub async fn put<B: Serialize, T: DeserializeOwned>(&self, path: &str, body: &B) -> Result<T> {
        let response = self
            .send(self.request(Method::PUT, path).json(body))
            .await?;
        response
            .json()
            .await
            .context("Unexpected response from the server")
    }

    /// DELETE that returns a JSON document.
    pub async fn delete_json<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let response = self.send(self.request(Method::DELETE, path)).await?;
        response
            .json()
            .await
            .context("Unexpected response from the server")
    }

    pub async fn delete(&self, path: &str) -> Result<()> {
        self.send(self.request(Method::DELETE, path)).await?;
        Ok(())
    }

    /// Upload a file as it is, without holding it in memory.
    pub async fn upload<T: DeserializeOwned>(&self, path: &str, file: &Path) -> Result<T> {
        // A file that is being read cannot be sent a second time, so a
        // connection that could not be made is tried again from here.
        let mut attempt: u64 = 1;
        let sent = loop {
            let body = tokio::fs::File::open(file)
                .await
                .with_context(|| format!("Could not open {}", file.display()))?;
            let size = body.metadata().await.map(|meta| meta.len()).ok();
            let mut builder = self
                .request(Method::PUT, path)
                .timeout(Duration::from_secs(6 * 60 * 60))
                .header("content-type", "application/octet-stream");
            if let Some(size) = size {
                builder = builder.header("content-length", size);
            }
            match builder.body(body).send().await {
                Err(e) if e.is_connect() && attempt < CONNECT_ATTEMPTS => {
                    tokio::time::sleep(Duration::from_secs(attempt)).await;
                    attempt += 1;
                }
                result => break result,
            }
        };
        let response = self.settle(sent).await?;
        response
            .json()
            .await
            .context("Unexpected response from the server")
    }

    /// Download to a file. Returns the number of bytes written.
    pub async fn download(&self, path: &str, to: &Path) -> Result<u64> {
        let builder = self
            .request(Method::GET, path)
            .timeout(Duration::from_secs(6 * 60 * 60));
        let mut response = self.send(builder).await?;
        let partial = to.with_extension("part");
        let mut file = tokio::fs::File::create(&partial)
            .await
            .with_context(|| format!("Could not create {}", partial.display()))?;
        let mut size = 0u64;
        let written: Result<()> = async {
            while let Some(chunk) = response.chunk().await.context("Download interrupted")? {
                size += chunk.len() as u64;
                file.write_all(&chunk).await?;
            }
            file.flush().await?;
            Ok(())
        }
        .await;
        drop(file);
        if let Err(e) = written {
            let _ = tokio::fs::remove_file(&partial).await;
            return Err(e);
        }
        tokio::fs::rename(&partial, to)
            .await
            .with_context(|| format!("Could not write {}", to.display()))?;
        Ok(size)
    }
}

/// Whether an error is the server saying "not found".
pub fn is_not_found(err: &anyhow::Error) -> bool {
    err.downcast_ref::<ApiFailure>()
        .is_some_and(|f| f.status == StatusCode::NOT_FOUND)
}

/// The error and everything that caused it, as one line.
fn error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(status: StatusCode, server_version: Option<&str>) -> ApiFailure {
        ApiFailure {
            status,
            message: String::new(),
            server_version: server_version.map(str::to_string),
        }
    }

    #[test]
    fn a_failure_between_two_versions_says_which_to_upgrade() {
        let mine = crate::releases::VERSION;
        // A server from before it said its version.
        let advice = failure(StatusCode::NOT_FOUND, None).version_advice();
        assert!(advice.unwrap().contains("merkeb server upgrade"));
        let advice = failure(StatusCode::NOT_FOUND, Some("0.9.0")).version_advice();
        assert!(advice.unwrap().contains("merkeb server upgrade"));
        let advice = failure(StatusCode::BAD_REQUEST, Some("99.0.0")).version_advice();
        assert!(advice.unwrap().contains("`merkeb upgrade`"));
        // The same version, or a failure that has nothing to do with it.
        assert!(
            failure(StatusCode::NOT_FOUND, Some(mine))
                .version_advice()
                .is_none()
        );
        assert!(
            failure(StatusCode::FORBIDDEN, Some("0.9.0"))
                .version_advice()
                .is_none()
        );
    }
}
