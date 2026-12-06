# Changelog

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