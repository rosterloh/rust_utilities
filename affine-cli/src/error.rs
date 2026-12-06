//! Structured failures. Every error the CLI reports carries a stable `code`, whether
//! retrying could help, and what to do next, so scripts and agents can branch on it
//! instead of parsing prose.

use std::fmt;

use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct CliError {
    pub code: &'static str,
    pub message: String,
    pub retryable: bool,
    pub guidance: Option<String>,
}

impl CliError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: false,
            guidance: None,
        }
    }

    pub fn retryable(mut self) -> Self {
        self.retryable = true;
        self
    }

    pub fn guidance(mut self, guidance: impl Into<String>) -> Self {
        self.guidance = Some(guidance.into());
        self
    }

    pub fn to_json(&self) -> Value {
        json!({
            "ok": false,
            "code": self.code,
            "message": self.message,
            "retryable": self.retryable,
            "guidance": self.guidance,
        })
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

/// Shorthand for `Err(CliError::new(code, message).into())`.
#[macro_export]
macro_rules! fail {
    ($code:expr, $($arg:tt)*) => {
        return Err($crate::error::CliError::new($code, format!($($arg)*)).into())
    };
}

/// Turn any error into the structured shape, classifying the common unstructured
/// cases (network, timeouts, auth) so they still get a useful code.
pub fn classify(err: &anyhow::Error) -> CliError {
    if let Some(cli) = err.chain().find_map(|e| e.downcast_ref::<CliError>()) {
        let mut cli = cli.clone();
        let full = format!("{err:#}");
        if full != cli.message {
            cli.message = full;
        }
        return cli;
    }
    let message = format!("{err:#}");
    let lower = message.to_lowercase();
    if err
        .chain()
        .any(|e| e.downcast_ref::<reqwest::Error>().is_some())
        || lower.contains("failed to connect")
        || lower.contains("connection refused")
    {
        return CliError::new("upstream_unavailable", message)
            .retryable()
            .guidance("Check the server URL and that AFFiNE is reachable, then retry.");
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        return CliError::new("timeout", message).retryable().guidance(
            "Read back the affected document before retrying a write; it may have been applied.",
        );
    }
    if lower.contains("unauthenticated")
        || lower.contains("http 401")
        || lower.contains("not logged in")
        || lower.contains("no authentication configured")
    {
        return CliError::new("auth_required", message)
            .guidance("Run `affine-cli auth login` or pass --token.");
    }
    if lower.contains("forbidden") || lower.contains("http 403") || lower.contains("access denied")
    {
        return CliError::new("permission_denied", message);
    }
    if lower.contains("not found") {
        return CliError::new("not_found", message);
    }
    CliError::new("error", message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_structured_code_through_context() {
        let err = anyhow::Error::from(CliError::new("doc_not_found", "missing").retryable())
            .context("reading doc");
        let cli = classify(&err);
        assert_eq!(cli.code, "doc_not_found");
        assert!(cli.retryable);
        assert!(cli.message.contains("reading doc"));
    }

    #[test]
    fn classifies_timeouts() {
        let err = anyhow::anyhow!("timed out waiting for ack on space:load-doc");
        assert_eq!(classify(&err).code, "timeout");
    }
}
