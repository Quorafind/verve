# JavaScript front-end benchmarks

Measure how parsing, scope analysis, and bytecode generation affect the time
and memory needed to run a script for the first time. The experiments compare
Oxc with Verve's fork of Boa on fixed GitHub, React, and Vue inputs. They
exclude live page loading and rendering.

Run the commands in PowerShell from the repository root on Windows. Use
Python 3.10 or later, Node.js with `vm.SourceTextModule` support (tested with
Node.js 22), and the Rust toolchain for Verve. Stop if a command fails.
Inputs, source snapshots, binaries, and results go under `target/js-front-v1/`.

## Prepare the inputs

```powershell
$bench = 'scripts/js-frontend'
$lab = 'target/js-front-v1'
python -B "$bench/stage.py"
python -B "$bench/github.py" "$lab/github"
python -B "$bench/document.py"
python -B "$bench/frameworks.py" --fetch-vue
```

`stage.py` copies the working tree, including uncommitted changes, and adds
lazy parsing switches and counters to the copy. Skip it if you already have
a snapshot. The collector fetches the signed-out GitHub homepage and its
public scripts, then uses Node.js to read static dependencies. To resume an
interrupted capture, add `--resume` to the same command. A completed manifest
cannot be overwritten. `document.py` keeps the DOM and inline JSON from that
capture and removes scripts that run automatically and external resource
references.

React 18.3.1, Scheduler 0.23.2, and ReactDOM 18.3.1 use the repository's
production bundles and the page benchmark's CommonJS wrapper. The script
downloads Vue 3.5.13 only if missing and verifies its SHA-256 digest. To use
a local copy, replace `--fetch-vue` with `--vue C:/path/to/vue.global.prod.js`.
Once the inputs are complete, you can repeat the measurements offline.

## Build separate release binaries for timing and memory

Both builds produce the same filename. Save the timing binary before enabling
allocation tracking. Keep both binaries with the results for later verification.

```powershell
cargo build --locked --release --manifest-path "$bench/Cargo.toml" --target-dir "$bench/target"
if ($LASTEXITCODE -ne 0) { throw 'Timing build failed' }
Copy-Item "$bench/target/release/js-front.exe" "$lab/front-time.exe"
cargo build --locked --release --manifest-path "$bench/Cargo.toml" --target-dir "$bench/target" --features memory
if ($LASTEXITCODE -ne 0) { throw 'Memory profiling build failed' }
Copy-Item "$bench/target/release/js-front.exe" "$lab/front-memory.exe"
```

## Check the setup and collect baseline samples

```powershell
python -B -m unittest discover -s "$bench/tests"
$label = 'paired-01'
if (Test-Path "$lab/runs/$label") { $label = 'front-' + (Get-Date -Format 'yyyyMMdd-HHmmss') }
python -B "$bench/run.py" $label --parse 12 --execution 8 --memory 3
python -B "$bench/diagnostics/one_by_one.py" $label
```

Use a new label for each run. Each sample runs in a fresh process with a
59-second timeout. The order rotates between rounds. Inspect `inputs.json`,
`raw.jsonl`, and `summary.json` in `runs/<label>/`.

The last command reuses the label, checks the memory binary and manifest
fingerprints, then parses each reachable module separately. It writes
`one-by-one.json` only if the file does not exist. Peaks from separate
processes cannot be added together.

## Interpret the baseline

### Parsing

`us` measures microseconds. Compare `oxc` (parsing and semantic checks),
`lazy` (Boa preparsing and scope analysis), and `full` (full Boa parsing and
scope analysis). For Oxc, `syntax_us` isolates syntax parsing. Timing excludes
file reads and teardown. All syntax trees in a group remain live until timing
ends.

- `github` includes every statically reachable module.
- `github-entries` includes only the entry points.
- `github-preload-only` covers preloaded modules and dependencies outside the
  statically reachable graph.

### First execution

All baseline modes use the same Boa runtime. The first part of the mode name
(`lazy` or `full`) controls function body parsing. The second (`lazy` or
`eager`) controls bytecode generation. Check `lazy_bodies`, `lazy_bytes`,
`lazy_compiles`, and `eval_deferred` to see how much work moves to first use.

For frameworks, `us` includes parsing, compilation, and first evaluation.
Version checks and component mounting are outside the interval. For GitHub,
`us` sums offline imports of five entry points sharing a module cache. This
includes dependency handling, linking, evaluation, and microtasks. `eval_us`
covers synchronous evaluation only. Document loading and runtime creation
finish before timing starts.

### Paired differences and memory

Timings are medians. `paired_us` is the median of within-round differences
against `lazy` for parsing and `lazy-lazy` for execution. Negative values mean
the candidate took less time.

Memory runs use a separate binary. Relative to the start of each phase,
`peak_mib` measures the largest increase in Rust allocations and `live_mib`
the net increase at the end. Both exclude thread stacks, allocator
fragmentation, and separately mapped JIT pages. Windows reports `peak_ws_mib`
for the entire process lifetime, including initialization.

## Measure the cost of converting Oxc trees to Boa trees

Use the same snapshot and inputs to create the `integration` project once.
The driver checks inputs against `runs/paired-01/inputs.json`. If you already
have both binaries, run only the last command with a new label.

```powershell
python -B "$bench/diagnostics/prepare_bridge.py"
$bridge = "$lab/integration"
$config = @('--release', '--manifest-path', "$bridge/Cargo.toml", '--target-dir', "$bench/target")
cargo build @config
if ($LASTEXITCODE -ne 0) { throw 'Integration build failed' }
Copy-Item "$bench/target/release/js-front.exe" "$bridge/bridge-time.exe"
cargo build @config --locked --features memory
if ($LASTEXITCODE -ne 0) { throw 'Memory profiling build failed' }
Copy-Item "$bench/target/release/js-front.exe" "$bridge/bridge-memory.exe"
cargo test @config --locked --test behavior -- --test-threads=1
if ($LASTEXITCODE -ne 0) { throw 'Integration checks failed' }
python -B "$bench/diagnostics/integrated.py" bridge-01 --rounds 8 --memory 3
```

All modes share a binary for each measurement type. The final `-lazy` suffix
keeps bytecode compilation lazy so the comparison isolates preparsing and
conversion. The selected front end applies only to the scripts under test.
Runtime initialization uses the original parser.

| Front end | Input to the existing bytecode compiler |
|---|---|
| `lazy` | Verve's default Boa syntax tree with deferred function bodies |
| `full` | Complete syntax tree from Boa's original parser |
| `via-lazy` | Full Oxc parse, then conversion using Boa's preparser to summarize eligible bodies |
| `via-full` | Full Oxc parse and node-by-node conversion without Boa's preparser |

Both Oxc modes check for early errors and share Boa's scope analysis,
bytecode compiler, heap, interpreter, and JIT. Each top-level input must
convert exactly once. Unsupported syntax fails the sample. With `via-lazy`,
the compiler reparses a deferred body from source on first call.
`via-full-lazy` avoids that reparse while still deferring bytecode generation.

For the reference inputs, `adapted` must be 1 per framework and 36 for the
reachable graph. Boa controls require 0. `oxc_us` includes semantic checks,
`convert_us` measures conversion, and `scope_us` measures Boa scope analysis.
Total time also includes work such as releasing each module's Oxc arena after
conversion. The compiler's input trees remain live. Compare `us` and `eval_us`
for execution.

The experimental adapter has limited language coverage and stays outside
production browser builds. A new capture with different entry counts, script
types, or unsupported module features can fail during capture or execution.
Check the manifest and the workload before comparing results.

## Emit Boa bytecode directly from the Oxc AST

Build the [direct compiler](direct/mod.rs) separately from the adapter to
measure the cost of bypassing tree conversion and retaining syntax trees for
uncompiled functions. Reuse the `paired-01` scripts and source snapshot.
Run the preparation command only when creating `target/js-front-v1/direct`.

```powershell
$bench = 'scripts/js-frontend'
$lab = 'target/js-front-v1'
$direct = "$lab/direct"
python -B "$bench/diagnostics/prepare_direct.py"
$config = @('--release', '--manifest-path', "$direct/Cargo.toml", '--target-dir', "$bench/target")
cargo build @config
if ($LASTEXITCODE -ne 0) { throw 'Direct compiler timing build failed' }
Copy-Item "$bench/target/release/js-front.exe" "$direct/direct-time.exe"
cargo test @config --locked --test direct_tests -- --test-threads=1
if ($LASTEXITCODE -ne 0) { throw 'Direct compiler checks failed' }
cargo build @config --locked --features memory
if ($LASTEXITCODE -ne 0) { throw 'Direct compiler memory profiling build failed' }
Copy-Item "$bench/target/release/js-front.exe" "$direct/direct-memory.exe"
python -B "$bench/diagnostics/compare_direct.py" direct-01 --rounds 12 --memory 3
python -B "$bench/diagnostics/compare_direct.py" direct-02 --rounds 12 --memory 0 --modes direct-lazy lazy-lazy
python -B "$bench/diagnostics/direct_summary.py" direct-01 direct-02
python -B "$bench/diagnostics/framework_checks.py"
```

With both binaries available, set `$bench` at the repository root and run
the last four commands. For new samples, change both labels in the sampling
and summary commands. To review existing records, run only the summary.
Framework behavior checks run separately from startup timing. Unsupported
syntax stops the sample. This experimental entry point runs only on the
known offline inputs and stays outside the production browser.

| Mode | Parsing and compilation |
|---|---|
| `lazy-lazy` | Boa preparses function bodies and emits bytecode on first call. |
| `direct-lazy` | Oxc parses and analyzes the whole program. The compiler uses node IDs to emit function bytecode on demand. |
| `direct-eager` | Oxc parses and analyzes the whole program. The compiler emits all bytecode immediately. |
| `full-eager` | Boa parses and compiles the whole program immediately. |

The direct compiler scans Oxc semantic data once to determine scopes and
captures. It uses the existing `ByteCompiler` registers, constant pool,
jumps, feedback slots, and emission interfaces. Uncompiled functions share
an Oxc program and can keep its arena alive.

Top-level emission happens inside the direct compiler. Compare `us` across
modes. For frameworks, consider parsing and compilation together. For GitHub,
consider module loading and linking together. Synchronous `eval_us` includes
compilation triggered during evaluation. Process startup, file reads,
environment setup, and version checks fall outside the timed interval.

- `direct_count` counts inputs compiled directly. `old_parser` tracks calls
  to Boa's full script, module, and deferred body parsers. `lazy_bodies`
  counts Boa preparsing only and should be zero for direct compilation here.
- `oxc_us` includes semantic checks. `setup_us` covers source coordinates and
  scope metadata. `root_emit_us` measures initial compilation.
- `deferred` counts deferred functions and `materialized` counts actual
  compilations. `lazy_emit_us` sums deferred compilation calls, which can
  nest. Do not add it to the total.

## Preparse function bodies and release module trees

Measure how much memory preparsing saves and how much time it adds on first
call. Reuse the `paired-01` inputs and source snapshot with the locked Oxc
version in the local Cargo cache. Run the [preparation script](diagnostics/prepare_preparse.py)
only when creating the isolated project.

```powershell
$bench = 'scripts/js-frontend'
$work = 'target/js-front-v1/preparse'
python -B "$bench/diagnostics/prepare_preparse.py"
if ($LASTEXITCODE -ne 0) { throw 'Preparser setup failed' }
$config = @('--offline', '--release', '--manifest-path', "$work/Cargo.toml", '--target-dir', "$bench/target")
cargo build @config --tests
if ($LASTEXITCODE -ne 0) { throw 'Test build failed' }
cargo test @config --locked --tests --no-fail-fast -- --test-threads=1
if ($LASTEXITCODE -ne 0) { throw 'Preparser checks failed' }
cargo build @config --locked
if ($LASTEXITCODE -ne 0) { throw 'Timing build failed' }
Copy-Item "$bench/target/release/js-front.exe" "$work/preparse-time.exe"
cargo build @config --locked --features memory
if ($LASTEXITCODE -ne 0) { throw 'Memory profiling build failed' }
Copy-Item "$bench/target/release/js-front.exe" "$work/preparse-memory.exe"
python -B "$bench/diagnostics/framework_checks.py" --preparse
python -B -m unittest discover -s "$bench/tests"
```

`direct-preparse` invokes the snapshot's preparser before Oxc enters a
function body. It builds no AST for skipped bodies and supplies only a
summary of external references for scope analysis. Closures retain the
source, coordinate index, and compiler environment. On first call the
compiler reconstructs the function from its source range, emits bytecode,
and releases the local tree. Oxc parses and compiles other functions
immediately. Their nested functions can still be deferred.

- `preparse_bodies` and `preparse_bytes` count skipped bodies and their
  contents, including nested bodies skipped during reparsing. Byte ranges
  at different nesting levels may overlap.
- `reparse_count`, `reparse_bytes`, and `reparse_us` measure reparses, source
  bytes including function headers, and time spent reparsing and analyzing
  semantics. The phase that triggers this work already includes its cost.
- `live_units` counts compilation units retaining Oxc trees and semantic
  tables after first execution, before context teardown. `old_parser` tracks
  only Boa's full script, module, and function body parsing paths. The
  preparser reuses Boa's lexer and validation without building an AST.

With both binaries available, collect 24 timing pairs and 6 memory pairs per
group. Use new batch names and a new output path for each rerun. To review
existing data, run only the summary without `--out` and its path.

```powershell
python -B "$bench/diagnostics/compare_preparse.py" preparse-01 --rounds 12 --memory 3
python -B "$bench/diagnostics/compare_preparse.py" preparse-02 --rounds 12 --memory 3 --modes direct-preparse direct-lazy lazy-lazy
python -B "$bench/diagnostics/preparse_summary.py" preparse-01 preparse-02 --out "$work/paired.json"
```

## Defer compilation by source range after a full parse

Compare the cost of keeping an entire compilation unit with the cost of
reconstructing a function on first call. Reuse the `paired-01` snapshot and
inputs. Prepare a new directory once. Skip to sampling if both binaries exist.

```powershell
$bench = 'scripts/js-frontend'
$work = 'target/js-front-v1/ranges'
python -B "$bench/diagnostics/prepare_ranges.py"
if ($LASTEXITCODE -ne 0) { throw 'Source range setup failed' }
$config = @('--offline', '--release', '--manifest-path', "$work/Cargo.toml", '--target-dir', "$bench/target")
cargo build @config --tests
if ($LASTEXITCODE -ne 0) { throw 'Source range build failed' }
cargo test @config --locked --tests --no-fail-fast -- --test-threads=1
if ($LASTEXITCODE -ne 0) { throw 'Source range checks failed' }
cargo build @config --locked
if ($LASTEXITCODE -ne 0) { throw 'Timing build failed' }
Copy-Item "$bench/target/release/js-front.exe" "$work/ranges-time.exe"
cargo build @config --locked --features memory
if ($LASTEXITCODE -ne 0) { throw 'Memory profiling build failed' }
Copy-Item "$bench/target/release/js-front.exe" "$work/ranges-memory.exe"
python -B "$bench/diagnostics/framework_checks.py" --ranges
python -B -m unittest discover -s "$bench/tests"
```

| Mode | Initial parse | What uncompiled functions retain |
|---|---|---|
| `lazy-lazy` | Boa | Boa body summaries or nodes |
| `direct-lazy` | Full Oxc parse | Whole Oxc compilation unit and node ID |
| `direct-preparse` | AST-free prescan and Oxc | Source ranges for skipped bodies. Other functions compile immediately. |
| `direct-ranges` | AST-free prescan and Oxc | Source ranges for both skipped and fully parsed functions |
| `direct-slices` | Full Oxc parse | Source ranges for all deferred functions, with no prescan |

Both range modes reconstruct functions on first call. When the AST directly
identifies an immediately invoked, fully parsed function expression, the
compiler emits it in place. Class definitions and static initializers keep
their evaluation order.

`range_deferred` and `range_compiles` count only functions stored by range
after a full parse and their later compilations. `reparse_count` also includes
functions skipped by the prescan. Total time already includes compilation on
first call.

```powershell
python -B "$bench/diagnostics/compare_ranges.py" ranges-02 --rounds 10 --memory 5
python -B "$bench/diagnostics/compare_ranges.py" ranges-03 --rounds 10 --memory 0 --reverse
python -B "$bench/diagnostics/range_summary.py" ranges-02 ranges-03 --out "$work/paired.json"
```

The second batch reverses the rotation. Each mode and input gets 20 timing
samples and 5 memory samples. To review existing records, run the last command
without `--out` and its path. Use new labels and output paths when resampling.
Look up `vs` by candidate, control, then metric. Each difference subtracts the
control from the candidate in the same batch and round.

## Skip nested function bodies during reparsing

Keep the five modes above and add two paired candidates to measure the cost
of scanning nested bodies more than once. `direct-index` adds a shared index
of function boundaries and captures to `direct-ranges`. `direct-index-full`
builds the index during the full parse used by `direct-slices`, without Boa
prescanning. Both use Oxc to emit bytecode for Verve's Boa backend and
reconstruct functions on demand.

Use the `paired-01` snapshot and inputs. Prepare the project once from the
repository root. Build tests separately before running them with a 59-second
timeout. Keep separate timing and allocation-tracking binaries.

```powershell
$bench = 'scripts/js-frontend'
$work = 'target/js-front-v1/index'
python -B "$bench/diagnostics/prepare_index.py"
if ($LASTEXITCODE -ne 0) { throw 'Indexing setup failed' }
$config = @('--offline', '--release', '--manifest-path', "$work/Cargo.toml", '--target-dir', "$bench/target", '-j', '5')
cargo build @config --tests
if ($LASTEXITCODE -ne 0) { throw 'Test build failed' }
python -B -c "import sys,subprocess;sys.exit(subprocess.call(sys.argv[1:],timeout=59))" cargo test @config --locked --tests --no-fail-fast -- --test-threads=1
if ($LASTEXITCODE -ne 0) { throw 'Indexing checks failed' }
cargo build @config --locked
if ($LASTEXITCODE -ne 0) { throw 'Timing build failed' }
Copy-Item "$bench/target/release/js-front.exe" "$work/index-time.exe"
cargo build @config --locked --features memory
if ($LASTEXITCODE -ne 0) { throw 'Memory profiling build failed' }
Copy-Item "$bench/target/release/js-front.exe" "$work/index-memory.exe"
python -B "$bench/diagnostics/framework_checks.py" --index
python -B -c "import sys,subprocess;sys.exit(subprocess.call([sys.executable,'-B','-m','unittest','discover','-s','scripts/js-frontend/tests'],timeout=59))"
```

With both binaries available, rotate the modes in each batch and reverse
the starting order for the second batch. Use new labels and output filenames
for each rerun.

```powershell
python -B "$bench/diagnostics/compare_index.py" index-03 --rounds 14 --memory 7
if ($LASTEXITCODE -ne 0) { throw 'Initial sampling failed' }
python -B "$bench/diagnostics/compare_index.py" index-04 --rounds 14 --memory 0 --reverse
if ($LASTEXITCODE -ne 0) { throw 'Reverse-order sampling failed' }
python -B "$bench/diagnostics/index_summary.py" index-03 index-04 --out "$work/final.json"
```

- `index_bodies` counts indexed body boundaries. `index_bytes` estimates
  table storage including sparse tables and reference counts. The separate
  memory run captures pointers on deferred entries, temporary containers,
  and allocator overhead.
- `reparse_bytes` sums requested source ranges, which can overlap.
  `skip_bodies` and `skip_bytes` count jumps the parser actually took and
  bytes skipped, excluding tokens already read and block braces. Total time
  includes function wrappers, fragment copying, scope work, and bytecode
  generation.
- Both index modes require `live_units` and `old_parser` to be zero. The
  latter counts full Boa parses. The initial body scanner has its own
  counter. To review existing records, run the summary without `--out` and
  its path.

## Measure on-demand fragment parsing in the browser's default compiler

The browser's `js` feature enables `verve/oxc-direct`. The production code
lives in the [Boa bytecode compiler](../../crates/boa/core/core/src/bytecompiler/direct/mod.rs)
and the [vendored Oxc parser](../../crates/boa/vendor/oxc_parser/VERVE.md).
The browser builds independently of this benchmark. See
[oxc_web.rs](../../crates/verve/tests/oxc_web.rs) for web integration tests.

`direct-fast` borrows shared UTF-8 source and rebuilds local semantic data
for each fragment using function boundaries and scope information from the
same source. Measure the cost of borrowing, parsing, and analyzing fragments
against four controls on the same backend snapshot. The controls use Boa,
retain the Oxc AST, store only source ranges, or build an index during the
full parse.

The preparation script copies production compiler code into an isolated
project, adds counters and timers, and gives the methods distinct names.
All paths use the updated source container. Verify frozen inputs before
sampling and check the source, binaries, and records afterward.

Prepare the project once with `paired-01` and the initial snapshot available.
If `fast` and both binaries exist, skip to sampling or summarizing. Choose
fresh labels and output files for new runs.

```powershell
$bench = 'scripts/js-frontend'
$work = 'target/js-front-v1/fast'
python -B "$bench/diagnostics/prepare_fast.py"
if ($LASTEXITCODE -ne 0) { throw 'Fragment parsing setup failed' }
$config = @('--offline', '--release', '--manifest-path', "$work/Cargo.toml", '--target-dir', "$bench/target", '-j', '5')
cargo build @config --tests
if ($LASTEXITCODE -ne 0) { throw 'Test build failed' }
python -B -c "import sys,subprocess;sys.exit(subprocess.call(sys.argv[1:],timeout=59))" cargo test @config --locked --tests --no-fail-fast -- --test-threads=1
if ($LASTEXITCODE -ne 0) { throw 'Fragment parsing tests failed' }
cargo build @config --locked
if ($LASTEXITCODE -ne 0) { throw 'Timing build failed' }
Copy-Item "$bench/target/release/js-front.exe" "$work/fast-time.exe"
cargo build @config --locked --features memory
if ($LASTEXITCODE -ne 0) { throw 'Memory profiling build failed' }
Copy-Item "$bench/target/release/js-front.exe" "$work/fast-memory.exe"
python -B "$bench/diagnostics/framework_checks.py" --fast
python -B -c "import sys,subprocess;sys.exit(subprocess.call([sys.executable,'-B','-m','unittest','discover','-s','scripts/js-frontend/tests'],timeout=59))"
```

Run the paired batches in opposite orders.

```powershell
python -B "$bench/diagnostics/compare_fast.py" fast-01 --rounds 10 --memory 5
if ($LASTEXITCODE -ne 0) { throw 'Initial sampling failed' }
python -B "$bench/diagnostics/compare_fast.py" fast-02 --rounds 10 --memory 0 --reverse
if ($LASTEXITCODE -ne 0) { throw 'Reverse-order sampling failed' }
python -B "$bench/diagnostics/fast_summary.py" fast-01 fast-02 --out "$work/paired.json"
```

- `borrowed_bytes` counts requested bytes borrowed from the UTF-8 buffer,
  including ranges later skipped by the index. It must equal `reparse_bytes`
  for all three fixed inputs. Decompressing cold source or working from
  UTF-16 alone may still require temporary allocations.
- `fragment_parse_us`, `fragment_semantic_us`, and `fragment_setup_us` cover
  parsing, semantic analysis, and preparation for emission. `reparse_us`
  also covers source access, legacy wrappers, and root lookup. Startup time
  includes all these costs. Timing and memory use separate processes.
- Run `fast_summary.py fast-01 fast-02` to recompute results from raw
  records. Pairs must match by batch, round, input, and measurement type.
  The summary rejects duplicate batches, incorrect ordering, and mismatched
  fingerprints.

## Reuse semantic information from the first parse

Measure whether storing binding summaries reduces repeated analysis enough
to justify the extra setup time and memory. Keep `paired-01` and the initial
snapshot. The [preparation script](diagnostics/prepare_reuse.py) uses the
production compiler with the frozen backend and instruments only the isolated
copy. Skip to sampling or summarizing if `reuse` and its binaries exist.

`direct-fast` and `direct-reuse` share a binary. The former disables summary
creation and reuse. The latter builds and uses summaries. Both retain shared
source and the index for skipping nested bodies. The controls are `lazy-lazy`
and `direct-lazy`, which retains the Oxc AST.

```powershell
$bench = 'scripts/js-frontend'
$work = 'target/js-front-v1/reuse'
python -B "$bench/diagnostics/prepare_reuse.py"
if ($LASTEXITCODE -ne 0) { throw 'Semantic reuse setup failed' }
$config = @('--offline', '--release', '--manifest-path', "$work/Cargo.toml", '--target-dir', "$bench/target", '-j', '6')
cargo build @config
if ($LASTEXITCODE -ne 0) { throw 'Timing build failed' }
Copy-Item "$bench/target/release/js-front.exe" "$work/reuse-time.exe"
cargo build @config --locked --features memory
if ($LASTEXITCODE -ne 0) { throw 'Memory profiling build failed' }
Copy-Item "$bench/target/release/js-front.exe" "$work/reuse-memory.exe"
cargo build @config --locked --tests
if ($LASTEXITCODE -ne 0) { throw 'Test build failed' }
python -B -c "import sys,subprocess;sys.exit(subprocess.call(sys.argv[1:],timeout=59))" cargo test @config --locked --tests --no-fail-fast -- --test-threads=1
if ($LASTEXITCODE -ne 0) { throw 'Targeted tests failed' }
python -B "$bench/diagnostics/framework_checks.py" --reuse
python -B "$bench/diagnostics/reuse_matrix.py"
python -B -c "import sys,subprocess;sys.exit(subprocess.call([sys.executable,'-B','-m','unittest','discover','-s','scripts/js-frontend/tests'],timeout=59))"
```

Collect 24 timing samples and 8 independent memory samples for each mode
and input. Use new labels and output paths for each rerun. To review existing
data, run only the last command without `--out` and its path.

```powershell
python -B "$bench/diagnostics/compare_reuse.py" reuse-01 --rounds 12 --memory 8
if ($LASTEXITCODE -ne 0) { throw 'Initial sampling failed' }
python -B "$bench/diagnostics/compare_reuse.py" reuse-02 --rounds 12 --memory 0 --reverse
if ($LASTEXITCODE -ne 0) { throw 'Reverse-order sampling failed' }
python -B "$bench/diagnostics/reuse_summary.py" reuse-01 reuse-02 --out "$work/paired.json"
```

- `reuse_count` counts only fragments that bypass the local `SemanticBuilder`.
  `reuse_pct` reports the median of the per-run `reuse_count/reparse_count`
  ratios. Each fragment has equal weight regardless of size.
- `reuse_bytes` sums function entries and binding arrays, excluding container
  and allocator overhead. `semantic_rebuilds` counts fragments that still
  need local analysis. Startup includes all deferred compilation work.
- `fragment_semantic_us` includes root extraction, summary lookup, and local
  analysis on misses. `setup_us` includes the initial summary construction.
  The summary checks raw record fingerprints, ordering, and duplicate
  batches. Keep trial runs under separate labels and exclude them from the
  final summary.

## Measure initial analysis, indexing, and top-level emission

Check whether recognizing immediate calls reduces total startup time or
moves compilation into an earlier phase. Keep the timing boundaries from
the semantic reuse experiment. `direct-start` uses the `direct-reuse`
interface in the new binary. The `direct-reuse` control runs in the original
binary. Boa and the retained-AST control run in the new binary. Both builds
use the same backend snapshot and dependency lockfile.

Keep the original `reuse` project, both binaries, and
`runs/reuse-01/inputs.json`. The driver verifies fingerprints before and
after sampling. Rebuilding from current sources cannot reproduce a missing
historical control.

Use an unused `start` path for the initial setup. Skip the build if the
binaries exist. Use fresh labels and output paths for reruns.

```powershell
$bench = 'scripts/js-frontend'
$work = 'target/js-front-v1/start'
python -B "$bench/diagnostics/prepare_start.py"
if ($LASTEXITCODE -ne 0) { throw 'Startup comparison setup failed' }
$config = @('--offline', '--release', '--manifest-path', "$work/Cargo.toml", '--target-dir', "$bench/target", '-j', '9')
cargo build @config
if ($LASTEXITCODE -ne 0) { throw 'Timing build failed' }
Copy-Item "$bench/target/release/js-front.exe" "$work/start-time.exe"
cargo build @config --locked --features memory
if ($LASTEXITCODE -ne 0) { throw 'Memory profiling build failed' }
Copy-Item "$bench/target/release/js-front.exe" "$work/start-memory.exe"
cargo build @config --locked --tests
if ($LASTEXITCODE -ne 0) { throw 'Test build failed' }
python -B -c "import sys,subprocess;sys.exit(subprocess.call(sys.argv[1:],timeout=59))" cargo test @config --locked --tests --no-fail-fast -- --test-threads=1
if ($LASTEXITCODE -ne 0) { throw 'Targeted tests failed' }
python -B "$bench/diagnostics/framework_checks.py" --start
python -B "$bench/diagnostics/reuse_matrix.py" --start
```

Collect 24 timing samples and 8 independent memory samples for each of the
four modes. Report the additional 96 interleaved timing rounds for the small
framework inputs separately. To review existing records, run both summary
commands with `--start`, omitting `--out` and its path.

```powershell
python -B scripts/js-frontend/diagnostics/compare_start.py start-01 --rounds 12 --memory 8
if ($LASTEXITCODE -ne 0) { throw 'Sampling or aggregation failed' }
python -B scripts/js-frontend/diagnostics/compare_start.py start-02 --rounds 12 --memory 0 --reverse
if ($LASTEXITCODE -ne 0) { throw 'Sampling or aggregation failed' }
python -B scripts/js-frontend/diagnostics/reuse_summary.py --start start-01 start-02 --out target/js-front-v1/start/paired.json
if ($LASTEXITCODE -ne 0) { throw 'Sampling or aggregation failed' }
python -B scripts/js-frontend/diagnostics/compare_start.py start-small-01 --cases react vue --rounds 48 --memory 0
if ($LASTEXITCODE -ne 0) { throw 'Sampling or aggregation failed' }
python -B scripts/js-frontend/diagnostics/compare_start.py start-small-02 --cases react vue --rounds 48 --memory 0 --reverse
if ($LASTEXITCODE -ne 0) { throw 'Sampling or aggregation failed' }
python -B scripts/js-frontend/diagnostics/reuse_summary.py --start start-small-01 start-small-02 --out target/js-front-v1/start/small-paired.json
```

`oxc_ms` covers the initial parse and Oxc semantic checks. `setup_ms` includes
validation, scope information, indexes, semantic summaries, and source
coordinates. `root_emit_ms` includes immediately compiled functions. Startup
time includes all three phases. Check `reparse_count`, `evaluate_ms`, and
`total_ms` together to identify work moved earlier by immediate calls.

## Measure first execution, scope creation, and peak allocation

Check how much time passes between compilation and first evaluation and
how much memory the GitHub module graph requires at peak. Compare four modes.
`direct-start` uses the original `start-01` binaries and `direct-entry` uses
the new binaries. Each invokes its own `direct-reuse` interface. Boa and the
retained-AST control use the new binaries.

Keep the backend snapshot, inputs, and dependency lockfile fixed. Add only
the source information interfaces required by the direct compiler and stubs.
Preserve `target/js-front-v1/start` and `runs/start-01/inputs.json`. The
original binaries are required to reproduce the control.

Build once when creating `entry`. Skip this step if the matching binaries
already exist. Use new batch names and output paths for reruns.

```powershell
$bench = 'scripts/js-frontend'
$work = 'target/js-front-v1/entry'
python -B "$bench/diagnostics/prepare_start.py" --entry
if ($LASTEXITCODE -ne 0) { throw 'First execution comparison setup failed' }
$config = @('--offline', '--release', '--manifest-path', "$work/Cargo.toml", '--target-dir', "$bench/target", '-j', '9')
cargo build @config
if ($LASTEXITCODE -ne 0) { throw 'Timing build failed' }
Copy-Item "$bench/target/release/js-front.exe" "$work/entry-time.exe"
cargo build @config --locked --features memory
if ($LASTEXITCODE -ne 0) { throw 'Memory profiling build failed' }
Copy-Item "$bench/target/release/js-front.exe" "$work/entry-memory.exe"
cargo build @config --locked --tests
if ($LASTEXITCODE -ne 0) { throw 'Test build failed' }
python -B -c "import sys,subprocess;sys.exit(subprocess.call(sys.argv[1:],timeout=59))" cargo test @config --locked --tests --no-fail-fast -- --test-threads=1
if ($LASTEXITCODE -ne 0) { throw 'Targeted tests failed' }
python -B "$bench/diagnostics/framework_checks.py" --entry
if ($LASTEXITCODE -ne 0) { throw 'Framework checks failed' }
python -B "$bench/diagnostics/reuse_matrix.py" --entry
if ($LASTEXITCODE -ne 0) { throw 'Scope and evaluation checks failed' }
```

Rotate the execution order across two main batches and check the frameworks
separately. Each process runs one mode. To review existing records, run both
`reuse_summary.py --entry` commands without `--out` and their output paths.

`total_ms` combines preparation and first evaluation, including immediate
and deferred bytecode generation. `peak_ws_mib` measures the process's peak
working set. For Rust allocations, `peak_mib` measures the largest increase
during tracking and `live_mib` the net increase at the end.

```powershell
python -B scripts/js-frontend/diagnostics/compare_entry.py entry-01 --rounds 12 --memory 8
if ($LASTEXITCODE -ne 0) { throw 'Sampling or aggregation failed' }
python -B scripts/js-frontend/diagnostics/compare_entry.py entry-02 --rounds 12 --memory 0 --reverse
if ($LASTEXITCODE -ne 0) { throw 'Sampling or aggregation failed' }
python -B scripts/js-frontend/diagnostics/reuse_summary.py --entry entry-01 entry-02 --out target/js-front-v1/entry/paired.json
if ($LASTEXITCODE -ne 0) { throw 'Sampling or aggregation failed' }
python -B scripts/js-frontend/diagnostics/compare_entry.py entry-small-01 --cases react vue --rounds 48 --memory 0
if ($LASTEXITCODE -ne 0) { throw 'Sampling or aggregation failed' }
python -B scripts/js-frontend/diagnostics/compare_entry.py entry-small-02 --cases react vue --rounds 48 --memory 0 --reverse
if ($LASTEXITCODE -ne 0) { throw 'Sampling or aggregation failed' }
python -B scripts/js-frontend/diagnostics/reuse_summary.py --entry entry-small-01 entry-small-02 --out target/js-front-v1/entry/small-paired.json
if ($LASTEXITCODE -ne 0) { throw 'Aggregation failed' }
```
