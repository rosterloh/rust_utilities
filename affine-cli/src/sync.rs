//! AFFiNE realtime sync (Socket.IO) session.
//!
//! The server changed how clients subscribe in 0.27.5:
//!
//! * **legacy** (<= 0.27.4): `space:join { spaceType, spaceId, clientVersion }` joins the
//!   whole workspace; every doc can then be loaded and pushed.
//! * **batch** (0.27.5-beta.3+, canaries from 2026.11.25): `space:join` is rejected with
//!   `UnsupportedClientVersion`. Clients send `space:join-batch { spaces: [{ spaceType,
//!   spaceId, docId }], clientVersion >= 0.27.5-0, protocolVersion }` and must subscribe
//!   to each doc (max 100 per batch) before loading it. Pushes carry `intent`.
//!
//! The mode is picked from the server's `/info` `compatibility` field, mirroring the
//! rules worked out in DAWNCR0W/affine-mcp-server. Override with `AFFINE_WS_JOIN_MODE`
//! (`auto` | `legacy` | `batch`), `AFFINE_WS_PROTOCOL_VERSION` (`1` | `2`) and
//! `AFFINE_WS_CLIENT_VERSION`.
//!
//! Protocol 2 needs AFFiNE's workspace lifecycle activation, which this client does not
//! implement, so it is read-only here: every write is refused before anything is sent.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use rust_socketio::asynchronous::{Client, ClientBuilder};
use rust_socketio::{Payload, TransportType};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::time::timeout;
use url::Url;

use crate::client::AffineClient;
use crate::error::CliError;
use crate::ydoc::{self, YDoc};

const ACK_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_JOIN_BATCH: usize = 100;
const LEGACY_CLIENT_VERSION: &str = "0.26.0";
const BATCH_CLIENT_VERSION: &str = "0.27.5";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinMode {
    Legacy,
    Batch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncSettings {
    pub mode: JoinMode,
    pub client_version: String,
    pub protocol: u8,
    /// Set when detection was inconclusive and fell back to legacy.
    pub hint: Option<&'static str>,
}

const DISCOVERY_HINT: &str = "Server version discovery was inconclusive. Set AFFINE_WS_JOIN_MODE=legacy or batch explicitly (batch needs 0.27.5-beta.3 or later).";

/// Decide the join mode from `/info`'s `compatibility` string.
pub fn classify_join_mode(compatibility: Option<&str>) -> Result<(JoinMode, Option<&'static str>)> {
    let Some(raw) = compatibility else {
        return Ok((JoinMode::Legacy, Some(DISCOVERY_HINT)));
    };

    // Date-form canaries: 2026.8.17-canary.914 is 0.27.4; legacy join was removed on
    // 2026-09-08 and the first verified protocol-1 canary is 2026.11.25.
    if let Some((date, rest)) = raw.split_once("-canary.") {
        let parts: Vec<u32> = date.split('.').filter_map(|p| p.parse().ok()).collect();
        if parts.len() == 3 && parts[0] >= 1000 && rest.chars().all(|c| c.is_ascii_digit()) {
            let stamp = parts[0] * 10_000 + parts[1] * 100 + parts[2];
            return Ok(if stamp < 20_260_908 {
                (JoinMode::Legacy, None)
            } else if stamp >= 20_261_125 {
                (JoinMode::Batch, None)
            } else {
                (JoinMode::Legacy, Some(DISCOVERY_HINT))
            });
        }
    }

    let core = raw.split('+').next().unwrap_or(raw);
    let (version, pre) = match core.split_once('-') {
        Some((v, p)) => (v, Some(p)),
        None => (core, None),
    };
    let nums: Vec<u64> = version.split('.').filter_map(|p| p.parse().ok()).collect();
    if nums.len() != 3 {
        return Ok((JoinMode::Legacy, Some(DISCOVERY_HINT)));
    }
    let (major, minor, patch) = (nums[0], nums[1], nums[2]);
    if (major, minor, patch) == (0, 27, 5)
        && let Some(pre) = pre
    {
        let beta = pre
            .strip_prefix("beta.")
            .and_then(|n| n.parse::<u32>().ok());
        if beta.is_none_or(|n| n < 3) {
            return Err(CliError::new(
                "sync_version_unsupported",
                format!("AFFiNE {raw} uses an unverified pre-beta.3 sync contract"),
            )
            .guidance("Upgrade the server to 0.27.5-beta.3 or later.")
            .into());
        }
    }
    let batch = major > 0 || minor > 27 || (minor == 27 && patch >= 5);
    Ok((
        if batch {
            JoinMode::Batch
        } else {
            JoinMode::Legacy
        },
        None,
    ))
}

fn settings_for(mode: JoinMode, hint: Option<&'static str>) -> Result<SyncSettings> {
    let protocol = match std::env::var("AFFINE_WS_PROTOCOL_VERSION").as_deref() {
        Ok("2") => 2,
        Ok("1") | Err(_) => 1,
        Ok(other) => {
            return Err(CliError::new(
                "invalid_config",
                format!("AFFINE_WS_PROTOCOL_VERSION must be 1 or 2, got {other}"),
            )
            .into());
        }
    };
    let client_version = std::env::var("AFFINE_WS_CLIENT_VERSION").unwrap_or_else(|_| {
        match mode {
            JoinMode::Batch => BATCH_CLIENT_VERSION,
            JoinMode::Legacy => LEGACY_CLIENT_VERSION,
        }
        .to_owned()
    });
    Ok(SyncSettings {
        mode,
        client_version,
        protocol,
        hint,
    })
}

async fn detect_settings(client: &AffineClient) -> Result<SyncSettings> {
    match std::env::var("AFFINE_WS_JOIN_MODE").as_deref() {
        Ok("legacy") => return settings_for(JoinMode::Legacy, None),
        Ok("batch") => return settings_for(JoinMode::Batch, None),
        Ok("auto") | Err(_) => {}
        Ok(other) => {
            return Err(CliError::new(
                "invalid_config",
                format!("AFFINE_WS_JOIN_MODE must be auto, legacy or batch, got {other}"),
            )
            .into());
        }
    }
    let compatibility = client.server_compatibility().await;
    let (mode, hint) = classify_join_mode(compatibility.as_deref())?;
    settings_for(mode, hint)
}

/// One connection to a workspace's sync endpoint.
pub struct Session {
    socket: Client,
    pub workspace_id: String,
    pub settings: SyncSettings,
    joined: HashSet<String>,
    workspace_joined: bool,
}

impl Session {
    pub async fn open(client: &AffineClient, workspace_id: &str) -> Result<Self> {
        let settings = detect_settings(client).await?;
        let mut builder = ClientBuilder::new(socket_io_url(client.base_url())?)
            .transport_type(TransportType::Websocket)
            .reconnect(false)
            .opening_header("x-affine-client-version", settings.client_version.as_str());
        for (name, value) in client.auth_headers() {
            builder = builder.opening_header(name, value);
        }
        let socket = builder.connect().await.map_err(|e| {
            CliError::new(
                "upstream_unavailable",
                format!("failed to connect to AFFiNE sync server: {e}"),
            )
            .retryable()
        })?;
        // Let the websocket upgrade settle before the first emit.
        tokio::time::sleep(Duration::from_millis(100)).await;

        let mut session = Self {
            socket,
            workspace_id: workspace_id.to_owned(),
            settings,
            joined: HashSet::new(),
            workspace_joined: false,
        };
        session.join(&[workspace_id.to_owned()]).await?;
        Ok(session)
    }

    pub fn writable(&self) -> Result<()> {
        if self.settings.protocol == 2 {
            return Err(CliError::new(
                "sync_protocol_unsupported",
                "sync protocol 2 is read-only in affine-cli; writes need AFFiNE lifecycle registration, which is not implemented",
            )
            .guidance("Use AFFINE_WS_PROTOCOL_VERSION=1 on workspaces whose lifecycle is inactive.")
            .into());
        }
        Ok(())
    }

    /// Subscribe to docs (batch mode) or the workspace (legacy mode).
    pub async fn join(&mut self, doc_ids: &[String]) -> Result<()> {
        match self.settings.mode {
            JoinMode::Legacy => {
                if self.workspace_joined {
                    return Ok(());
                }
                let payload = json!({
                    "spaceType": "workspace",
                    "spaceId": self.workspace_id,
                    "clientVersion": self.settings.client_version,
                });
                self.emit("space:join", payload)
                    .await
                    .map_err(|e| self.join_error(e))?;
                self.workspace_joined = true;
            }
            JoinMode::Batch => {
                let pending: Vec<String> = doc_ids
                    .iter()
                    .filter(|id| !self.joined.contains(*id))
                    .cloned()
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .collect();
                for chunk in pending.chunks(MAX_JOIN_BATCH) {
                    let spaces: Vec<Value> = chunk
                        .iter()
                        .map(|doc_id| {
                            json!({ "spaceType": "workspace", "spaceId": self.workspace_id, "docId": doc_id })
                        })
                        .collect();
                    let payload = json!({
                        "spaces": spaces,
                        "clientVersion": self.settings.client_version,
                        "protocolVersion": self.settings.protocol,
                    });
                    let ack = self
                        .emit("space:join-batch", payload)
                        .await
                        .map_err(|e| self.join_error(e))?;
                    if ack.get("success").and_then(Value::as_bool) != Some(true) {
                        return Err(CliError::new(
                            "sync_version_rejected",
                            format!(
                                "AFFiNE rejected the batch join with clientVersion {}",
                                self.settings.client_version
                            ),
                        )
                        .guidance("Batch joins need clientVersion >= 0.27.5-0; check AFFINE_WS_CLIENT_VERSION.")
                        .into());
                    }
                    let echoed = ack.get("protocolVersion").and_then(Value::as_u64);
                    if echoed != Some(self.settings.protocol as u64) {
                        return Err(CliError::new(
                            "sync_protocol_mismatch",
                            format!(
                                "AFFiNE answered with sync protocol {echoed:?} instead of {}",
                                self.settings.protocol
                            ),
                        )
                        .into());
                    }
                    self.joined.extend(chunk.iter().cloned());
                }
            }
        }
        Ok(())
    }

    fn join_error(&self, err: anyhow::Error) -> anyhow::Error {
        let text = format!("{err:#}");
        let mut cli = if text.contains("UNSUPPORTED_CLIENT_VERSION")
            || text.contains("UnsupportedClientVersion")
        {
            CliError::new("sync_version_rejected", text)
                .guidance("The server needs a different join mode; set AFFINE_WS_JOIN_MODE=batch for 0.27.5+ servers.")
        } else if text.contains("timed out") {
            CliError::new(
                "timeout",
                format!(
                    "{text} (mode {:?}, clientVersion {})",
                    self.settings.mode, self.settings.client_version
                ),
            )
            .retryable()
            .guidance("Check that /info is reachable or set AFFINE_WS_JOIN_MODE explicitly.")
        } else {
            CliError::new("sync_join_failed", text)
        };
        if let Some(hint) = self.settings.hint {
            cli.guidance = Some(
                format!("{} {hint}", cli.guidance.unwrap_or_default())
                    .trim()
                    .to_owned(),
            );
        }
        cli.into()
    }

    /// Load a doc. `Ok(None)` when the server says it does not exist.
    pub async fn load(&mut self, doc_id: &str) -> Result<Option<YDoc>> {
        self.join(&[doc_id.to_owned()]).await?;
        let payload = json!({
            "spaceType": "workspace",
            "spaceId": self.workspace_id,
            "docId": doc_id,
        });
        match self.emit("space:load-doc", payload).await {
            Ok(data) => {
                let b64 = data
                    .get("missing")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        data.get("state")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                    });
                match b64 {
                    Some(b64) => Ok(Some(YDoc::from_b64(b64)?)),
                    None => Ok(Some(YDoc::new())),
                }
            }
            Err(err) if is_doc_not_found(&err) => Ok(None),
            Err(err) => {
                if format!("{err:#}").contains("NOT_IN_SPACE") {
                    self.joined.remove(doc_id);
                }
                Err(err)
            }
        }
    }

    pub async fn load_required(&mut self, doc_id: &str) -> Result<YDoc> {
        self.load(doc_id).await?.ok_or_else(|| {
            CliError::new(
                "doc_not_found",
                format!(
                    "document {doc_id} was not found in workspace {}",
                    self.workspace_id
                ),
            )
            .into()
        })
    }

    /// Load the workspace root doc (pages, tags, collections, settings).
    pub async fn load_root(&mut self) -> Result<YDoc> {
        let id = self.workspace_id.clone();
        self.load(&id).await?.ok_or_else(|| {
            CliError::new(
                "workspace_root_unavailable",
                format!("workspace root document {id} could not be loaded"),
            )
            .retryable()
            .guidance("Do not treat this as an empty workspace; check connectivity and retry.")
            .into()
        })
    }

    /// Push a raw base64 update. Returns the server timestamp (ms).
    pub async fn push(&mut self, doc_id: &str, update_b64: &str) -> Result<f64> {
        self.writable()?;
        if self.settings.mode == JoinMode::Batch {
            self.join(&[doc_id.to_owned()]).await?;
        }
        let mut payload = json!({
            "spaceType": "workspace",
            "spaceId": self.workspace_id,
            "docId": doc_id,
            "update": update_b64,
        });
        if self.settings.mode == JoinMode::Batch {
            // Protocol 1 upserts with `create`, matching the 0.27.5 web client.
            payload["intent"] = json!("create");
        }
        let ack = self
            .emit("space:push-doc-update", payload)
            .await
            .map_err(|err| {
                if format!("{err:#}").contains("timed out") {
                    CliError::new(
                        "write_ack_uncertain",
                        format!(
                            "AFFiNE may have applied the update to {doc_id} but did not confirm it"
                        ),
                    )
                    .guidance(format!("Read document {doc_id} before retrying."))
                    .into()
                } else {
                    err
                }
            })?;
        Ok(ack
            .get("timestamp")
            .and_then(Value::as_f64)
            .filter(|t| *t > 0.0)
            .unwrap_or_else(ydoc::now_ms))
    }

    /// Push whatever changed in `doc` since it was loaded. Returns false when unchanged.
    pub async fn save(&mut self, doc_id: &str, doc: &mut YDoc) -> Result<bool> {
        let Some(delta) = doc.delta_b64() else {
            return Ok(false);
        };
        self.push(doc_id, &delta).await?;
        doc.commit();
        Ok(true)
    }

    /// Save a page doc and bump its `updatedDate` in workspace metadata, as the editor does.
    pub async fn save_page(&mut self, doc_id: &str, doc: &mut YDoc) -> Result<bool> {
        let Some(delta) = doc.delta_b64() else {
            return Ok(false);
        };
        let timestamp = self.push(doc_id, &delta).await?;
        doc.commit();
        if doc_id != self.workspace_id {
            let mut root = self.load_root().await?;
            if crate::meta::touch_page(&root, doc_id, timestamp) {
                let root_id = self.workspace_id.clone();
                self.save(&root_id, &mut root).await?;
            }
        }
        Ok(true)
    }

    /// Load the root doc, apply `edit`, and push the delta. Returns `edit`'s result and
    /// whether anything changed.
    pub async fn update_root<R>(
        &mut self,
        edit: impl FnOnce(&YDoc) -> Result<R>,
    ) -> Result<(R, bool)> {
        self.writable()?;
        let mut root = self.load_root().await?;
        let result = edit(&root)?;
        let id = self.workspace_id.clone();
        let changed = self.save(&id, &mut root).await?;
        Ok((result, changed))
    }

    /// Same as [`Self::update_root`] for a page doc; also bumps its `updatedDate`.
    pub async fn update_page<R>(
        &mut self,
        doc_id: &str,
        edit: impl FnOnce(&YDoc) -> Result<R>,
    ) -> Result<(R, bool)> {
        self.writable()?;
        let mut doc = self.load_required(doc_id).await?;
        let result = edit(&doc)?;
        let changed = self.save_page(doc_id, &mut doc).await?;
        Ok((result, changed))
    }

    /// Same for a workspace DB sub-doc (`db$<workspace>$<table>`), which may not exist yet.
    pub async fn update_table<R>(
        &mut self,
        table: &str,
        edit: impl FnOnce(&YDoc) -> Result<R>,
    ) -> Result<(R, bool)> {
        self.writable()?;
        let id = self.table_id(table);
        let mut doc = self.load(&id).await?.unwrap_or_else(YDoc::new);
        let result = edit(&doc)?;
        let changed = self.save(&id, &mut doc).await?;
        Ok((result, changed))
    }

    pub async fn load_table(&mut self, table: &str) -> Result<YDoc> {
        let id = self.table_id(table);
        Ok(self.load(&id).await?.unwrap_or_else(YDoc::new))
    }

    /// Wire id of a workspace DB table sub-doc.
    pub fn table_id(&self, table: &str) -> String {
        format!("db${}${table}", self.workspace_id)
    }

    /// Push a brand-new doc's full state.
    pub async fn create(&mut self, doc_id: &str, doc: &mut YDoc) -> Result<f64> {
        let ts = self.push(doc_id, &doc.full_b64()).await?;
        doc.commit();
        Ok(ts)
    }

    /// Permanently delete a doc's content on the server (not the recoverable trash).
    pub async fn delete_doc(&mut self, doc_id: &str) -> Result<Value> {
        self.writable()?;
        self.join(&[doc_id.to_owned()]).await?;
        let payload = json!({
            "spaceType": "workspace",
            "spaceId": self.workspace_id,
            "docId": doc_id,
        });
        // Some servers apply the delete and broadcast instead of acking.
        let ack = match self
            .emit_timeout("space:delete-doc", payload, Duration::from_secs(15))
            .await
        {
            Ok(v) => Some(v),
            Err(err) if format!("{err:#}").contains("timed out") => None,
            Err(err) => return Err(err),
        };
        let verified_absent = self
            .load(doc_id)
            .await
            .map(|d| d.is_none())
            .unwrap_or(false);
        Ok(
            json!({ "acknowledged": ack.is_some(), "verifiedAbsent": verified_absent, "server": ack }),
        )
    }

    pub async fn close(self) {
        let leave = match self.settings.mode {
            JoinMode::Legacy => (
                "space:leave",
                json!({ "spaceType": "workspace", "spaceId": self.workspace_id }),
            ),
            JoinMode::Batch => (
                "space:leave-batch",
                json!({ "spaceType": "workspace", "spaceId": self.workspace_id, "docIds": [] }),
            ),
        };
        let _ = self.socket.emit(leave.0, leave.1).await;
        let _ = self.socket.disconnect().await;
    }

    async fn emit(&self, event: &str, payload: Value) -> Result<Value> {
        self.emit_timeout(event, payload, ACK_TIMEOUT).await
    }

    async fn emit_timeout(&self, event: &str, payload: Value, wait: Duration) -> Result<Value> {
        let (tx, rx) = oneshot::channel::<Value>();
        // The ack callback is FnMut but a oneshot sender fires once.
        let tx = Arc::new(Mutex::new(Some(tx)));
        self.socket
            .emit_with_ack(
                event.to_owned(),
                payload,
                wait,
                move |result: Payload, _socket: Client| {
                    let value = payload_to_json(&result);
                    let tx = Arc::clone(&tx);
                    Box::pin(async move {
                        if let Some(sender) = tx.lock().ok().and_then(|mut slot| slot.take()) {
                            let _ = sender.send(value);
                        }
                    })
                },
            )
            .await
            .map_err(|e| {
                CliError::new(
                    "upstream_unavailable",
                    format!("failed to emit {event}: {e}"),
                )
                .retryable()
            })?;

        let value = timeout(wait + Duration::from_secs(2), rx)
            .await
            .map_err(|_| anyhow!("timed out waiting for ack on {event}"))?
            .map_err(|_| anyhow!("ack channel dropped for {event}"))?;
        let value = match value {
            Value::Array(mut items) if items.len() == 1 => items.remove(0),
            other => other,
        };
        if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
            let name = error
                .get("name")
                .or_else(|| error.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let message = error.get("message").and_then(Value::as_str).unwrap_or("");
            return Err(anyhow!("{event} failed: {name}: {message}"));
        }
        Ok(value.get("data").cloned().unwrap_or(value))
    }
}

fn is_doc_not_found(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}");
    text.contains("DOC_NOT_FOUND") || text.contains("DocNotFound")
}

fn payload_to_json(payload: &Payload) -> Value {
    match payload {
        Payload::Text(values) => {
            if values.len() == 1 {
                values[0].clone()
            } else {
                Value::Array(values.clone())
            }
        }
        Payload::Binary(bytes) => json!({ "binary_len": bytes.len() }),
        #[allow(deprecated)]
        Payload::String(s) => serde_json::from_str::<Value>(s).unwrap_or(Value::String(s.clone())),
    }
}

fn socket_io_url(base_url: &str) -> Result<String> {
    // Socket.IO is served from the API origin; a path would become a namespace.
    let url = Url::parse(base_url).with_context(|| format!("invalid base URL {base_url}"))?;
    Ok(url.origin().ascii_serialization())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(v: Option<&str>) -> JoinMode {
        classify_join_mode(v).unwrap().0
    }

    #[test]
    fn classifies_server_versions() {
        assert_eq!(mode(Some("0.27.4")), JoinMode::Legacy);
        assert_eq!(mode(Some("0.26.3")), JoinMode::Legacy);
        assert_eq!(mode(Some("0.27.5")), JoinMode::Batch);
        assert_eq!(mode(Some("0.27.5-beta.3")), JoinMode::Batch);
        assert_eq!(mode(Some("0.27.5-beta.5")), JoinMode::Batch);
        assert_eq!(mode(Some("0.28.0")), JoinMode::Batch);
        assert_eq!(mode(Some("2026.8.17-canary.914")), JoinMode::Legacy);
        assert_eq!(mode(Some("2026.11.25-canary.905")), JoinMode::Batch);
        assert_eq!(mode(Some("2026.12.5-canary.900")), JoinMode::Batch);
    }

    #[test]
    fn falls_back_to_legacy_with_hint() {
        assert_eq!(
            classify_join_mode(None).unwrap(),
            (JoinMode::Legacy, Some(DISCOVERY_HINT))
        );
        assert_eq!(
            classify_join_mode(Some("2026.10.1-canary.900")).unwrap(),
            (JoinMode::Legacy, Some(DISCOVERY_HINT))
        );
        assert_eq!(
            classify_join_mode(Some("garbage")).unwrap().1,
            Some(DISCOVERY_HINT)
        );
    }

    #[test]
    fn rejects_unverified_betas() {
        for v in ["0.27.5-beta.0", "0.27.5-beta.2", "0.27.5-canary.1"] {
            let err = classify_join_mode(Some(v)).unwrap_err();
            assert_eq!(
                crate::error::classify(&err).code,
                "sync_version_unsupported"
            );
        }
    }
}
