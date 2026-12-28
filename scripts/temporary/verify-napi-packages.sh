#!/usr/bin/env bash
# Offline compatibility verifier for mainstream third-party N-API `.node` packages.
#
# Usage:
#   scripts/temporary/verify-napi-packages.sh                                      # self-check symbol table & print recipe
#   scripts/temporary/verify-napi-packages.sh --node-modules /path/to/node_modules --verve target/release/verve
#   scripts/temporary/verify-napi-packages.sh --node-modules /path/to/node_modules --electron target/release/electron
set -euo pipefail
script_dir=$(cd "$(dirname "$0")" && pwd)
cd "$script_dir/../.."

NODE_MODULES=""
VERVE_EXE=""
ELECTRON_EXE=""
OUT_REPORT=""

while [ $# -gt 0 ]; do
    case "$1" in
        --node-modules) NODE_MODULES=$2; shift 2 ;;
        --verve) VERVE_EXE=$2; shift 2 ;;
        --electron) ELECTRON_EXE=$2; shift 2 ;;
        --out) OUT_REPORT=$2; shift 2 ;;
        -h|--help)
            sed -n '2,7p' "$script_dir/verify-napi-packages.sh"
            exit 0
            ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done

DEF_PATH="crates/verve-napi/exports/napi.def"
[ -f "$DEF_PATH" ] || { echo "missing $DEF_PATH" >&2; exit 1; }
NAPI_COUNT=$(grep -cE '^[[:space:]]*(napi_|node_api_)' "$DEF_PATH" || true)
UV_COUNT=$(grep -cE '^[[:space:]]*uv_' "$DEF_PATH" || true)
echo "[self-check] napi.def symbols: $NAPI_COUNT N-API/Node-API + $UV_COUNT libuv shim = $((NAPI_COUNT + UV_COUNT)) total"

if [ -z "$NODE_MODULES" ]; then
    cat <<'EOF'

No --node-modules directory supplied; running in manifest self-check mode.
To run offline package verification against preinstalled packages:
  1. Prepare an offline directory with:
     npm install @node-rs/crc32 bufferutil sqlite3 keytar @parcel/watcher
  2. Run:
     scripts/temporary/verify-napi-packages.sh --node-modules <dir>/node_modules --verve target/release/verve

Configured package probes:
  - @node-rs/crc32     [napi-rs (Rust N-API)] (expected: pass)
  - bufferutil         [C N-API] (expected: pass)
  - sqlite3            [node-addon-api + libuv] (expected: pass)
  - keytar             [node-addon-api (OS keychain)] (expected: pass)
  - @parcel/watcher    [node-addon-api + libuv] (expected: pass)
  - better-sqlite3     [V8/NAN C++ ABI (expected unsupported -> use node:sqlite)] (expected: unsupported)
EOF
    exit 0
fi

NODE_MODULES=$(cd "$NODE_MODULES" && pwd)
if [ -z "$VERVE_EXE" ] && [ -z "$ELECTRON_EXE" ]; then
    for cand in target/release/verve target/debug/verve; do
        if [ -x "$cand" ]; then VERVE_EXE="$(pwd)/$cand"; break; fi
    done
fi
[ -n "$VERVE_EXE" ] || [ -n "$ELECTRON_EXE" ] || {
    echo "neither --verve nor --electron specified or found in target/" >&2
    exit 1
}

TMP_DIR=$(mktemp -d)
trap 'rm -rf "$TMP_DIR"' EXIT

write_probe() {
    case "$1" in
        @node-rs/crc32) cat <<'JS' > "$2"
const mod = require('@node-rs/crc32');
const v = mod.crc32(Buffer.from('hello verve'));
if (typeof v !== 'number' || v <= 0) throw new Error('unexpected crc32: ' + v);
console.log('OK crc32=' + v);
JS
            ;;
        bufferutil) cat <<'JS' > "$2"
const bu = require('bufferutil');
const src = Buffer.from([1, 2, 3, 4]);
const mask = Buffer.from([0xaa, 0xbb, 0xcc, 0xdd]);
const out = Buffer.alloc(4);
bu.mask(src, mask, out, 0, 4);
bu.unmask(out, mask);
if (!out.equals(src)) throw new Error('mask/unmask mismatch');
console.log('OK mask/unmask roundtrip');
JS
            ;;
        sqlite3) cat <<'JS' > "$2"
const sqlite3 = require('sqlite3');
const db = new sqlite3.Database(':memory:');
db.serialize(() => {
  db.run('CREATE TABLE t (x INT)', (e) => { if (e) throw e; });
  db.run('INSERT INTO t VALUES (42)', (e) => { if (e) throw e; });
  db.get('SELECT x FROM t', (e, row) => {
    if (e) throw e;
    if (!row || row.x !== 42) throw new Error('bad row');
    db.close(() => console.log('OK sqlite3 row.x=' + row.x));
  });
});
JS
            ;;
        keytar) cat <<'JS' > "$2"
const keytar = require('keytar');
if (typeof keytar.getPassword !== 'function' || typeof keytar.findCredentials !== 'function') {
  throw new Error('missing keytar exports');
}
console.log('OK keytar exports loaded');
JS
            ;;
        @parcel/watcher) cat <<'JS' > "$2"
const watcher = require('@parcel/watcher');
if (typeof watcher.subscribe !== 'function' || typeof watcher.getEventsSince !== 'function') {
  throw new Error('missing @parcel/watcher exports');
}
console.log('OK @parcel/watcher exports loaded');
JS
            ;;
        better-sqlite3) cat <<'JS' > "$2"
try {
  require('better-sqlite3');
  console.log('UNEXPECTED_LOAD');
  process.exit(2);
} catch (err) {
  console.log('EXPECTED_REJECT code=' + (err && err.code) + ' msg=' + (err && err.message));
}
JS
            ;;
    esac
}

REPORT="| Runner | Package | Status | Detail |\n|---|---|---|---|"
FAILURES=0

run_matrix() {
    local label=$1 exe=$2 mode=$3
    for pkg in @node-rs/crc32 bufferutil sqlite3 keytar @parcel/watcher better-sqlite3; do
        if [ ! -d "$NODE_MODULES/$pkg" ]; then
            REPORT+="\n| $label | \`$pkg\` | SKIP | not installed in node_modules |"
            continue
        fi
        local script="$TMP_DIR/$(echo "$pkg" | tr '@/' '__').cjs"
        write_probe "$pkg" "$script"
        local out="" rc=0
        if [ "$mode" = "verve" ]; then
            out=$(NODE_PATH="$NODE_MODULES" "$exe" run --allow-read --allow-write --allow-env --allow-addons "$script" 2>&1) || rc=$?
        else
            out=$(NODE_PATH="$NODE_MODULES" ELECTRON_RUN_AS_NODE=1 "$exe" "$script" 2>&1) || rc=$?
        fi
        out=$(echo "$out" | tr '\r\n' ' ' | tr '|' '/' | cut -c1-140)
        if [ "$rc" -eq 0 ]; then
            if [ "$pkg" = "better-sqlite3" ]; then
                REPORT+="\n| $label | \`$pkg\` | PASS (rejected as expected) | $out |"
            else
                REPORT+="\n| $label | \`$pkg\` | PASS | $out |"
            fi
        else
            REPORT+="\n| $label | \`$pkg\` | FAIL (exit $rc) | $out |"
            FAILURES=$((FAILURES + 1))
        fi
    done
}

[ -n "$VERVE_EXE" ] && run_matrix verve "$VERVE_EXE" verve
[ -n "$ELECTRON_EXE" ] && run_matrix electron "$ELECTRON_EXE" electron

echo -e "\n$REPORT"
if [ -n "$OUT_REPORT" ]; then
    echo -e "$REPORT" > "$OUT_REPORT"
    echo "Report written to $OUT_REPORT"
fi
[ "$FAILURES" -eq 0 ]
