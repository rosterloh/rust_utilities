//! Structured failures. Every error the CLI reports carries a stable `code`, whether
//! retrying could help, and what to do next, so scripts and agents can branch on it
//! instead of parsing prose.

use std::fmt;

use serde_json::{Value, json};

macro_rules! error_codes {
    ($($variant:ident => $name:literal,)*) => {
        /// Every failure code the CLI can report. The strings are part of the CLI's
        /// output contract: add new ones, never rename.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum ErrorCode {
            $($variant,)*
        }

        impl ErrorCode {
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)*
                }
            }
        }
    };
}

error_codes! {
    AuthRequired => "auth_required",
    BlockNotFound => "block_not_found",
    CellOutOfRange => "cell_out_of_range",
    CollectionAmbiguous => "collection_ambiguous",
    CollectionNotFound => "collection_not_found",
    ColumnAmbiguous => "column_ambiguous",
    ColumnExists => "column_exists",
    ColumnNotFound => "column_not_found",
    CommentDeleteFailed => "comment_delete_failed",
    CommentResolveFailed => "comment_resolve_failed",
    CommentUpdateFailed => "comment_update_failed",
    ConfirmationMismatch => "confirmation_mismatch",
    DocCreatePartial => "doc_create_partial",
    DocInTrash => "doc_in_trash",
    DocMalformed => "doc_malformed",
    DocNotFound => "doc_not_found",
    ElementNotFound => "element_not_found",
    Error => "error",
    FolderNotFound => "folder_not_found",
    GraphqlError => "graphql_error",
    InvalidArguments => "invalid_arguments",
    InvalidCellValue => "invalid_cell_value",
    InvalidConfig => "invalid_config",
    InvalidPlacement => "invalid_placement",
    InvalidPropertyValue => "invalid_property_value",
    MarkdownEmpty => "markdown_empty",
    MarkdownLossy => "markdown_lossy",
    MindmapLocked => "mindmap_locked",
    MindmapMalformed => "mindmap_malformed",
    MindmapNotFound => "mindmap_not_found",
    NodeNotFound => "node_not_found",
    NotADatabase => "not_a_database",
    NotAFolder => "not_a_folder",
    NotAFrame => "not_a_frame",
    NotATable => "not_a_table",
    NotFound => "not_found",
    NotificationReadFailed => "notification_read_failed",
    OptionNotFound => "option_not_found",
    PermissionDenied => "permission_denied",
    PropertyAmbiguous => "property_ambiguous",
    PropertyExists => "property_exists",
    PropertyNotFound => "property_not_found",
    RateLimited => "rate_limited",
    RowNotFound => "row_not_found",
    SectionNotFound => "section_not_found",
    SettingsUpdateFailed => "settings_update_failed",
    SyncDisconnected => "sync_disconnected",
    SyncError => "sync_error",
    SyncJoinFailed => "sync_join_failed",
    SyncNotJoined => "sync_not_joined",
    SyncProtocolMismatch => "sync_protocol_mismatch",
    SyncProtocolUnsupported => "sync_protocol_unsupported",
    SyncVersionRejected => "sync_version_rejected",
    SyncVersionUnsupported => "sync_version_unsupported",
    TagAmbiguous => "tag_ambiguous",
    TagNotFound => "tag_not_found",
    Timeout => "timeout",
    UnsupportedEdit => "unsupported_edit",
    UpstreamUnavailable => "upstream_unavailable",
    ViewAmbiguous => "view_ambiguous",
    ViewNotFound => "view_not_found",
    WorkspaceRootUnavailable => "workspace_root_unavailable",
    WriteAckUncertain => "write_ack_uncertain",
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone)]
pub struct CliError {
    pub code: ErrorCode,
    pub message: String,
    pub retryable: bool,
    pub guidance: Option<String>,
}

impl CliError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: false,
            guidance: None,
        }
    }

    #[must_use]
    pub fn retryable(mut self) -> Self {
        self.retryable = true;
        self
    }

    #[must_use]
    pub fn guidance(mut self, guidance: impl Into<String>) -> Self {
        self.guidance = Some(guidance.into());
        self
    }

    pub fn to_json(&self) -> Value {
        json!({
            "ok": false,
            "code": self.code.as_str(),
            "message": self.message,
            "retryable": self.retryable,
            "guidance": self.guidance,
        })
    }

    /// Error for a failed HTTP response, classified by status.
    pub fn from_status(status: u16, message: impl Into<String>) -> Self {
        Self::with_retry(code_for_status(status), message)
    }

    /// Error for an AFFiNE error name (`DOC_NOT_FOUND`, `ACCESS_DENIED`...), falling
    /// back to the HTTP status it came with, then to `fallback`.
    pub fn from_affine(
        name: &str,
        status: Option<u16>,
        fallback: ErrorCode,
        message: impl Into<String>,
    ) -> Self {
        let named = match name {
            "DOC_NOT_FOUND" => Some(ErrorCode::DocNotFound),
            "NOT_IN_SPACE" => Some(ErrorCode::SyncNotJoined),
            "UNSUPPORTED_CLIENT_VERSION" => Some(ErrorCode::SyncVersionRejected),
            "AUTHENTICATION_REQUIRED" => Some(ErrorCode::AuthRequired),
            "TOO_MANY_REQUEST" | "TOO_MANY_REQUESTS" => Some(ErrorCode::RateLimited),
            n if n.ends_with("_NOT_FOUND") => Some(ErrorCode::NotFound),
            n if n.ends_with("ACCESS_DENIED")
                || n.ends_with("ACTION_DENIED")
                || n == "ACTION_FORBIDDEN" =>
            {
                Some(ErrorCode::PermissionDenied)
            }
            _ => None,
        };
        let code = named
            .or_else(|| {
                status
                    .map(code_for_status)
                    .filter(|c| *c != ErrorCode::Error)
            })
            .unwrap_or(fallback);
        Self::with_retry(code, message)
    }

    fn with_retry(code: ErrorCode, message: impl Into<String>) -> Self {
        let err = Self::new(code, message);
        match code {
            ErrorCode::RateLimited | ErrorCode::UpstreamUnavailable => err.retryable(),
            _ => err,
        }
    }
}

fn code_for_status(status: u16) -> ErrorCode {
    match status {
        401 => ErrorCode::AuthRequired,
        403 => ErrorCode::PermissionDenied,
        404 => ErrorCode::NotFound,
        429 => ErrorCode::RateLimited,
        500.. => ErrorCode::UpstreamUnavailable,
        _ => ErrorCode::Error,
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

/// `return Err(CliError::new(ErrorCode::<Code>, format!(...)).into())`.
#[macro_export]
macro_rules! fail {
    ($code:ident, $($arg:tt)*) => {
        return Err($crate::error::CliError::new(
            $crate::error::ErrorCode::$code,
            format!($($arg)*),
        )
        .into())
    };
}

/// The structured shape of any error: the innermost `CliError` (with the full context
/// chain as its message), a network failure, or a generic `error`. Message text is
/// never used to guess a code.
pub fn classify(err: &anyhow::Error) -> CliError {
    let full = format!("{err:#}");
    if let Some(cli) = err.chain().find_map(|e| e.downcast_ref::<CliError>()) {
        let mut cli = cli.clone();
        cli.message = full;
        return cli;
    }
    if err
        .chain()
        .any(|e| e.downcast_ref::<reqwest::Error>().is_some())
    {
        return CliError::new(ErrorCode::UpstreamUnavailable, full)
            .retryable()
            .guidance("Check the server URL and that AFFiNE is reachable, then retry.");
    }
    CliError::new(ErrorCode::Error, full)
}

/// The code an error carries, if it is structured.
pub fn code_of(err: &anyhow::Error) -> Option<ErrorCode> {
    err.chain()
        .find_map(|e| e.downcast_ref::<CliError>())
        .map(|c| c.code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_structured_code_through_context() {
        let err = anyhow::Error::from(CliError::new(ErrorCode::DocNotFound, "missing").retryable())
            .context("reading doc");
        let cli = classify(&err);
        assert_eq!(cli.code, ErrorCode::DocNotFound);
        assert!(cli.retryable);
        assert_eq!(cli.message, "reading doc: missing");
        assert_eq!(cli.to_json()["code"], "doc_not_found");
    }

    #[test]
    fn unknown_text_stays_generic() {
        // Prose that happens to say "not found" is not a not_found code.
        let err = anyhow::anyhow!("template variable not found in title");
        assert_eq!(classify(&err).code, ErrorCode::Error);
    }

    #[test]
    fn maps_affine_names_and_statuses() {
        let code = |n, s| CliError::from_affine(n, s, ErrorCode::GraphqlError, "x").code;
        assert_eq!(code("DOC_NOT_FOUND", None), ErrorCode::DocNotFound);
        assert_eq!(code("WORKSPACE_NOT_FOUND", None), ErrorCode::NotFound);
        assert_eq!(
            code("SPACE_ACCESS_DENIED", None),
            ErrorCode::PermissionDenied
        );
        assert_eq!(code("SOMETHING", Some(401)), ErrorCode::AuthRequired);
        assert_eq!(code("SOMETHING", Some(400)), ErrorCode::GraphqlError);
        assert_eq!(code("SOMETHING", None), ErrorCode::GraphqlError);
        assert!(CliError::from_status(503, "x").retryable);
        assert_eq!(CliError::from_status(404, "x").code, ErrorCode::NotFound);
    }
}
