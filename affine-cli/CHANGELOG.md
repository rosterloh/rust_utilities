# Changelog

## [0.4.2] — 2026-12-07

### Fixed
- `blob download`, `head`, `delete` and `abort-upload` accept keys starting with
  `-`. AFFiNE's base64url content-hash keys can, and were rejected as unknown options.
- `blob upload` honours `--key` and `--mime` on the GraphQL path (the default for
  files under ~5 MiB). It sent the file name, which AFFiNE uses as the blob key, and a
  MIME type guessed from the extension.

### Known issues
- `blob head` gets HTTP 403 from AFFiNE 0.27.4 while `blob download` of the same key
  succeeds; cause not yet found.

## [0.4.1] — 2026-12-06

### Fixed
- Large documents: inserting, reading and replacing were quadratic in the block count
  (5000 paragraphs took ~15 s). A 5000-block insert, read and clear now takes ~0.3 s.
- A dropped sync connection (for example one update over the server's
  `maxHttpBufferSize`) now fails at once with `sync_disconnected` (or
  `write_ack_uncertain` for a push) instead of waiting out the 30 s ack timeout.

### Changed
- Error codes come from AFFiNE's error name and the HTTP status, not from matching
  message text. GraphQL and REST failures now carry `not_found`, `permission_denied`,
  `auth_required`, `rate_limited` (retryable), `upstream_unavailable` or
  `graphql_error` instead of a generic `error`.
- New codes: `graphql_error`, `rate_limited`, `sync_disconnected`, `sync_error`,
  `sync_not_joined`, `comment_update_failed`, `comment_delete_failed`,
  `comment_resolve_failed`, `notification_read_failed`, `settings_update_failed`.
- `block update --type`, `folder link <kind>` and `property create --type` reject
  unknown values at parse time with the list of valid ones.
- Internal: removed the only `unsafe` block, typed node kinds, block types, view
  modes and the sync protocol, and clippy idiom fixes.

## [0.4.0] — 2026-12-06

### Added
- Native Yjs via `yrs`: document content is read and written in Rust and pushed as
  deltas. Replaces the Node.js subprocess and bundled `yjs_bundle.js`.
- AFFiNE 0.27.5 sync: `space:join-batch` with per-doc subscriptions, chosen from the
  server's `/info` version (`AFFINE_WS_JOIN_MODE`, `AFFINE_WS_PROTOCOL_VERSION`,
  `AFFINE_WS_CLIENT_VERSION` override it). Protocol 2 is read-only.
- Markdown import/export: `doc create --markdown`, `doc export`, `doc replace`,
  `doc append` (with `--section`, block placement and JSON `--block` specs),
  `doc fidelity`.
- Doc commands: `read`, `rename`, `restore`, `delete --confirm`, `move`, `children`,
  `backlinks`, `tree`, `orphans`, `grep`, `journal`, `icon`, `history list|recover`,
  `template inspect|use`, `create --kind meeting-notes|project-hub|spec|wiki`.
- `block find|get|update|move|delete`; `table …`; `db …` (columns, rows, cells,
  views); `canvas …` (shapes, connectors, text, groups, notes, frames, edgeless
  text); `mindmap …`.
- `collection …`, `folder …` (including icons and blueprints), `property …`.
- `comment …`, `notification …`, `profile update|settings`.
- `tag docs`; tags can be given by name; `tag assign --create`.
- Structured errors on stderr: `{ ok, code, message, retryable, guidance }`.
- Mock-server end-to-end tests for both sync modes (`tests/e2e.sh`).

### Changed
- **`doc trash` now uses AFFiNE's recoverable trash.** It previously sent
  `space:delete-doc`, which permanently deleted the content while leaving the page
  listed in the sidebar. Permanent deletion is now `doc delete --confirm <id>`.
- `workspace delete` requires `--confirm <id>`.
- `tag create --color` defaults to AFFiNE's tag palette; `tag assign|unassign|delete`
  accept a tag id or name.
- `blob usage` no longer requests `blobsSize`, which 0.27.5 removed (use
  `quota.usedStorageQuota`).
- Dependencies: `dirs` 6 → 7; lockfile refreshed (clap 4.6.10, tokio 1.54.1,
  reqwest 0.13.5, serde_json 1.0.156, uuid 1.29.3, anyhow 1.0.105).

### Fixed
- Tag names containing quotes no longer break tag creation (they were spliced into
  JavaScript source).

## [0.3.0] — 2026-05-15

### Added
- `--table` flag on `doc list` and `doc recent`: compact table output
  (`ID | Title | Summary | Updated`) instead of raw JSON.
- `--all` flag on `doc list` and `doc recent`: auto-paginate through all
  pages and merge into a single result. Combine with `--table --resolve`
  for a complete workspace overview in one command.

### Fixed
- `doc list --resolve` was looking for `workspace.docs.edges` but the
  GraphQL response wraps it in `data.workspace.docs.edges`. Now correctly
  navigates both the `data` envelope and flat response shapes, and also
  handles `recentlyUpdatedDocs` paths.

### Changed
- `doc recent --table` now resolves titles/summaries before displaying.

## [0.2.0] — 2025-08-24

- Initial release with auth, workspace, doc, blob, and raw GraphQL commands.