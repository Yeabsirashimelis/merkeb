use anyhow::Result;
use reqwest::{Client, RequestBuilder, Response};
use serde::Serialize;

use crate::auth::{get_accept_invalid_certs, get_server, get_token};

/// Authenticated HTTP client wrapper
#[allow(dead_code)]
pub struct AuthClient {
    client: Client,
    token: String,
    base_url: String,
}

#[allow(dead_code)]
impl AuthClient {
    /// Create a new authenticated client
    pub fn new() -> Result<Self> {
        let token = get_token()?;
        let base_url = get_server();
        let accept_invalid_certs = get_accept_invalid_certs();

        let client = Client::builder()
            .danger_accept_invalid_certs(accept_invalid_certs)
            .build()?;

        Ok(Self {
            client,
            token,
            base_url,
        })
    }

    /// Get the base URL for API requests
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Add authentication header to a request
    fn auth(&self, builder: RequestBuilder) -> RequestBuilder {
        builder.header("Authorization", format!("Bearer {}", self.token))
    }

    /// Send a GET request
    pub async fn get(&self, path: &str) -> Result<Response> {
        let url = format!("{}{}", self.base_url, path);
        let res = self.auth(self.client.get(&url)).send().await?;
        Ok(res)
    }

    /// Send a POST request with JSON body
    pub async fn post<T: Serialize>(&self, path: &str, body: &T) -> Result<Response> {
        let url = format!("{}{}", self.base_url, path);
        let res = self.auth(self.client.post(&url)).json(body).send().await?;
        Ok(res)
    }

    /// Send a PATCH request with JSON body
    pub async fn patch<T: Serialize>(&self, path: &str, body: &T) -> Result<Response> {
        let url = format!("{}{}", self.base_url, path);
        let res = self.auth(self.client.patch(&url)).json(body).send().await?;
        Ok(res)
    }

    /// Send a DELETE request
    pub async fn delete(&self, path: &str) -> Result<Response> {
        let url = format!("{}{}", self.base_url, path);
        let res = self.auth(self.client.delete(&url)).send().await?;
        Ok(res)
    }
}
