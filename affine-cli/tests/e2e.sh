#!/usr/bin/env bash
# End-to-end test of affine-cli against the mock AFFiNE server, in both sync modes.
#
#   (cd affine-cli/tests/mock-server && npm install)   # once
#   cargo build -p affine-cli && affine-cli/tests/e2e.sh
#
# Every write goes through real Yjs (JS) on the server side, so this checks that what
# yrs produces decodes in the reference implementation, not just in our own code.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
BIN="${BIN:-$ROOT/target/debug/affine-cli}"
MOCK="$ROOT/affine-cli/tests/mock-server/server.mjs"
PASS=0
PIDS=()
trap 'kill "${PIDS[@]}" 2>/dev/null || true' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }
ok() { PASS=$((PASS + 1)); }
# jget JSON PYEXPR -> prints python expression evaluated on parsed JSON `d`
jget() { python3 -c "import json,sys; d=json.loads(sys.argv[1]); print($2)" "$1" "${@:3}"; }
expect() { [[ "$1" == "$2" ]] || fail "$3: expected [$2] got [$1]"; ok; }
cli() { "$BIN" "$@"; }
err_code() { local out; out=$("$BIN" "$@" 2>&1 >/dev/null) && fail "expected failure: $*"; jget "$out" 'd["code"]'; }
server_doc() { curl -sf "http://127.0.0.1:$PORT/debug/docs/ws1/$1"; }

run_suite() {
  local mode=$1
  PORT=$2
  MODE=$mode PORT=$PORT node "$MOCK" >/tmp/affine-mock-$mode.log 2>&1 &
  local pid=$!
  PIDS+=("$pid")
  for _ in $(seq 50); do curl -sf "http://127.0.0.1:$PORT/info" >/dev/null && break; sleep 0.1; done
  export AFFINE_BASE_URL="http://127.0.0.1:$PORT" AFFINE_API_TOKEN=test-token
  echo "== $mode mode"

  # Tags
  local tag; tag=$(cli tag create ws1 Robotics)
  expect "$(jget "$tag" 'd["created"]')" True "tag create"

  # Docs and hierarchy
  local parent child
  parent=$(jget "$(cli doc create ws1 --title Projects --kind project-hub --tag robotics)" 'd["docId"]')
  child=$(jget "$(cli doc create ws1 --title 'Arm build' --parent "$parent" --markdown $'# Arm\n\nServo **torque** notes.\n\n- [ ] order servos\n')" 'd["docId"]')
  expect "$(jget "$(cli doc children ws1 "$parent")" 'd["children"][0]["docId"]')" "$child" "children"
  expect "$(jget "$(cli doc backlinks ws1 "$child")" 'd["backlinks"][0]["docId"]')" "$parent" "backlinks"
  expect "$(jget "$(cli doc tree ws1)" 'sys.argv[2] in [r["docId"] for r in d["roots"]]' "$parent")" True "tree root"
  expect "$(jget "$(cli tag docs ws1 Robotics)" 'len(d["docs"])')" 1 "tag docs"

  # Content editing
  cli doc append ws1 "$child" --section Arm --markdown 'Added under the heading.' >/dev/null
  local blocks; blocks=$(cli block find ws1 "$child" --query added)
  local para; para=$(jget "$blocks" 'd["blocks"][0]["id"]')
  cli block update ws1 "$child" "$para" --text 'Now **edited**' --type quote >/dev/null
  expect "$(jget "$(cli block get ws1 "$child" "$para")" 'd["type"]+"|"+d["text"]')" "quote|Now edited" "block update"
  cli doc append ws1 "$child" --block '{"type":"callout","text":"Careful","icon":"⚠️"}' --before "$para" >/dev/null
  local md; md=$(cli doc export ws1 "$child" --raw)
  [[ "$md" == *"> [!WARNING]"* && "$md" == *"> Now **edited**"* ]] || fail "export: $md"; ok
  cli block delete ws1 "$child" "$para" >/dev/null
  expect "$(jget "$(cli block find ws1 "$child" --query edited)" 'len(d["blocks"])')" 0 "block delete"

  # Replace + round trip
  local src=$'# Title\n\nPara with [link](https://x.y) and $x^2$.\n\n1. one\n2. two\n\n```rust\nfn main() {}\n```\n'
  cli doc replace ws1 "$child" --markdown "$src" >/dev/null
  expect "$(cli doc export ws1 "$child" --raw)" "${src%$'\n'}" "markdown round trip"
  [[ "$(err_code doc replace ws1 "$child" --markdown '')" == markdown_empty ]] || fail "empty replace"; ok

  # Reference implementation can read what we wrote (deltas with formatting).
  server_doc "$child" | python3 -c '
import json,sys
d=json.load(sys.stdin)
runs=[r for t in d["deltas"].values() for v in t.values() for r in v]
assert any(r.get("attributes",{}).get("link")=="https://x.y" for r in runs), runs
assert any(r.get("attributes",{}).get("latex")=="x^2" for r in runs), runs
' || fail "server-side Yjs check"; ok

  # Tables
  cli doc append ws1 "$child" --markdown $'| A | B |\n| --- | --- |\n| 1 | 2 |\n' >/dev/null
  local table; table=$(jget "$(cli block find ws1 "$child" --flavour table)" 'd["blocks"][0]["id"]')
  cli table add-rows ws1 "$child" "$table" --row '3 | 4' >/dev/null
  cli table set-cell ws1 "$child" "$table" 2 1 four >/dev/null
  expect "$(jget "$(cli table get ws1 "$child" "$table")" 'd["cells"]')" "[['A', 'B'], ['1', '2'], ['3', 'four']]" "table"

  # Databases
  local db; db=$(cli doc append ws1 "$child" --block '{"type":"database","title":"Parts","kanban":true}')
  db=$(jget "$db" 'd["blockIds"][0]')
  cli db add-column ws1 "$child" "$db" Qty --type number >/dev/null
  local row; row=$(jget "$(cli db add-row ws1 "$child" "$db" --title Servo --cell Status=Done --cell Qty=12)" 'd["rowId"]')
  cli db add-view ws1 "$child" "$db" Grid >/dev/null
  local dbj; dbj=$(cli db get ws1 "$child" "$db")
  expect "$(jget "$dbj" 'd["rows"][0]["cells"]["Status"], d["rows"][0]["cells"]["Qty"], len(d["views"])')" "Done 12 2" "database"
  cli db update-row ws1 "$child" "$db" "$row" --cell Qty= >/dev/null
  expect "$(jget "$(cli db get ws1 "$child" "$db")" 'd["rows"][0]["cells"]["Qty"]')" None "db clear cell"

  # Canvas and mindmaps
  local s1 s2
  s1=$(jget "$(cli canvas add ws1 "$child" shape --json '{"x":0,"y":0,"text":"A"}')" 'd["elementId"]')
  s2=$(jget "$(cli canvas add ws1 "$child" shape --json '{"x":300,"y":0,"text":"B"}')" 'd["elementId"]')
  cli canvas add ws1 "$child" connector --json "{\"sourceId\":\"$s1\",\"targetId\":\"$s2\",\"label\":\"to\"}" >/dev/null
  cli canvas add-block ws1 "$child" frame --json "{\"x\":-50,\"y\":-50,\"width\":600,\"height\":300,\"text\":\"Group\",\"children\":[\"$s1\",\"$s2\"]}" >/dev/null
  expect "$(jget "$(cli canvas get ws1 "$child")" 'len(d["elements"])')" 3 "canvas elements"
  local mm; mm=$(cli mindmap create ws1 "$child" --markdown $'- Robot\n  - Arm\n  - Base\n' --layout balance)
  local mmid; mmid=$(jget "$mm" 'd["mindmapId"]')
  cli mindmap add-node ws1 "$child" "$mmid" --parent "$(jget "$mm" 'd["rootId"]')" --text Sensors >/dev/null
  expect "$(jget "$(cli mindmap get ws1 "$child" "$mmid")" 'len(d["nodes"])')" 4 "mindmap"
  cli canvas delete ws1 "$child" "$mmid" >/dev/null
  expect "$(jget "$(cli canvas get ws1 "$child" --type shape)" 'len(d["elements"])')" 2 "mindmap delete takes nodes"

  # Collections, folders, icons, properties, journal
  cli collection create ws1 Hardware --rules '{"match":"any","filters":[{"field":"tag","operator":"equals","value":"robotics"}]}' >/dev/null
  expect "$(jget "$(cli collection get ws1 Hardware)" 'd["collection"]["allowList"]==[sys.argv[2]]' "$parent")" True "collection rules"
  local folder; folder=$(jget "$(cli folder create ws1 Work)" 'd["id"]')
  cli folder link ws1 "$folder" doc "$child" >/dev/null
  cli folder icon ws1 "$folder" --set '🤖' >/dev/null
  expect "$(jget "$(cli folder list ws1)" 'd[0]["children"][0]["data"]')" "$child" "folder link"
  expect "$(jget "$(cli folder icon ws1 "$folder")" 'd["icon"]["unicode"]')" "🤖" "folder icon"
  cli property create ws1 Status --type text >/dev/null
  cli property set ws1 "$child" Status Building >/dev/null
  cli doc journal ws1 "$child" --date 2026-12-06 >/dev/null
  local props; props=$(cli property get ws1 "$child")
  expect "$(jget "$props" 'd["properties"][0]["value"], d["journal"], d["createdBy"]')" "Building 2026-12-06 user-1" "properties"

  # Rename, trash, templates, move, delete
  cli doc rename ws1 "$child" 'Arm v2' >/dev/null
  expect "$(jget "$(cli doc read ws1 "$child")" 'd["title"]')" "Arm v2" "rename"
  cli doc trash ws1 "$child" >/dev/null
  expect "$(jget "$(cli doc read ws1 "$child")" 'd["inTrash"]')" True "trash"
  cli doc restore ws1 "$child" >/dev/null
  local tpl; tpl=$(jget "$(cli doc create ws1 --title 'Meeting {{date}}' --markdown 'With {{who}}.')" 'd["docId"]')
  local inst; inst=$(cli doc template use ws1 "$tpl" --var date=2026-12-06 --var who=Ana)
  expect "$(cli doc export ws1 "$(jget "$inst" 'd["docId"]')" --raw)" "With Ana." "template"
  cli doc move ws1 "$child" --root >/dev/null
  expect "$(jget "$(cli doc children ws1 "$parent")" 'len(d["children"])')" 0 "move to root"
  [[ "$(err_code doc delete ws1 "$tpl" --confirm nope)" == confirmation_mismatch ]] || fail "delete confirm"; ok
  cli doc delete ws1 "$tpl" --confirm "$tpl" >/dev/null
  curl -sf "http://127.0.0.1:$PORT/debug/docs/ws1/$tpl" >/dev/null && fail "doc content still present"; ok

  # Sync protocol guard rails
  [[ "$(AFFINE_WS_PROTOCOL_VERSION=2 err_code tag create ws1 X)" == sync_protocol_unsupported || "$mode" == legacy ]] || fail "protocol 2 must refuse writes"; ok
  if [[ "$mode" == batch ]]; then
    [[ "$(AFFINE_WS_JOIN_MODE=legacy err_code tag list ws1)" == sync_version_rejected ]] || fail "legacy join on batch server"; ok
    local stats; stats=$(curl -sf "http://127.0.0.1:$PORT/debug/stats")
    expect "$(jget "$stats" 'set(i for i in d["pushIntents"])')" "{'create'}" "batch pushes carry intent"
  fi
  kill $pid 2>/dev/null || true
}

run_suite legacy 3988
run_suite batch 3989

# Large docs: a ~1 MiB update syncs, and a server that drops the socket fails fast.
big_markdown() { python3 -c 'print("\n\n".join(f"Paragraph {i} with some filler text." for i in range(2000)))'; }
PORT=3990
MODE=batch PORT=$PORT node "$MOCK" >/tmp/affine-mock-big.log 2>&1 &
PIDS+=("$!")
for _ in $(seq 50); do curl -sf "http://127.0.0.1:$PORT/info" >/dev/null && break; sleep 0.1; done
export AFFINE_BASE_URL="http://127.0.0.1:$PORT"
big=$(jget "$(cli doc create ws1 --title Big --markdown "$(big_markdown)")" 'd["docId"]')
expect "$(cli doc read ws1 "$big" | python3 -c 'import json,sys; print(len(json.load(sys.stdin)["blocks"]))')" 2003 "large doc"
PORT=3991
MODE=batch PORT=$PORT MAX_BUFFER=100000 node "$MOCK" >/tmp/affine-mock-small.log 2>&1 &
PIDS+=("$!")
for _ in $(seq 50); do curl -sf "http://127.0.0.1:$PORT/info" >/dev/null && break; sleep 0.1; done
export AFFINE_BASE_URL="http://127.0.0.1:$PORT"
start=$SECONDS
code=$(err_code doc create ws1 --title Big --markdown "$(big_markdown)")
[[ "$code" == sync_disconnected || "$code" == write_ack_uncertain ]] || fail "oversized push: $code"; ok
(( SECONDS - start < 10 )) || fail "oversized push took $((SECONDS - start))s, should fail fast"; ok
echo "e2e: $PASS checks passed"
