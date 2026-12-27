# Measuring page startup in Verve

[简体中文实测报告](browser-performance.zh-CN.md)

Use a release build. The headless check runs a page through Verve's network
service, JavaScript engine, layout and display list generation. It drives the
host frame clock so pages can animate and run frame callbacks. The default
viewport is 1280 × 800 CSS pixels at scale 1.

## Repeat a measurement

Run this PowerShell example from the project root. It opens no browser window.
The second pass uses the same process and in-memory profile. The screenshot
shows the final pass only.

```powershell
$build = @(
    '--release', '--locked', '--features', 'jit', '-p', 'verve-browser',
    '--bin', 'verve-browser', '--bin', 'verve-console', '--target-dir', 'target',
    '--config', 'profile.release.package.verve-dom.opt-level=3',
    '--config', 'profile.release.package.verve-layout.opt-level=3',
    '--config', 'profile.release.package.verve-webview.opt-level=3'
)
cargo build @build
if ($LASTEXITCODE -ne 0) { throw "Release build failed" }
$program = (Get-Item target/release/verve-browser.exe).FullName
$arguments = @(
    '--check', 'https://github.com/', '--timings', '--web-fonts',
    '--repeat-once', '--timeout', '45', '--settle-ms', '6500',
    '--screenshot', 'target/home.png'
)
$process = Start-Process -FilePath $program -ArgumentList $arguments -PassThru -Wait -WindowStyle Hidden -RedirectStandardOutput target/home.log -RedirectStandardError target/home-times.log
$process.ExitCode
Get-Content target/home-times.log
```

- The three package overrides favor speed in the DOM, layout and web view
  crates. They only affect this build. Omit them to reproduce the original
  JIT release profile. Keep the build identical across comparison runs.
- `--timings` uses an isolated, in-memory session without the normal workspace,
  profile extensions or disk web caches. Each new process starts a new session.
  Operating system DNS and font caches can still be warm.
- `--web-fonts` uses the platform text system and allows remote page fonts.
  The default lightweight check uses a headless measurer.
- `--viewport 643x800` selects a specific CSS viewport for testing responsive
  pages. The maximum area is 16,777,216 pixels with at most 8192 per side.
- `--reduce-motion` sets the CSS and JavaScript media preference before any
  page code runs. Compare with the default to test a site's own low-motion
  path. It does not disable JavaScript or force hidden content to appear.
- `--layout-trace target/layout.json` writes Chrome Trace Event JSON.
  Choose a new path for each run, separate from the screenshot. Inspect
  the `browser` timing markers alongside `renderer.update`, `settle`,
  `place` and `repaint` events. Inspect `compute_page`, `size_atoms`,
  `settle_inline` and `read_boxes` within `settle` to check which work
  repeats on a small update. These can nest, so adding their durations
  double counts some work. Tracing adds overhead. Repeat without tracing
  when comparing elapsed times.
- `--settle-ms` controls the observation interval after the loading indicator
  clears. It defaults to 350 ms. Use a longer interval for delayed content.
  `--timeout` is the per-pass observation limit in seconds, including settling.
- Use an anonymous test URL. The resource summary omits URLs, while stdout
  includes the navigation URL and title. Screenshots contain visible content.

## Reading the output

| Field | What it measures |
| --- | --- |
| `commit_ms` | First navigation commit notification observed by the host |
| `first_list_ms` | First nonempty display list |
| `first_text_list_ms` | First list containing nontransparent text intersecting the viewport |
| `first_large_text_start_ms` | First such list with text at least 32 CSS px and positive effective alpha |
| `first_large_text_list_ms` | First such list with text at least 32 CSS px and effective alpha of at least 0.5 |
| `first_large_text_opaque_ms` | First such list with text at least 32 CSS px and effective alpha of at least 0.95 |
| `load_ms` | When the tab finished loading, before the settling interval |
| `elapsed_ms` | Observation time including settling, before diagnostics and screenshot encoding |
| `screenshot_and_png_ms` | Offscreen rasterization, PNG encoding and file write |

A dash means the milestone was never observed. Large text is a useful
approximation for some landing pages. A different heading, a covered element
or a heading made of images can make it misleading. Inspect the actual image.
These timings end before the GPU presents the window. They do not measure
FCP, LCP or physical input latency.

For a Windows foreground comparison, keep the GPUI window visible and
unminimized. A window launched with `-WindowStyle Hidden` can receive a
document and process timers while its animation frames stay suspended.
The document may still report `visibilityState` as `visible`. The headless
`--check` path drives its own frame clock and does not have this constraint.

The resource groups summarize the page's Resource Timing entries. Times are
relative to the page's clock. They include dispatch and delivery on the page
thread. The buffer can truncate entries and a page can modify its APIs.
`head_css` is the subset of CSS URLs still linked in the head at sampling time.
It can include nonblocking styles. `paint_gate` reports whether the initial
hold for streaming or blocking sheets ended normally or hit its time budget.

Trace accounts give exclusive page-thread times. `style_full` and
`style_incremental` break down work within style processing. Compare visited
nodes with dirty nodes to detect broad invalidation. The animation column
covers animations updated during restyling. Separate frame callbacks and
layout work also appear in their own accounts. The trace extends through
diagnostic calls after observation. Network work can overlap all these steps.
Avoid adding the resource durations to the CPU totals.

`[startup]` lines show cumulative times on the page thread approximately
every 500 ms during the first 30 seconds. Only completed spans are counted.
A long task can delay a sample or appear in a later one. `callbacks_ms`
groups script execution, microtasks, timers, event handlers and animation
frame callbacks. `host_ms` covers other work within page turns. `idle_ms`
includes waits for input and timers as well as network resources.

## Isolating a regression

1. Compare fresh processes and repeated navigations separately, keeping the
   URL, content, fonts and viewport fixed.
2. For a controlled test, serve a local page with third-party scripts, images,
   form targets and remote fonts removed. Compare bare markup, markup with
   the original stylesheet order, and a small local script changing one class.
3. Test both correctness and the number of nodes revisited. The regression
   in `css::reach::tests` combines a subject-only `:root:has(.x)` with an
   unrelated `:hover + .item .label` selector. A mutation on a leaf should
   preserve the same styles as a full cascade while skipping unaffected trees.
4. Check CSS link coalescing, independent CSSOM changes, dynamic imports,
   placeholder focus transitions and the delayed-heading measurement.

```powershell
cargo test --locked -p verve-dom --lib css::reach::tests
cargo test --locked -p verve-dom --lib nested_position_tests
cargo test --locked -p verve-dom --lib duplicate_links
cargo test --locked -p verve-dom --test loading coalesced_styles
cargo test --locked -p verve-dom --test loading dynamic_import
cargo test --locked -p verve-dom --test css reduced_motion_matches
cargo test --locked -p verve-layout --test flow placeholder_alpha
cargo test --locked -p verve-browser --lib motion_preference
cargo test --locked -p verve-browser --bin verve-browser delayed_heading
cargo test --locked -p verve-browser --test check
```

## Reading a GitHub startup sample

These are observations from one Windows machine with the original JIT
release profile, the default motion preference and no signed-in account. They are
examples of how to distinguish the phases. Network conditions, page
variants and operating system caches vary.

| Page and pass | Commit | First text | Load | Large text at 50% |
| --- | ---: | ---: | ---: | ---: |
| [Public homepage](https://github.com/), fresh process | 1.04 s | 2.60 s | 5.33 s | 9.51 s |
| Homepage, same process | 0.27 s | 0.81 s | 2.06 s | 5.80 s |
| [Example repository](https://github.com/octocat/Hello-World), fresh process | 1.36 s | 2.90 s | 4.50 s | — |
| Repository, same process | 0.30 s | 0.51 s | 1.33 s | — |

Both pages used the default viewport. On the repository page the file
listing and README were present in the image even though no text passed
the large-text threshold. On the homepage the navigation appeared while
the heading container was still transparent. In a separate foreground
window at 1016 × 772 the document reported complete at about 5.5 s, the
heading was split into spans by 7.8 s, and its ancestor became visible by
9.4 s. These are observations at poll time, with at least 255 ms between
polls.

On the repeated homepage visit, the page thread accumulated about 8 ms of
idle time between the 2.13 s and 6.03 s samples. Script callbacks, style
and layout all contributed to that interval. The same thread was mostly
idle during the first two seconds of a fresh process. The cold visit hit
the initial 1.5 s stylesheet hold limit.

To isolate the cost of selector invalidation, a separate loopback replay
kept the HTML and stylesheet order and omitted site scripts, forms' targets,
images and downloaded fonts. Toggling one unrelated class and reading the
email input's computed style 12 times originally spent 1557 ms in forced
style spans. Restricting `:has()` propagation brought this to 84 ms. Checking
single-token dependencies brought it to 2.4 ms. The loopback server also
observed 21 CSS requests across two visits, down from 28 for the same 21
URLs. These numbers describe specific operations on a controlled fixture.
Whole-page performance should be measured separately.

## Check resizing independently of the host window

Run the example with the built-in 600-card page or pass a local HTML fragment
with inline styles. The example uses a headless text measurer and assigns the
fragment to the body. It does not navigate, fetch linked resources or run
the site's scripts. Use identical builds and input on both sides of a comparison.

```powershell
$resize = @(
    'run', '--release', '--locked', '-p', 'verve-layout', '--example', 'viewport_bench',
    '--config', 'profile.release.package.verve-dom.opt-level=3',
    '--config', 'profile.release.package.verve-layout.opt-level=3'
)
cargo @resize
cargo @resize -- --verify
cargo @resize -- target/fragment.html --verify --trace target/resize-check.json
```

The first two steps of each sequence warm the engine. The following 32
steps report median and 95th percentile milliseconds per phase. The event
phase changes the environment and fires resize. Style includes collecting
the document update. Layout computes geometry, then list generates the
display list. The total is measured for each individual step. The full
counter counts whole-document style refreshes. The last sequence alternates
740 and 975 CSS pixels on every step to stress media breakpoints.

Use a new trace path on each run. Verification runs separately and checks
styles against a fresh cascade and display items, scrolls and the root
against a new layout engine at seven sizes, including both directions across
670 CSS pixels of height. The visited count includes every node checked,
even when the computed value stayed the same. It exercises the DOM and layout
crates directly. Verification also prints matching, variable substitution,
other cascade timings and candidate counts to stderr. These diagnostics are
in microseconds and can overlap. An actual window also has page callbacks, measured container
feedback, text shaping, GPU work and desktop composition.

```powershell
cargo test --locked -p verve-dom --test css viewport_restyle_
cargo test --locked -p verve-dom --lib viewport_restyle_media_
cargo test --locked -p verve-dom --test dom viewport_resize_measured
cargo test --locked -p verve-layout --lib viewport_resize
cargo test --locked -p verve-layout --test css_features flex_main_minimum
cargo test --locked -p verve-layout --test incremental viewport_resize
cargo test --locked -p verve-page --test page viewport_resize
cargo test --locked -p verve-browser --lib viewport_
cargo test --locked -p verve-browser --lib split_motion
```

### Check first crossings and movement along one axis

Run `python -B scripts/browser-bench/github_home.py --extended` for the
regular anonymous GitHub homepage measurements plus a viewport sweep and
a position benchmark. The [benchmark guide](../scripts/browser-bench/README.md)
lists the commands for running the examples independently.

The sweep checks 28 steps against a fresh cascade and a newly constructed
layout engine. It includes forward and reverse changes around 768, 1012 and
1280 CSS pixels. A separate document starts at 740 pixels and jumps to 975
and back. Each row is a single step. The independent 32-step breakpoint
test gives the median and P95 for repeated crossings. `full` counts complete
style refreshes. `elements` counts entries into the element cascade, including
style-sharing hits. More nodes may receive inherited variable tables so CSSOM
reads remain current. `layout_full` and `relayout_nodes` describe geometry.

The movement benchmark changes one axis at a time in the presence of 400
unrelated siblings. It covers absolute and relative insets, individual CSS
translation, transform translation and an SVG rectangle. Its `full` counter
refers to layout. A movement can require zero layout nodes and still have
a display list cost. Each of the ten cases verifies the move and return
against a fresh layout before measuring 32 steps after two warm-up steps.

The browser integration test below moves three absolutely positioned cards in
one script turn, using both pixels and percentages. It immediately reads the
rectangles, hit targets and scroll extents. Two cards share the rightmost
edge and two share the bottom edge. The test reads the renderer trace and
checks that these 24 moves and restorations cause no reflow.

```powershell
cargo test --locked -p verve-browser --test check synchronous_geometry_reads
cargo test --locked -p verve-layout --test position_updates
cargo test --locked -p verve-layout --test svg_position_updates
cargo test --locked -p verve-layout --test translation
cargo test --locked -p verve-dom --test media_breakpoint
cargo test --locked -p verve-dom --test responsive_oracle
cargo test --locked -p verve-dom --lib named_style_query_
```

## Distinguishing CPU work from waits on Windows

PowerShell 7 can sample the headless test process approximately every
100 ms. The script observes only the process it starts. The default URL
is the local start page. Use a public URL without credentials or private
query parameters. Each new measurement requires a fresh case name.

```powershell
./scripts/measure-browser-startup.ps1 -Build release -Case first -Url https://github.com/
./scripts/measure-browser-startup.ps1 -Build release -Case reduced -Url https://github.com/ -ReduceMotion
./scripts/measure-browser-startup.ps1 -Summarize -Case first
```

The last command reads the logs in `target/workspace-startup-first`.
`End` is page time in milliseconds. `Interval` is the span between the
closest CPU samples, aligned using the smallest delay observed for the
startup log lines. `ProcessCPU` sums all threads and can exceed wall time.
`BusiestThreadCPU` shows the highest CPU increment for a single thread
present at both endpoints. The thread may differ between intervals.
`CallbackWall` counts completed spans and can exceed a sampling interval.

Compare several intervals together. Log buffering, sampling granularity
and scheduling make precise attribution to an individual callback
impossible. A long stretch with very little CPU time suggests a wait.
A high `micro` total covers draining the job queue and flushing the
code cache, including time in native calls without a separate timer.

## Native resize on Windows

Use PowerShell 7 from the repository root. Each measurement opens one
visible, in-memory Verve window on a local data URL, resizes only that
window and closes it. Keep the same monitor and DPI for both runs. Build
both binaries in each target subdirectory first. Use a new case name for
each measurement to preserve previous results.

```powershell
./scripts/measure-browser-resize.ps1 -Build release -Case sample
./scripts/measure-browser-resize.ps1 -Summarize -Case sample
```

The second command reads only the saved files under
`target/workspace-window-sample`. Each page size is requested once per
round. The probe alternates 12 and 600 flex cards over four rounds of up
to 64 steps. The elapsed time starts immediately before `SetWindowPos`.
The three columns end when the page enters its resize listener, reads back
the geometric width of a 64vw bar and enters its next animation callback.
The last column excludes GPU presentation and monitor latency. Report
requested, delivered and invalid counts alongside the median and 95th
percentile. Merged events have no measured latency.
