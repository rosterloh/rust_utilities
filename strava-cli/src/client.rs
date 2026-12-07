use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use reqwest::{Client, StatusCode};
use serde_json::Value;

use crate::config::ConfigFile;

const API_BASE: &str = "https://www.strava.com/api/v3";
const TOKEN_URL: &str = "https://www.strava.com/oauth/token";

pub struct StravaClient {
    http: Client,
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
            http: Client::new(),
            config,
            client_id,
            client_secret,
        }
    }

    pub fn config(&self) -> &ConfigFile {
        &self.config
    }

    /// Exchanges an OAuth authorization code for tokens after `auth login`.
    pub async fn exchange_code(&mut self, code: &str) -> Result<()> {
        let resp = self
            .http
            .post(TOKEN_URL)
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
        Ok(())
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
            .post(TOKEN_URL)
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

    fn store_token_response(&mut self, body: &Value) -> Result<()> {
        self.config.access_token = body
            .get("access_token")
            .and_then(Value::as_str)
            .map(String::from);
        self.config.refresh_token = body
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(String::from);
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
            ("per_page".to_string(), per_page.to_string()),
            ("page".to_string(), page.to_string()),
        ];
        if let Some(after) = after {
            query.push(("after".to_string(), after.to_string()));
        }
        if let Some(before) = before {
            query.push(("before".to_string(), before.to_string()));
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

    #[test]
    fn store_token_response_rejects_missing_access_token() {
        let mut client = StravaClient::new(ConfigFile::default(), "id".into(), "secret".into());
        let body = json!({ "refresh_token": "def" });
        let result = client.store_token_response(&body);
        assert!(result.is_err());
    }
}
