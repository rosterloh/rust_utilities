use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use reqwest::{Client, StatusCode};
use serde_json::Value;

use crate::config::ConfigFile;

const API_BASE: &str = "https://www.strava.com/api/v3";
const OAUTH_BASE: &str = "https://www.strava.com/oauth";

pub struct StravaClient {
    http: Client,
    oauth_base: String,
    config: ConfigFile,
    client_id: String,
    client_secret: String,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before unix epoch")
        .as_secs()
}

/// True if `scope` is in Strava's granted list (space-delimited per docs; commas accepted too).
pub fn has_scope(granted: &str, scope: &str) -> bool {
    granted.split([' ', ',']).any(|s| s == scope)
}

/// Turns a non-2xx response into a helpful message, special-casing 401.
async fn check_status(resp: reqwest::Response, action: &str) -> Result<reqwest::Response> {
    if resp.status() == StatusCode::UNAUTHORIZED {
        bail!("not authenticated with Strava; run `strava-cli auth login`");
    }
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("{action} failed: {status} {body}");
    }
    Ok(resp)
}

impl StravaClient {
    pub fn new(config: ConfigFile, client_id: String, client_secret: String) -> Self {
        Self {
            // Client::new() panics on the same TLS init failure, so expect keeps behaviour.
            http: Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(60))
                .build()
                .expect("failed to initialise HTTP client"),
            oauth_base: OAUTH_BASE.to_string(),
            config,
            client_id,
            client_secret,
        }
    }

    pub fn config(&self) -> &ConfigFile {
        &self.config
    }

    /// Exchanges an OAuth authorization code for tokens after `auth login`; returns the granted scopes.
    pub async fn exchange_code(&mut self, code: &str) -> Result<Option<String>> {
        let resp = self
            .http
            .post(format!("{}/token", self.oauth_base))
            .form(&[
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.as_str()),
                ("code", code),
                ("grant_type", "authorization_code"),
            ])
            .send()
            .await
            .context("failed to reach Strava token endpoint")?;
        let resp = check_status(resp, "code exchange").await?;
        let body: Value = resp.json().await.context("invalid token response")?;
        self.store_token_response(&body)?;
        Ok(body.get("scope").and_then(Value::as_str).map(String::from))
    }

    /// Refreshes the access token if it's missing or expired.
    pub async fn ensure_fresh_token(&mut self) -> Result<()> {
        if !self.config.needs_refresh(now_unix()) {
            return Ok(());
        }
        let refresh_token = self
            .config
            .refresh_token
            .clone()
            .ok_or_else(|| anyhow::anyhow!("not authenticated with Strava; run `strava-cli auth login`"))?;

        let resp = self
            .http
            .post(format!("{}/token", self.oauth_base))
            .form(&[
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.as_str()),
                ("refresh_token", refresh_token.as_str()),
                ("grant_type", "refresh_token"),
            ])
            .send()
            .await
            .context("failed to reach Strava token endpoint")?;
        let resp = check_status(resp, "token refresh").await?;
        let body: Value = resp.json().await.context("invalid token response")?;
        self.store_token_response(&body)?;
        Ok(())
    }

    /// Revokes `token` on Strava; revoking either token also revokes its pair.
    pub async fn revoke_token(&self, token: &str) -> Result<()> {
        let resp = self
            .http
            .post(format!("{}/revoke", self.oauth_base))
            .basic_auth(&self.client_id, Some(&self.client_secret))
            .form(&[("token", token)])
            .send()
            .await
            .context("failed to reach Strava revoke endpoint")?;
        // Not check_status: a 401 here means bad client credentials, not a missing login.
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            bail!("token revoke failed: {status} {body}");
        }
        Ok(())
    }

    fn store_token_response(&mut self, body: &Value) -> Result<()> {
        self.config.access_token = body
            .get("access_token")
            .and_then(Value::as_str)
            .map(String::from);
        if let Some(refresh) = body.get("refresh_token").and_then(Value::as_str) {
            self.config.refresh_token = Some(refresh.to_owned());
        }
        self.config.access_token_expires_at = body.get("expires_at").and_then(Value::as_u64);
        if self.config.access_token.is_none() {
            bail!("Strava token response missing access_token");
        }
        Ok(())
    }

    pub async fn list_activities(
        &mut self,
        after: Option<i64>,
        before: Option<i64>,
        per_page: u32,
        page: u32,
    ) -> Result<Value> {
        self.ensure_fresh_token().await?;
        let token = self.bearer_token()?;

        let mut query = vec![
            ("per_page", per_page.to_string()),
            ("page", page.to_string()),
        ];
        if let Some(after) = after {
            query.push(("after", after.to_string()));
        }
        if let Some(before) = before {
            query.push(("before", before.to_string()));
        }

        let resp = self
            .http
            .get(format!("{API_BASE}/athlete/activities"))
            .bearer_auth(token)
            .query(&query)
            .send()
            .await
            .context("failed to reach Strava activities endpoint")?;
        let resp = check_status(resp, "list activities").await?;
        resp.json().await.context("invalid activities response")
    }

    pub async fn get_activity(&mut self, id: u64) -> Result<Value> {
        self.ensure_fresh_token().await?;
        let token = self.bearer_token()?;

        let resp = self
            .http
            .get(format!("{API_BASE}/activities/{id}"))
            .bearer_auth(token)
            .send()
            .await
            .context("failed to reach Strava activity endpoint")?;
        let resp = check_status(resp, "get activity").await?;
        resp.json().await.context("invalid activity response")
    }

    fn bearer_token(&self) -> Result<String> {
        self.config
            .access_token
            .clone()
            .ok_or_else(|| anyhow::anyhow!("not authenticated with Strava; run `strava-cli auth login`"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn store_token_response_populates_config() {
        let mut client = StravaClient::new(ConfigFile::default(), "id".into(), "secret".into());
        let body = json!({
            "access_token": "abc",
            "refresh_token": "def",
            "expires_at": 1_700_000_000u64,
        });
        client.store_token_response(&body).expect("should store token");
        assert_eq!(client.config.access_token.as_deref(), Some("abc"));
        assert_eq!(client.config.refresh_token.as_deref(), Some("def"));
        assert_eq!(client.config.access_token_expires_at, Some(1_700_000_000));
    }

    /// Serves one canned HTTP response on a random port; the handle yields the raw request.
    fn fake_server(response: String) -> (String, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/oauth", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&req).to_ascii_lowercase();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let len = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .map_or(0, |v| v.trim().parse().unwrap());
                    if body.len() >= len {
                        break;
                    }
                }
            }
            stream.write_all(response.as_bytes()).unwrap();
            String::from_utf8_lossy(&req).into_owned()
        });
        (base, handle)
    }

    fn client_for(base: String) -> StravaClient {
        let mut client = StravaClient::new(ConfigFile::default(), "id".into(), "secret".into());
        client.oauth_base = base;
        client
    }

    #[tokio::test]
    async fn revoke_sends_basic_auth_and_token() {
        let (base, server) = fake_server("HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n".into());
        client_for(base)
            .revoke_token("tok")
            .await
            .expect("revoke should succeed");
        let req = server.join().unwrap();
        assert!(req.starts_with("POST /oauth/revoke "), "{req}");
        // base64("id:secret")
        assert!(
            req.lines()
                .any(|l| l.to_ascii_lowercase().starts_with("authorization:")
                    && l.ends_with("Basic aWQ6c2VjcmV0")),
            "{req}"
        );
        assert!(req.ends_with("\r\n\r\ntoken=tok"), "{req}");
    }

    #[tokio::test]
    async fn revoke_reports_server_error() {
        let (base, server) =
            fake_server("HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\n\r\n".into());
        assert!(client_for(base).revoke_token("tok").await.is_err());
        server.join().unwrap();
    }

    #[tokio::test]
    async fn exchange_code_returns_granted_scope() {
        let body = r#"{"access_token":"a","refresh_token":"r","expires_at":1,"scope":"read activity:read"}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        let (base, server) = fake_server(response);
        let mut client = client_for(base);
        let scope = client
            .exchange_code("code")
            .await
            .expect("exchange should succeed");
        assert_eq!(scope.as_deref(), Some("read activity:read"));
        assert_eq!(client.config.access_token.as_deref(), Some("a"));
        assert!(server.join().unwrap().starts_with("POST /oauth/token "));
    }

    #[test]
    fn has_scope_matches_whole_entries() {
        assert!(has_scope("read activity:read_all", "activity:read_all"));
        assert!(has_scope("read,activity:read_all", "activity:read_all"));
        assert!(!has_scope("read activity:read", "activity:read_all"));
        assert!(!has_scope("activity:read_all", "activity:read"));
    }

    #[test]
    fn store_token_response_keeps_refresh_token_when_absent() {
        let mut client = StravaClient::new(ConfigFile::default(), "id".into(), "secret".into());
        client.config.refresh_token = Some("old".into());
        client
            .store_token_response(&json!({ "access_token": "abc" }))
            .expect("should store token");
        assert_eq!(client.config.refresh_token.as_deref(), Some("old"));
    }

    #[test]
    fn store_token_response_rejects_missing_access_token() {
        let mut client = StravaClient::new(ConfigFile::default(), "id".into(), "secret".into());
        let body = json!({ "refresh_token": "def" });
        let result = client.store_token_response(&body);
        assert!(result.is_err());
    }
}
