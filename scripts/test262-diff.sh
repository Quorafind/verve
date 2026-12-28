#!/usr/bin/env bash
# Differential test262 runner comparing two runtime modes (default: BOA_TIER=t0 vs BOA_TIER=t1-eager).
#
# Usage:
#   scripts/test262-diff.sh [options]
#
# Options:
#   --suite <rel-path>     Suite directory relative to test262 root (default: test)
#   --test262 <dir>        Path to the test262 repository (default: E:/test262)
#   --mode-a <env>         Space-separated KEY=VAL env overrides for mode A (default: BOA_TIER=t0)
#   --mode-b <env>         Space-separated KEY=VAL env overrides for mode B (default: BOA_TIER=t1-eager)
#   --tester <bin>         Prebuilt boa_tester binary to reuse instead of building via cargo
#   --config <file>        Path to test262_config.toml (default: crates/boa/test262_config.toml)
#   --keep-output <dir>    Keep raw JSON outputs in <dir> instead of a temporary directory
#   -h, --help             Show this help message
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

SUITE="test"
TEST262_DIR="E:/test262"
MODE_A="BOA_TIER=t0"
MODE_B="BOA_TIER=t1-eager"
TESTER_BIN=""
CONFIG_FILE="$REPO_ROOT/crates/boa/test262_config.toml"
KEEP_OUTPUT=""

usage() {
    sed -n '2,15p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

die() {
    echo "test262-diff: $*" >&2
    exit 2
}

to_native_path() {
    local path="$1"
    if command -v cygpath >/dev/null 2>&1; then
        cygpath -m "$path"
    else
        printf '%s\n' "$path"
    fi
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --suite)
            [ "$#" -ge 2 ] || die "--suite requires a value"
            SUITE="$2"
            shift 2
            ;;
        --suite=*)
            SUITE="${1#*=}"
            shift
            ;;
        --test262)
            [ "$#" -ge 2 ] || die "--test262 requires a value"
            TEST262_DIR="$2"
            shift 2
            ;;
        --test262=*)
            TEST262_DIR="${1#*=}"
            shift
            ;;
        --mode-a)
            [ "$#" -ge 2 ] || die "--mode-a requires a value"
            MODE_A="$2"
            shift 2
            ;;
        --mode-a=*)
            MODE_A="${1#*=}"
            shift
            ;;
        --mode-b)
            [ "$#" -ge 2 ] || die "--mode-b requires a value"
            MODE_B="$2"
            shift 2
            ;;
        --mode-b=*)
            MODE_B="${1#*=}"
            shift
            ;;
        --tester)
            [ "$#" -ge 2 ] || die "--tester requires a value"
            TESTER_BIN="$2"
            shift 2
            ;;
        --tester=*)
            TESTER_BIN="${1#*=}"
            shift
            ;;
        --config)
            [ "$#" -ge 2 ] || die "--config requires a value"
            CONFIG_FILE="$2"
            shift 2
            ;;
        --config=*)
            CONFIG_FILE="${1#*=}"
            shift
            ;;
        --keep-output)
            [ "$#" -ge 2 ] || die "--keep-output requires a value"
            KEEP_OUTPUT="$2"
            shift 2
            ;;
        --keep-output=*)
            KEEP_OUTPUT="${1#*=}"
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            die "unknown option: $1 (use --help for usage)"
            ;;
    esac
done

[ -d "$TEST262_DIR" ] || die "test262 directory not found: $TEST262_DIR"
[ -f "$CONFIG_FILE" ] || die "config file not found: $CONFIG_FILE"

if [ -n "$TESTER_BIN" ]; then
    [ -x "$TESTER_BIN" ] || die "tester binary is not executable: $TESTER_BIN"
    TESTER_CMD=("$TESTER_BIN")
else
    MANIFEST="$REPO_ROOT/crates/boa/Cargo.toml"
    echo "Building boa_tester (release, boa_engine/jit)..." >&2
    cargo build --release --manifest-path "$MANIFEST" -p boa_tester --features boa_engine/jit
    TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_ROOT/crates/boa/target}"
    if [ -x "$TARGET_DIR/release/boa_tester.exe" ]; then
        TESTER_CMD=("$TARGET_DIR/release/boa_tester.exe")
    elif [ -x "$TARGET_DIR/release/boa_tester" ]; then
        TESTER_CMD=("$TARGET_DIR/release/boa_tester")
    else
        TESTER_CMD=(cargo run --release --manifest-path "$MANIFEST" -p boa_tester --features boa_engine/jit --)
    fi
fi

CLEANUP_DIR=""
if [ -n "$KEEP_OUTPUT" ]; then
    mkdir -p "$KEEP_OUTPUT"
    WORK_DIR="$KEEP_OUTPUT"
else
    WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/test262-diff.XXXXXX")"
    CLEANUP_DIR="$WORK_DIR"
fi

cleanup() {
    if [ -n "$CLEANUP_DIR" ] && [ -d "$CLEANUP_DIR" ]; then
        rm -rf "$CLEANUP_DIR"
    fi
}
trap cleanup EXIT

OUT_A="$WORK_DIR/mode-a"
OUT_B="$WORK_DIR/mode-b"
rm -rf "$OUT_A" "$OUT_B"
mkdir -p "$OUT_A" "$OUT_B"

NATIVE_TEST262="$(to_native_path "$TEST262_DIR")"
NATIVE_CONFIG="$(to_native_path "$CONFIG_FILE")"
NATIVE_OUT_A="$(to_native_path "$OUT_A")"
NATIVE_OUT_B="$(to_native_path "$OUT_B")"

run_mode() {
    local label="$1"
    local mode_spec="$2"
    local out_dir="$3"
    local -a env_args=(
        -u GITHUB_REF
        -u BOA_TIER
        -u BOA_JIT
        -u BOA_JIT_THRESHOLD
        -u BOA_JIT_TYPED_ALL
        -u BOA_JIT_BACKGROUND
        -u BOA_T2_SYNC
        -u BOA_DEOPT_STRESS
        -u BOA_INVALIDATE_STRESS
        -u BOA_GC_ZEAL
        -u BOA_GC_MOVE_ALL
        -u BOA_HEAP_VERIFY
        -u VERVE_JIT
        -u VERVE_JIT_THRESHOLD
        -u VERVE_JIT_BACKGROUND
    )

    if [ -n "$mode_spec" ]; then
        local -a pairs=()
        read -r -a pairs <<< "$mode_spec"
        local pair
        for pair in "${pairs[@]}"; do
            case "$pair" in
                *=*) env_args+=("$pair") ;;
                *) die "invalid env assignment in $label: '$pair' (expected KEY=VALUE)" ;;
            esac
        done
    fi

    echo "=== Running $label [${mode_spec:-default}] on $SUITE ===" >&2
    env "${env_args[@]}" "${TESTER_CMD[@]}" run \
        --test262-path "$NATIVE_TEST262" \
        --config "$NATIVE_CONFIG" \
        --suite "$SUITE" \
        --output "$out_dir"
}

run_mode "mode-a" "$MODE_A" "$NATIVE_OUT_A"
run_mode "mode-b" "$MODE_B" "$NATIVE_OUT_B"

JSON_A="$OUT_A/latest.json"
JSON_B="$OUT_B/latest.json"
[ -f "$JSON_A" ] || die "missing JSON output for mode-a: $JSON_A (note: --suite must be a directory)"
[ -f "$JSON_B" ] || die "missing JSON output for mode-b: $JSON_B (note: --suite must be a directory)"

NATIVE_JSON_A="$(to_native_path "$JSON_A")"
NATIVE_JSON_B="$(to_native_path "$JSON_B")"

compare_with_python() {
    local py="$1"
    "$py" - "$NATIVE_JSON_A" "$NATIVE_JSON_B" "$MODE_A" "$MODE_B" <<'PY'
import json
import sys

path_a, path_b, label_a, label_b = sys.argv[1:5]
STATUS = {"O": "Passed", "I": "Ignored", "F": "Failed", "P": "Panic"}
TIMING_PATTERNS = ("Atomics/notify", "Atomics.notify")


def flatten(suite, prefix=""):
    name = suite.get("n", "")
    cur = f"{prefix}/{name}" if prefix and name else (name or prefix)
    out = {}
    for test in suite.get("t", []):
        key = f"{cur}/{test['n']}.js" if cur else f"{test['n']}.js"
        out[key] = test["r"]
    for child in suite.get("s", []):
        out.update(flatten(child, cur))
    return out


def summarize(stats):
    total = stats.get("t", 0)
    passed = stats.get("o", 0)
    ignored = stats.get("i", 0)
    panics = stats.get("p", 0)
    failed = total - passed - ignored
    return f"total={total} passed={passed} failed={failed} ignored={ignored} panics={panics}"


with open(path_a, "r", encoding="utf-8") as fh:
    data_a = json.load(fh)
with open(path_b, "r", encoding="utf-8") as fh:
    data_b = json.load(fh)

tests_a = flatten(data_a["r"])
tests_b = flatten(data_b["r"])

print(f"Mode A [{label_a or 'default'}]: {summarize(data_a['r'].get('a', {}))}")
print(f"Mode B [{label_b or 'default'}]: {summarize(data_b['r'].get('a', {}))}")

diffs = []
timing_diffs = []
all_tests = sorted(set(tests_a) | set(tests_b))
for test in all_tests:
    ra = tests_a.get(test)
    rb = tests_b.get(test)
    if ra != rb:
        sa = STATUS.get(ra, "<missing>" if ra is None else str(ra))
        sb = STATUS.get(rb, "<missing>" if rb is None else str(rb))
        entry = f"  {test}: {sa} -> {sb}"
        if any(pat in test for pat in TIMING_PATTERNS):
            timing_diffs.append(entry)
        else:
            diffs.append(entry)

if diffs:
    print(f"\nDifferences ({len(diffs)}):")
    for line in diffs:
        print(line)

if timing_diffs:
    print(f"\nKnown timing-sensitive differences ({len(timing_diffs)}; re-run to confirm):")
    for line in timing_diffs:
        print(line)

total_diffs = len(diffs) + len(timing_diffs)
if total_diffs == 0:
    print(f"\nOK: 0 differences across {len(all_tests)} tests.")
    sys.exit(0)

print(f"\nFAIL: {total_diffs} difference(s) across {len(all_tests)} tests.")
sys.exit(1)
PY
}

compare_with_node() {
    node - "$NATIVE_JSON_A" "$NATIVE_JSON_B" "$MODE_A" "$MODE_B" <<'JS'
const fs = require("fs");
const [pathA, pathB, labelA, labelB] = process.argv.slice(2);
const STATUS = { O: "Passed", I: "Ignored", F: "Failed", P: "Panic" };
const TIMING_PATTERNS = ["Atomics/notify", "Atomics.notify"];

function flatten(suite, prefix = "") {
  const name = suite.n || "";
  const cur = prefix && name ? `${prefix}/${name}` : (name || prefix);
  const out = new Map();
  for (const test of suite.t || []) {
    const key = cur ? `${cur}/${test.n}.js` : `${test.n}.js`;
    out.set(key, test.r);
  }
  for (const child of suite.s || []) {
    for (const [k, v] of flatten(child, cur)) {
      out.set(k, v);
    }
  }
  return out;
}

function summarize(stats = {}) {
  const total = stats.t || 0;
  const passed = stats.o || 0;
  const ignored = stats.i || 0;
  const panics = stats.p || 0;
  const failed = total - passed - ignored;
  return `total=${total} passed=${passed} failed=${failed} ignored=${ignored} panics=${panics}`;
}

const dataA = JSON.parse(fs.readFileSync(pathA, "utf8"));
const dataB = JSON.parse(fs.readFileSync(pathB, "utf8"));
const testsA = flatten(dataA.r);
const testsB = flatten(dataB.r);

console.log(`Mode A [${labelA || "default"}]: ${summarize(dataA.r.a)}`);
console.log(`Mode B [${labelB || "default"}]: ${summarize(dataB.r.a)}`);

const allTests = Array.from(new Set([...testsA.keys(), ...testsB.keys()])).sort();
const diffs = [];
const timingDiffs = [];
for (const test of allTests) {
  const ra = testsA.get(test);
  const rb = testsB.get(test);
  if (ra !== rb) {
    const sa = ra === undefined ? "<missing>" : (STATUS[ra] || String(ra));
    const sb = rb === undefined ? "<missing>" : (STATUS[rb] || String(rb));
    const entry = `  ${test}: ${sa} -> ${sb}`;
    if (TIMING_PATTERNS.some((pat) => test.includes(pat))) {
      timingDiffs.push(entry);
    } else {
      diffs.push(entry);
    }
  }
}

if (diffs.length > 0) {
  console.log(`\nDifferences (${diffs.length}):`);
  for (const line of diffs) console.log(line);
}
if (timingDiffs.length > 0) {
  console.log(`\nKnown timing-sensitive differences (${timingDiffs.length}; re-run to confirm):`);
  for (const line of timingDiffs) console.log(line);
}

const totalDiffs = diffs.length + timingDiffs.length;
if (totalDiffs === 0) {
  console.log(`\nOK: 0 differences across ${allTests.length} tests.`);
  process.exit(0);
}
console.log(`\nFAIL: ${totalDiffs} difference(s) across ${allTests.length} tests.`);
process.exit(1);
JS
}

if command -v python3 >/dev/null 2>&1 && python3 -c "import json, sys; sys.exit(0)" >/dev/null 2>&1; then
    compare_with_python python3
elif command -v python >/dev/null 2>&1 && python -c "import json, sys; sys.exit(0)" >/dev/null 2>&1; then
    compare_with_python python
elif command -v node >/dev/null 2>&1; then
    compare_with_node
else
    die "python3, python, or node is required to compare test262 JSON results"
fi
