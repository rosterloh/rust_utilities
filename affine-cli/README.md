# AFFiNE Cli

CLI for the [AFFiNE](https://affine.pro) GraphQL API, REST blob storage, and real-time
sync endpoint. Supports session-cookie login and bearer tokens.

Document content (Markdown import/export, blocks, tables, databases, the edgeless
canvas, tags, collections, folders, properties) is edited natively through the sync
protocol with [`yrs`](https://crates.io/crates/yrs), the Rust port of Yjs. Only the
changes are pushed, so edits merge with whatever else is happening in the workspace.
Works with AFFiNE 0.27.4 and 0.27.5 (see [Sync compatibility](#sync-compatibility)).

## Installation

```bash
cargo build -p affine-cli --release
./target/release/affine-cli --help
```

## Authentication

```bash
# Password sign-in (session cookies are saved to $XDG_CONFIG_HOME/affine-cli/config.json)
affine-cli --server https://affine.example.com auth login you@example.com --password 'secret'

# Magic-link sign-in: request an e-mail, then exchange the OTP
affine-cli auth login you@example.com --magic-link
affine-cli auth magic-link-confirm you@example.com <token-from-email>

# OAuth — print the authorize URL so you can open it in a browser
affine-cli auth oauth google --callback-url https://example.com/cb

# E-mail verification
affine-cli auth verify-email send --callback-url https://example.com/verified
affine-cli auth verify-email confirm <token>

# Session inspection
affine-cli auth whoami
affine-cli auth session
affine-cli auth sessions

# Native session (refreshable bearer token, saved to config.json — no cookies)
affine-cli auth login you@example.com --password 'secret' --native
affine-cli auth magic-link-confirm you@example.com <token-from-email> --native
```

You can also authenticate non-interactively with a bearer token:

```bash
AFFINE_BASE_URL=https://affine.example.com \
AFFINE_API_TOKEN=your_bearer_token \
affine-cli auth whoami
```

Add `--native` to `auth login`/`auth magic-link-confirm` to get a bearer access token
instead of a cookie session. The access token is short-lived; the CLI stores a refresh
token alongside it in `config.json` and transparently refreshes the access token before
it expires on any subsequent command (unless `--token`/`AFFINE_API_TOKEN` is set, which
always takes precedence). `auth logout` revokes the native session if one is active.

## Workspaces

```bash
affine-cli workspace list
affine-cli workspace get <workspace-id>
affine-cli workspace create
affine-cli workspace update <id> --enable-ai true --public false
affine-cli workspace delete <id>
```

## Documents

```bash
# Browsing
affine-cli doc list <workspace-id> --first 20
affine-cli doc list <workspace-id> --resolve                 # populate title/summary per doc
affine-cli doc list <workspace-id> --resolve --table         # compact table output
affine-cli doc list <workspace-id> --all --table --resolve   # auto-paginate all docs as table
affine-cli doc recent <workspace-id> --first 10              # recentlyUpdatedDocs
affine-cli doc recent <workspace-id> --all --table           # all recent docs as table
affine-cli doc public-list <workspace-id>                    # docs published to the web
affine-cli doc get <workspace-id> <doc-id>
affine-cli doc search <workspace-id> "keyword" --limit 20    # keyword search

# Analytics
affine-cli doc analytics <workspace-id> <doc-id> --window-days 30 --timezone Europe/London

# Publishing
affine-cli doc publish   <workspace-id> <doc-id> --mode Page     # or --mode Edgeless
affine-cli doc unpublish <workspace-id> <doc-id>

# Roles
affine-cli doc role grant   <workspace-id> <doc-id> --user U1 --user U2 --role Editor
affine-cli doc role update  <workspace-id> <doc-id> --user U1 --role Reader
affine-cli doc role revoke  <workspace-id> <doc-id> --user U1
affine-cli doc role default <workspace-id> <doc-id> --role Manager

# Trash is recoverable; delete removes the doc from the workspace and must be confirmed.
# AFFiNE servers keep the content (the result says `contentRetained: true`)
affine-cli doc trash   <workspace-id> <doc-id>
affine-cli doc restore <workspace-id> <doc-id>
affine-cli doc delete  <workspace-id> <doc-id> --confirm <doc-id>
```

### Content

```bash
# Create from Markdown, under a parent doc, tagged
affine-cli doc create <ws> --title "Arm build" --markdown-file notes.md --parent <doc-id> --tag robotics
affine-cli doc create <ws> --title "Standup" --kind meeting-notes

# Read and export
affine-cli doc read   <ws> <doc-id>                       # blocks as JSON
affine-cli doc export <ws> <doc-id> --frontmatter --raw   # Markdown
affine-cli doc fidelity <ws> <doc-id>                     # what Markdown can't hold

# Write
affine-cli doc replace <ws> <doc-id> --markdown-file notes.md
affine-cli doc append  <ws> <doc-id> --markdown '- [ ] new task' --section "Action Items"
affine-cli doc append  <ws> <doc-id> --block '{"type":"callout","text":"Check torque","icon":"⚠️"}' --after <block-id>
affine-cli doc rename  <ws> <doc-id> "New title"

# Blocks
affine-cli block find   <ws> <doc-id> --query servo --flavour paragraph
affine-cli block update <ws> <doc-id> <block-id> --text 'Now **bold**' --type h2
affine-cli block move   <ws> <doc-id> <block-id> --before <other-block-id>
affine-cli block delete <ws> <doc-id> <block-id>

# Hierarchy (docs linked from docs, as in the sidebar)
affine-cli doc tree <ws>
affine-cli doc children | backlinks <ws> <doc-id>
affine-cli doc orphans <ws>
affine-cli doc move <ws> <doc-id> --parent <doc-id>      # or --root

# Search block text in every doc (client-side; never stale)
affine-cli doc grep <ws> "torque"

# History and templates
affine-cli doc history list    <ws> <doc-id>
affine-cli doc history recover <ws> <doc-id> --timestamp 2026-12-01T10:00:00.000Z
affine-cli doc template use <ws> <template-doc-id> --var date=2026-12-06 --title "Standup 6 Dec"
```

Markdown support: headings, paragraphs, bold/italic/strike/code/links, inline and block
`$…$` maths, quotes, GitHub alerts (`> [!NOTE]`) as callouts, bulleted/numbered/task
lists with nesting, fenced code, rules and tables. `[title](LinkedPage:<doc-id>)` is an
inline doc reference. A paragraph that is just a link becomes a bookmark card; images
become bookmarks (they are not uploaded). Every import and export reports `lossy` and
`warnings` when something could not be represented.

### Tables and databases

```bash
affine-cli table get       <ws> <doc-id> <table-id>
affine-cli table add-rows  <ws> <doc-id> <table-id> --row 'STS3215 | 12'
affine-cli table set-cell  <ws> <doc-id> <table-id> 1 0 'STS3250'

affine-cli doc append <ws> <doc-id> --block '{"type":"database","title":"Parts","kanban":true}'
affine-cli db add-column <ws> <doc-id> <db-id> Qty --type number
affine-cli db add-row    <ws> <doc-id> <db-id> --title Servo --cell Status=Done --cell Qty=12
affine-cli db add-view   <ws> <doc-id> <db-id> Board --kanban --group-by Status
affine-cli db get        <ws> <doc-id> <db-id>
```

### Edgeless canvas and mindmaps

```bash
affine-cli canvas add <ws> <doc-id> shape --json '{"x":0,"y":0,"width":160,"height":80,"text":"Planner"}'
affine-cli canvas add <ws> <doc-id> connector --json '{"sourceId":"<a>","targetId":"<b>","label":"cmd_vel"}'
affine-cli canvas add-block <ws> <doc-id> frame --json '{"x":-40,"y":-40,"width":800,"height":400,"text":"Nav stack"}'
affine-cli canvas get <ws> <doc-id>

affine-cli mindmap create <ws> <doc-id> --markdown $'- Robot\n  - Arm\n  - Base' --layout balance
affine-cli mindmap add-node <ws> <doc-id> <mindmap-id> --parent <node-id> --text Sensors
```

### Organisation

```bash
affine-cli tag assign <ws> <doc-id> robotics --create
affine-cli collection create <ws> Hardware --rules '{"match":"any","filters":[{"field":"tag","operator":"equals","value":"robotics"}]}'
affine-cli folder create <ws> Work
affine-cli folder link   <ws> <folder-id> doc <doc-id>
affine-cli folder icon   <ws> <folder-id> --set 🤖
affine-cli property create <ws> Status --type text
affine-cli property set    <ws> <doc-id> Status Building
affine-cli doc journal     <ws> <doc-id> --date 2026-12-06
```

### Comments, notifications, profile

```bash
affine-cli comment list    <ws> <doc-id> --unresolved
affine-cli comment create  <ws> <doc-id> "Torque spec looks low"
affine-cli comment resolve <comment-id>
affine-cli notification list --unread
affine-cli profile settings --mention-email true
```

## Errors

Failures print one JSON object to stderr and exit 1:

```json
{ "ok": false, "code": "doc_not_found", "message": "…", "retryable": false, "guidance": "…" }
```

`code` is stable; branch on it rather than the message. `write_ack_uncertain` means the
server may have applied a write without confirming it: read the doc back before retrying.
Codes come from AFFiNE's error name or the HTTP status: `not_found`, `doc_not_found`,
`permission_denied`, `auth_required`, `rate_limited` and `upstream_unavailable` (both
retryable), `graphql_error` for other GraphQL failures. `sync_disconnected` means the
server closed the socket mid-request; a single update larger than the server's
`maxHttpBufferSize` (100 MB by default) does this.

## Sync compatibility

AFFiNE changed its realtime protocol in 0.27.5. Servers up to 0.27.4 accept
`space:join`; 0.27.5-beta.3 and later reject it and require `space:join-batch` with a
per-doc subscription. The CLI reads the server version from `/info` and picks the right
one. Overrides:

| Variable | Values | Default |
| --- | --- | --- |
| `AFFINE_WS_JOIN_MODE` | `auto`, `legacy`, `batch` | `auto` |
| `AFFINE_WS_PROTOCOL_VERSION` | `1`, `2` | `1` |
| `AFFINE_WS_CLIENT_VERSION` | client version sent on join | `0.26.0` legacy, `0.27.5` batch |

0.27.5-beta.0 to beta.2 are refused (`sync_version_unsupported`). Protocol 2 needs
AFFiNE's workspace lifecycle activation, which the CLI does not implement, so it is
read-only: writes fail with `sync_protocol_unsupported` before anything is sent.

## Testing

```bash
cargo test -p affine-cli
(cd affine-cli/tests/mock-server && npm install)
cargo build -p affine-cli && affine-cli/tests/e2e.sh
```

`tests/e2e.sh` runs every command family against a small mock server in both sync
modes. The mock stores real Yjs (JavaScript) docs, so it checks that what `yrs`
writes decodes in the reference implementation.

### Why `doc list` sometimes returns `title: null`

The list query returns whatever AFFiNE's document-embedding indexer has cached. On
self-hosted servers, or for docs that were just created, those fields can be null.
Use `--resolve` to follow each id up with `doc get`, which pulls the title/summary
straight from the doc's root block.

### Advanced search

`doc search` runs a keyword query through `workspace.aggregate`, because AFFiNE 0.27.4's
`searchDocs` fails on blocks indexed before 0.27. The richer `workspace.search` operation
(Elasticsearch-style boolean / match / boost / exists queries) is reachable through the raw
`graphql` subcommand:

```bash
affine-cli graphql --query-file my_search.graphql \
  --variables '{"id":"<ws>","input":{"table":"doc","query":{...},"options":{...}}}'
```

### New in v0.3.0

- **`--table`** flag: clean table output (`ID | Title | Summary | Updated`) instead of raw JSON.
- **`--all`** flag: auto-paginate through all pages. Combine with `--table --resolve`.
- **`--resolve` bug fix**: now correctly finds the edges array in the GraphQL `data` envelope.

## Blobs

```bash
affine-cli blob list     <workspace-id>
affine-cli blob head     <workspace-id> <key>                 # size, mime, etag, last-modified
affine-cli blob usage    <workspace-id>                        # quota and used storage
affine-cli blob download <workspace-id> <key> --output ./file

# Uploads. `auto` chooses between GraphQL and presigned PUT based on file size (5 MiB
# threshold). `graphql` forces the legacy single-shot mutation; `presigned` uses the
# new `createBlobUpload` + PUT flow; `multipart` chunks large files into presigned
# part uploads. The server can downgrade presigned/multipart back to graphql when
# object storage isn't configured — `auto` handles that transparently.
affine-cli blob upload   <workspace-id> ./image.png                 # defaults to --mode auto
affine-cli blob upload   <workspace-id> ./big.mp4 --mode multipart --key "videos/intro.mp4"

# Cleanup
affine-cli blob abort-upload <workspace-id> <key> --upload-id <id>  # abort in-flight multipart
affine-cli blob delete  <workspace-id> <key>                         # soft delete
affine-cli blob delete  <workspace-id> <key> --permanently           # hard delete
affine-cli blob release <workspace-id>                               # purge soft-deleted blobs
```

## Raw GraphQL

Anything not covered by a dedicated subcommand (members, invites, Copilot
sessions, advanced search, etc.) is reachable through the generic `graphql` command:

```bash
affine-cli graphql \
  --query 'query q($id: String!) { workspace(id: $id) { members(skip: 0, take: 20) { id email name } } }' \
  --variables '{"id":"<workspace-id>"}'

affine-cli graphql --query-file ./some-query.graphql --variables '{"foo":"bar"}'
```

## Config

```bash
affine-cli config show             # print config path and stored session
affine-cli config clear-session    # forget cookies (keeps base URL)
```

## Links

- [API Overview](https://mintlify.wiki/toeverything/AFFiNE/api/overview)
- [Authentication](https://mintlify.wiki/toeverything/AFFiNE/api/authentication)
- [GraphQL — Documents](https://mintlify.wiki/toeverything/AFFiNE/api/graphql/documents)
- [Blob Storage](https://mintlify.wiki/toeverything/AFFiNE/api/storage/blobs)
- [Real-time Sync](https://mintlify.wiki/toeverything/AFFiNE/api/storage/sync)
