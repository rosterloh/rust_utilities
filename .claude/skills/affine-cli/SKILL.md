---
name: affine-cli
description: Use this skill whenever the user wants to interact with their AFFiNE workspace — listing, searching, reading, exporting or writing documents (Markdown in and out), editing blocks, tables and databases, drawing on the edgeless canvas or mindmaps, organising tags, collections, folders and properties, comments and notifications, publishing, managing roles, trashing docs, uploading/downloading blobs, or managing workspace access. Triggers on phrases like "my AFFiNE docs", "check the wiki", "search my notes", "write this up in AFFiNE", "add a page", "delete these pages", "what's in my workspace", "publish this page", "show recent docs", "who has access to", "list blobs", "affine-cli", "run affine". Also triggers on any reference to the user's self-hosted AFFiNE instance (`affine.rosterloh.com`) or workspace operations on it.
---

# AFFiNE CLI

The `affine-cli` binary lives in this repo at `affine-cli/` and wraps the AFFiNE GraphQL API, REST blob storage, and the real-time Socket.IO sync endpoint. Use it whenever the user wants to do anything with their AFFiNE workspace.

## Finding and running the binary

The CLI is a workspace member — build once, then invoke the debug binary:

```bash
cargo build -p affine-cli                                  # build if missing
AFFINE_CLI=$(git rev-parse --show-toplevel)/target/debug/affine-cli
$AFFINE_CLI --help
```

If the user's shell has the crate on PATH, just use `affine-cli` directly. Prefer the compiled binary over `cargo run -p affine-cli -- …` since it avoids recompile noise in the output.

Each Bash invocation in the harness runs in its own shell, so `AFFINE_CLI=…` does not persist between tool calls — either set it at the top of every command block, or just inline the full path. Same applies to loop variables like `$WS` and `$CURSOR`.

## Auth is already configured

Credentials come from `config.json` (server, cookies or a `--native` refreshable token, written by `auth login`) in the platform config dir: `~/Library/Application Support/affine-cli/` on macOS, `~/.config/affine-cli/` on Linux. `AFFINE_BASE_URL` + `AFFINE_API_TOKEN` (or `--server`/`--token`) override it. Verify with:

```bash
$AFFINE_CLI auth whoami
```

If that fails, check `$AFFINE_CLI config show` and `$AFFINE_CLI auth session`.

## Every command prints JSON

All subcommands emit pretty-printed JSON to stdout (`doc export --raw` prints plain Markdown). Failures print one JSON object to stderr and exit 1: `{"ok": false, "code": "doc_not_found", "message": …, "retryable": bool, "guidance": …}`. Branch on `code`, not the message. `retryable: true` means retrying may help; for `write_ack_uncertain` read the doc back before retrying. `rate_limited` and `upstream_unavailable` are retryable after a pause; `sync_disconnected` on a very large write means the update exceeded the server's websocket message limit, so split it (e.g. `doc append` in parts). For simple field selection `jq` is fine; for anything that touches doc content (summaries, titles from `--resolve`, search highlights) **prefer Python** — AFFiNE's output can contain raw control characters that `jq` refuses to parse.

```bash
# fine for simple field selection
$AFFINE_CLI workspace list | jq '.workspaces[] | {id, role, memberCount}'

# safer for anything involving doc bodies / summaries
$AFFINE_CLI doc list "$WS" --first 50 --resolve \
  | python3 -c 'import json,sys; [print(e["node"]["id"], e["node"].get("title")) for e in json.load(sys.stdin)["workspace"]["docs"]["edges"]]'
```

## The default workspace

The user's primary workspace id is usually available from `workspace list`. When the user says "my AFFiNE" or "the wiki" without specifying, run `workspace list` first and use the single workspace if there is only one, or ask if there are several.

## Command cheat-sheet

### Workspaces
- `workspace list` — all workspaces the user belongs to
- `workspace get <id>` — detail + quota (same quota object as `blob usage`; use whichever is handier)
- `workspace update <id> --enable-ai true --public false` — toggle flags
- `workspace create` / `workspace delete <id> --confirm <id>` — manage workspaces

### Documents (pages)
- `doc list <ws> --first 50 [--after <cursor>] [--resolve]`
- `doc recent <ws> --first 20` — ordered by last-updated
- `doc public-list <ws>` — docs shared to the web
- `doc get <ws> <docId>` — title, summary, meta for one doc
- `doc search <ws> "keyword" --limit 20`
- `doc analytics <ws> <docId> [--window-days 30] [--timezone Europe/London]`
- `doc publish <ws> <docId> --mode Page|Edgeless`
- `doc unpublish <ws> <docId>`
- `doc role grant <ws> <docId> --user U1 [--user U2 ...] --role Editor|Reader|Manager|Commenter`
- `doc role update <ws> <docId> --user U --role <DocRole>`
- `doc role revoke <ws> <docId> --user U`
- `doc role default <ws> <docId> --role <DocRole>`
- `doc trash <ws> <docId>` / `doc restore <ws> <docId>` — recoverable trash (AFFiNE's own trash flag)
- `doc delete <ws> <docId> --confirm <docId>` — **permanent** removal from the workspace: unlinks from parents and removes the page; the server keeps the content (see gotcha #4)

### Document content (sync protocol)
- `doc create <ws> --title T [--markdown M | --markdown-file F|-] [--kind meeting-notes|project-hub|spec|wiki] [--parent <docId>] [--folder <folderId>] [--tag name]... [--strict]`
- `doc read <ws> <docId>` — every block as JSON (ids, flavour, type, text, formatting)
- `doc export <ws> <docId> [--frontmatter] [--raw] [--output file.md]` — Markdown; `lossy`/`warnings` say what didn't fit
- `doc fidelity <ws> <docId>` — block counts + what a Markdown round trip would lose
- `doc replace <ws> <docId> --markdown …` — replaces the main note (refuses empty input unless `--allow-empty`)
- `doc append <ws> <docId> --markdown … [--after|--before <blockId> | --parent-block <id> [--index N] | --section "Heading" [--create-section]]`
- `doc append … --block '{"type":"callout","text":"…","icon":"⚠️"}'` — JSON block specs: paragraph, heading(level), quote, list(style,checked,children), code(language), divider, callout(icon,color), table(rows), bookmark(url), image/attachment(source_id), latex, linked_doc/synced_doc(doc_id), embed(kind: youtube|github|figma|loom|iframe, url), embed_html, database(title, kanban)
- `doc rename <ws> <docId> "Title"` · `doc journal <ws> <docId> --date YYYY-MM-DD|--clear` · `doc icon <ws> <docId> [--set 🧪|--clear]`
- Hierarchy (docs linked from docs): `doc children`, `doc backlinks`, `doc tree <ws> [--depth N]`, `doc orphans <ws>`, `doc move <ws> <docId> --parent <id>|--root`
- `doc grep <ws> "text" [--limit N]` — searches block text in every doc directly (always current, unlike the server index)
- `doc history list <ws> <docId>` / `doc history recover <ws> <docId> --timestamp <ts>`
- `doc template inspect <ws> <docId>` / `doc template use <ws> <templateId> --var name=value… [--title] [--parent]`
- Markdown details: `[text](LinkedPage:<docId>)` is an inline doc reference; `> [!NOTE]` style alerts are callouts; `$x$`/`$$…$$` are LaTeX; images become bookmarks (not uploaded).

### Blocks, tables, databases
- `block find <ws> <docId> [--query text] [--flavour paragraph|list|code|table|database|…]`, `block get`, `block delete`
- `block update <ws> <docId> <blockId> [--text "**md** inline"] [--type h2|quote|todo|…] [--checked true] [--language rust] [--icon] [--color] [--url] [--caption] [--latex]`
- `block move <ws> <docId> <blockId> --after|--before <id> | --parent-block <id> [--index N]`
- `table get|add-rows --row 'a | b'|add-column|set-cell <row> <col> text|delete-row|delete-column|widths '120,-,200'`
- `db get <ws> <docId> <dbId>` — columns, views and rows with decoded cells
- `db add-column … Name --type rich-text|number|checkbox|select|multi-select|date|link [--option X]`, `db update-column`, `db delete-column`
- `db add-row … --title T --cell Status=Done --cell Qty=3 --cell 'Tags=["a","b"]' [--linked-doc <docId>]`, `db update-row … <rowId> --cell Qty=` (empty clears), `db delete-row`
- `db add-view … Name [--kanban --group-by Status]`, `db update-view … [--name] [--hide Col] [--show Col] [--group-by Col]`, `db delete-view`

### Edgeless canvas and mindmaps
- `canvas get <ws> <docId> [--type shape|connector|text|group|mindmap]`
- `canvas add <ws> <docId> shape --json '{"x":0,"y":0,"width":120,"height":60,"text":"A","shapeType":"ellipse"}'`; `connector --json '{"sourceId":…,"targetId":…,"label":"…"}'`; `text`; `group --json '{"children":[…]}'`
- `canvas update <ws> <docId> <elementId> '{"x":10,"fillColor":"…"}'`, `canvas delete …`
- `canvas add-block <ws> <docId> note|frame|edgeless_text --json '{…}'`, `canvas update-block`, `canvas frame-children <ws> <docId> <frameId> <ids…>`
- `mindmap create <ws> <docId> --markdown $'- Root\n  - A\n  - B' [--layout right|left|balance] [--style 1-4]`; `mindmap get|add-node --parent --text|update-node|move-node|delete-node|set --layout/--style/--lock/--unlock`

### Organisation
- Tags: `tag list|create <name>|assign <ws> <docId> <tag> [--create]|unassign|delete <tag>|pages|docs <tag>` (tag = id or name)
- Collections: `collection list|get|create <name> [--rules JSON]|rename|rules|add-doc|remove-doc|delete` — rules `{"match":"all|any","filters":[{"field":"title|tag|docId","operator":"contains|equals|startsWith|in","value":…}]}`
- Folders: `folder list [--flat]|create <name> [--parent]|rename|move <nodeId> --parent <folder>|--root|delete <nodeId>|link <folderId> doc|tag|collection <id>|blueprint '[{"name":"Work","children":[…]}]'|icon`
- Properties: `property defs|create <name> --type text|number|checkbox|date|delete|get <ws> <docId>|set <ws> <docId> <prop> <value>|clear`

### Collaboration and account
- `comment list <ws> <docId> [--unresolved]|create <ws> <docId> "text" [--mention userId]|reply <ws> <docId> <commentId> "text"|update <id> "text"|delete <id>|resolve <id>|reopen <id>`
- `notification list [--unread]|read <id>|read-all`
- `profile update --name N`, `profile settings [--comment-email false] [--mention-email true]`

### Blobs
- `blob list <ws>`
- `blob head <ws> <key>` — size/mime/etag without downloading
- `blob usage <ws>` — quota and used storage
- `blob download <ws> <key> --output ./file`
- `blob upload <ws> <path> [--mode auto|graphql|presigned|multipart] [--key <key>] [--mime <type>]`
- `blob delete <ws> <key> [--permanently]`
- `blob release <ws>` — purge soft-deleted blobs
- `blob abort-upload <ws> <key> --upload-id <id>`

### Auth / tokens
- `auth whoami` / `auth session` / `auth sessions`
- `auth login <email> --password <pw>` or `--magic-link` then `auth magic-link-confirm`
- Add `--native` to `auth login`/`auth magic-link-confirm` for a refreshable bearer access token (stored in `config.json`) instead of a cookie session — the CLI auto-refreshes it before it expires on every subsequent command.
- `auth verify-email send --callback-url <url>` / `auth verify-email confirm <token>`
- `auth oauth <provider>` — prints the authorize URL
- `auth logout` — revokes the native session if one is active, otherwise signs out the cookie session

### Escape hatch
`$AFFINE_CLI graphql --query <text> [--variables <json>]` or `--query-file <path>`. Use this whenever a feature isn't exposed as a dedicated subcommand: workspace members, invites, Copilot sessions, or the advanced `workspace.search` (Elasticsearch-style) operation. Introspect with:

```bash
$AFFINE_CLI graphql --query '{ __schema { mutationType { fields { name args { name } } } } }'
$AFFINE_CLI graphql --query '{ __type(name:"WorkspaceType") { fields { name args { name } } } }'
```

## Known gotchas — read these before trusting output

1. **`doc list` returns `title: null` / `summary: null`.** The list query reads from the embedding indexer's cache. On self-hosted or freshly-created docs, those fields are empty. Three workarounds, cheapest first:
   - `doc search <ws> "keyword" --limit N` — results come back with titles already populated, so for "find docs about X" this is the shortest path.
   - `doc recent <ws>` — tends to be populated sooner than `doc list`.
   - `doc list --resolve` — follows every id up with a `doc get` call to populate title/summary. Costs one request per doc, so only reach for it when you genuinely need full coverage.

2. **Pagination uses cursors.** Response shape is `{edges: [{cursor, node}], pageInfo: {endCursor, hasNextPage, …}, totalCount}`. Two non-obvious requirements:
   - Use an `if/else` around the CLI call instead of `${CURSOR:+--after "$CURSOR"}`. The `:+` expansion word-splits differently across shells and can surface as `unexpected argument '--after X'`.
   - Write each page straight to a file and parse it from disk. Capturing large JSON via `RESP=$(…)` then `echo "$RESP"` can intermittently fail in agent harnesses (NUL stripping, encoding round-trips), even though the bytes are technically valid.

   ```bash
   : > /tmp/docs.jsonl
   CURSOR=
   while :; do
     if [ -z "$CURSOR" ]; then
       $AFFINE_CLI doc list "$WS" --first 100 > /tmp/page.json
     else
       $AFFINE_CLI doc list "$WS" --first 100 --after "$CURSOR" > /tmp/page.json
     fi
     CURSOR=$(python3 <<'PY'
   import json
   d = json.load(open("/tmp/page.json"))["workspace"]["docs"]
   with open("/tmp/docs.jsonl", "a") as f:
       for e in d["edges"]:
           f.write(json.dumps(e["node"]) + "\n")
   print(d["pageInfo"]["endCursor"] if d["pageInfo"]["hasNextPage"] else "")
   PY
   )
     [ -z "$CURSOR" ] && break
   done
   wc -l /tmp/docs.jsonl
   ```

   `totalCount` in the response can exceed the number of edges you see — trashed / permission-filtered docs are counted but not returned. Don't treat that as a pagination bug.

3. **Content commands use the realtime sync protocol, not GraphQL.** Tags, collections, folders, properties, block edits and Markdown import/export all read and write Yjs docs over Socket.IO. The CLI picks the join style from the server's `/info` version (`space:join` up to 0.27.4, `space:join-batch` from 0.27.5-beta.3). If a proxy hides `/info`, set `AFFINE_WS_JOIN_MODE=legacy|batch`. Sync protocol 2 (`AFFINE_WS_PROTOCOL_VERSION=2`) is read-only here: writes fail with `sync_protocol_unsupported`.

4. **`doc trash` is recoverable; `doc delete` is not, but it does not erase content.** `doc trash` sets AFFiNE's trash flag (the doc shows in the UI's Trash, `doc read` reports `inTrash: true`, `doc restore` brings it back). `doc delete --confirm <id>` unlinks the doc and removes its page entry for good, so it vanishes from the UI. AFFiNE servers (0.27.x, canary too) acknowledge the content delete without doing it, so the doc still loads by id: the result says `contentRetained: true` with a warning. Tell the user that when they ask to delete something sensitive; editing the content away first (`doc replace --allow-empty`) is the only client-side mitigation, and version history still holds the old snapshots.

5. **Ids can start with `-`.** AFFiNE ids are nanoids, and some begin with `-`, which the argument parser reads as a flag. Pass those with `--option=<id>` or put positional ids after `--` (e.g. `doc read -- "$WS" "-abc…"`).

6. **`blob upload --mode presigned|multipart` may be downgraded.** On self-hosted servers without object storage, `createBlobUpload` returns `method: "GRAPHQL"`. `--mode auto` falls back transparently; explicit `--mode presigned` or `--mode multipart` errors out with a clear message saying to use `auto` or `graphql`. Default to `--mode auto`.

7. **`blob upload` key = filename.** The legacy GraphQL upload path picks the blob key from the multipart filename, not from `--key`. If you need a specific key, use `--mode presigned` (where supported) or rename the file on disk first.

8. **Rate limits.** Default is 120 req / 60 s; sensitive endpoints are stricter. When iterating over many docs, add a small sleep or batch through `doc recent`/`doc search` instead of hammering `doc get`.

9. **"Empty doc" has no clean API signal.** `doc read`/`doc fidelity` now show the actual blocks, which settles it for any single doc. `DocType` exposes `title`, `summary`, and `mode`, but **no** `contentLength`, `blockCount`, or `children` field, so you cannot reliably tell a brand-new blank page from an intentional section-header page (e.g. Head / Torso / Arms that act as parents) from the list response alone. Treat these cues as *candidates only* and confirm with the user before trashing:
   - **Strong candidate:** `title` is null or visually an id-like string, `summary` is empty, `createdAt ≈ updatedAt` (within seconds), no one else has touched it.
   - **Ambiguous:** `summary` empty but `title` is a real word (often parent/index pages — _do not_ auto-trash).
   Always `--resolve` before classifying, because raw `doc list` nulls are the indexer cache, not real emptiness.

## Common task recipes

### "List every doc with its real title"

Same pagination skeleton as gotcha #2 but with `--resolve` and a richer per-doc projection:

```bash
WS=$($AFFINE_CLI workspace list | python3 -c 'import json,sys; print(json.load(sys.stdin)["workspaces"][0]["id"])')
: > /tmp/docs.jsonl
CURSOR=
while :; do
  if [ -z "$CURSOR" ]; then
    $AFFINE_CLI doc list "$WS" --first 100 --resolve > /tmp/page.json
  else
    $AFFINE_CLI doc list "$WS" --first 100 --resolve --after "$CURSOR" > /tmp/page.json
  fi
  CURSOR=$(python3 <<'PY'
import json
d = json.load(open("/tmp/page.json"))["workspace"]["docs"]
with open("/tmp/docs.jsonl", "a") as f:
    for e in d["edges"]:
        n = e["node"]
        f.write(json.dumps({
            "id":            n["id"],
            "title":         n.get("title"),
            "summary":       n.get("summary"),
            "createdAt":     n.get("createdAt"),
            "updatedAt":     n.get("updatedAt"),
            "mode":          n.get("mode"),
            "public":        n.get("public"),
            "creatorId":     n.get("creatorId"),
            "lastUpdaterId": n.get("lastUpdaterId"),
        }) + "\n")
print(d["pageInfo"]["endCursor"] if d["pageInfo"]["hasNextPage"] else "")
PY
)
  [ -z "$CURSOR" ] && break
done
wc -l /tmp/docs.jsonl
```

Fields available on each node: `id`, `title`, `summary`, `mode`, `public`, `defaultRole`, `createdAt`, `updatedAt`, `creatorId`, `lastUpdaterId`, `workspaceId`. No `contentLength` or `blockCount` — see gotcha #9 for why that matters.

### "Find the doc called X"

```bash
$AFFINE_CLI doc search "$WS" "X" --limit 10 \
  | python3 -c 'import json,sys; [print(r["docId"], "::", r["title"]) for r in json.loads(sys.stdin.read(), strict=False)["workspace"]["searchDocs"]]'
```

`doc search` returns titles populated even when `doc list` doesn't, so reach for it first. If search misses (indexer lag), fall back to listing + `--resolve` and match titles client-side.

### "Clean up the empty docs"

The skill can't decide what "empty" means on its own (see gotcha #9). Two-phase flow: classify, ask, trash.

```bash
# 1. Fully resolved dump of every doc — run the "List every doc with its real title"
#    recipe above so /tmp/docs.jsonl exists.

# 2. Bucket candidates into "very likely empty" vs "needs confirmation".
#    Also fetch the current user so we can check "only I have touched this doc".
ME=$($AFFINE_CLI auth whoami | python3 -c 'import json,sys; print(json.load(sys.stdin)["currentUser"]["id"])')
python3 <<PY
import json, re
from datetime import datetime, timezone

ME = "$ME"
# AFFiNE doc ids are nanoid-ish: ~21 chars, alnum + '-'/'_', mixed case and usually a digit.
NANOID = re.compile(r'^[A-Za-z0-9_-]{18,}\$')
def looks_like_nanoid(s):
    return bool(NANOID.match(s)) and any(c.isdigit() for c in s) and any(c.isupper() for c in s)
def ts(v):
    try: return datetime.fromisoformat(v.replace("Z","+00:00"))
    except Exception: return None
def untouched(d):
    a, b = ts(d.get("createdAt")), ts(d.get("updatedAt"))
    if not a or not b: return False
    return abs((b - a).total_seconds()) <= 5  # within a few seconds = never edited
def only_me(d):
    c, u = d.get("creatorId"), d.get("lastUpdaterId")
    return ME and c == ME and u == ME

strong, maybe = [], []
for line in open("/tmp/docs.jsonl"):
    d = json.loads(line)
    t = (d.get("title") or "").strip()
    s = (d.get("summary") or "").strip()
    if (not t or looks_like_nanoid(t)) and not s and untouched(d) and only_me(d):
        strong.append({"id": d["id"], "title": t or "(null)", "createdAt": d.get("createdAt")})
    elif not s and untouched(d):
        # titled, empty body, never edited — could still be a parent/index page.
        maybe.append({"id": d["id"], "title": t})
print("STRONG CANDIDATES (probably safe to trash):")
for x in strong: print(" ", x)
print(f"\\nNEEDS CONFIRMATION ({len(maybe)} docs, likely section headers or stubs):")
for x in maybe: print(" ", x)
PY

# 3. Show both lists to the user, get explicit approval, THEN trash only the approved ids:
for id in $APPROVED_IDS; do
  $AFFINE_CLI doc trash "$WS" "$id" | python3 -c 'import json,sys; print(json.load(sys.stdin)["status"])'
done
```

Signals the bucketer uses (all four must hold for a STRONG candidate):
- `title` is null, empty, or nanoid-like (mixed-case 18+ char blob with a digit — looks like an id, not a word).
- `summary` is empty.
- `updatedAt` is within ~5 s of `createdAt` — nobody has ever typed in it.
- `creatorId == lastUpdaterId == current user` — no other collaborator has touched it.

Docs whose `updatedAt` is far past `createdAt` are *intentionally* dropped from both buckets — someone spent time in them, so the empty summary is indexer lag, not emptiness. Real words as titles — even short ones like `fstab`, `Linux`, `Arms`, `Thor` — almost always mean "intentional parent / index page". Ask, don't trash.

### "How full is the workspace?"

`blob usage` returns two distinct numbers — explain both to the user:

- `blobLimit` — the **per-blob** size cap (on Pro this is 100 MB). A single file bigger than this is rejected.
- `storageQuota` / `usedStorageQuota` — the **total** bytes the workspace is using across all blobs.

```bash
$AFFINE_CLI blob usage "$WS" | python3 -c '
import json, sys
d = json.load(sys.stdin)["workspace"]
q, h = d["quota"], d["quota"]["humanReadable"]
used_mb = q["usedStorageQuota"] / 1_048_576
total_mb = q["storageQuota"] / 1_048_576
print(f"used:  {used_mb:,.1f} MB of {h[\"storageQuota\"]} total ({100*used_mb/total_mb:.2f}%)")
print(f"per-blob limit: {h[\"blobLimit\"]}")
'
```

### "Who can edit this doc?"

No dedicated subcommand — use the raw GraphQL field:

```bash
$AFFINE_CLI graphql --query '
  query($w:String!,$d:String!){ workspace(id:$w){ doc(docId:$d){
    defaultRole
    grantedUsersList(pagination:{first:100}){ edges{ node { user{ id name email } role } } }
  } } }' \
  --variables "{\"w\":\"$WS\",\"d\":\"$DOC\"}"
```

### Advanced search with filters

`doc search` only exposes keyword + limit. For anything richer (boolean/match/boost/exists), use the raw `workspace.search` or `workspace.aggregate` operation through `graphql`. Avoid `workspace.searchDocs`: on 0.27.4 it fails with a 500 on blocks indexed before 0.27, which is why `doc search` uses `aggregate`.

```bash
$AFFINE_CLI graphql --query-file search.graphql --variables '{"id":"…","input":{"table":"doc","query":{…},"options":{…}}}'
```

Introspect `SearchInput`, `SearchQuery`, `SearchOptions`, `SearchTable` first to see the available fields.

## When the user asks for something this CLI can't do

- **Uploading images into a doc** → upload with `blob upload`, then insert `--block '{"type":"image","source_id":"<blob key>"}'`. Markdown images are imported as bookmarks, not uploaded.
- **Database formulas, filters and sorts, presentation order, Copilot sessions** → not wrapped; use the `graphql` subcommand or the web app.

## Before invoking a destructive command

Always confirm with the user before running `doc trash`, `doc delete`, `doc replace`, `block delete`, `folder delete`, `collection delete`, `property delete`, `tag delete`, `workspace delete`, `blob delete --permanently`, `blob release`, or `workspace update --public`. Show the list of ids / the exact command first, wait for the green light, then run it.
