# Verve roadmap

The first priority is to keep people working when a page, a graphics device,
or an update fails. The next is to shorten the wait between an action and
its visible result. The scenarios below define what each change needs to
demonstrate. They include new work and checks for behavior Verve already
supports.

[Protect work in progress](#protect-work-in-progress) ·
[Make pages responsive](#make-pages-responsive) ·
[Keep pages and controls in sync](#keep-pages-and-controls-in-sync) ·
[Run desktop apps reliably](#run-desktop-apps-reliably)

## Protect work in progress

### Recover one tab without interrupting the others

If a page stops responding, the user needs a way to diagnose it before
reloading. A late message from the failed page can also interfere with the
document that replaces it. Keep recovery and diagnostics tied to the
specific document that failed.

- Open two panes and a background tab. Stop one renderer. The other pages
  must still accept input, keep their history, and retain unsaved edits.
- Copy a report from the recovery page while the renderer is unavailable.
  It must identify the failed document's last recorded state and omit
  test strings planted in the URL, title, page text, and form fields.
- Reload the failed pane and deliver a delayed exit notification from the
  old renderer. The new page must stay open and start a fresh report.

### Reduce background memory without losing a draft

Reloading a hidden tab can erase a half-written message. Freezing it keeps
the document alive but can retain more memory than necessary. Reclaim
rebuildable caches first and protect tabs with unsaved input from automatic
discard.

- Cycle between three tabs containing a draft, a scrolled article, and a
  drawing. After each freeze and resume, verify the document identity,
  text, scroll position, and canvas pixels without a reload.
- Measure the whole process tree. Idle memory should fall without a
  repeatable increase in peak memory on the first switch or in the 95th
  percentile of the time to resume.

### Keep an interrupted upgrade recoverable

A failed installation can leave a mixture of old and new files. Validate
the replacement before switching versions and keep a working installation
available until the upgrade succeeds.

- Interrupt a download, supply a damaged archive, and simulate a failed
  write during installation. In each case the previous version must open
  with its profile intact. Retrying must install one consistent version.
- Start the packaged Windows browser with and without an available GPU.
  In both cases the window must open, accept input, load a page, and close
  normally. Exercise software rendering on the affected hardware as well
  as in automated tests.

## Make pages responsive

### Show useful content sooner

A page can report that it has loaded while the reader is still waiting for
the article or the first usable control. Identify which requests, scripts,
fonts, and layout passes actually delay that content.

- Mark the first readable passage and the first interactive control on
  each test page. Capture the rendered result and exercise the control.
  A text entry in a display list alone cannot establish visibility.
- Measure first visits and repeat visits separately. Show a reproducible
  improvement in time to readable content without delaying the first
  successful interaction. Keep failed loads and missing content in the
  results.

### Keep typing and scrolling smooth on busy pages

Changing a few list rows can trigger work across the entire page. Limit
style and layout updates to affected elements, including when a script
reads their dimensions immediately after an edit.

- Update 12 rows per click in a 192-row list for 24 consecutive frames.
  Every click must reach its target once. Check text, dimensions, and node
  identity after the updates, including when a framework takes over existing
  markup.
- Measure the delay from input to the frame that reflects the change.
  Reduce the slowest interactions, tracked at the 95th percentile, and
  check scrolling separately for long gaps between displayed frames.

### Avoid moving startup delays to the first click

Compiling every function at startup wastes work. Deferring too much can
make the first menu click stall. Measure parsing, compilation, first use,
and repeated execution independently.

- Start the same application with an empty cache, a populated cache, and
  caching disabled. Reduce startup time without making the first action
  consistently slower. Track peak memory during both phases.
- Change a module and test a damaged cache entry. In each case the result
  and errors must match a fresh run of the current source. Run the same
  behavior checks with the interpreter and optimized code.

## Keep pages and controls in sync

### Keep keyboard input in the right pane

A resize or a switch to the address bar can send a keystroke to the wrong
document. Keep focus and pending text attached to the field being edited.

- Type a draft, drag a split divider, cancel the drag, then resize and
  reorder the panes at different zoom levels. Verify the draft, divider
  position, and destination of the next keystroke.
- Switch between the address bar and a search field while using an input
  method. Cancel one composition and commit another. Only the intended
  field may change. Confirming a candidate must leave the form open.
  Submitting the completed search must send exactly one request.

### Keep accounts and extension permissions separate

A sign-in may open a new window and pass through several sites before it
returns. An extension allowed on the first site should have no access to
the next one unless its permissions cover that site too.

- Complete and cancel a simulated sign-in in separate runs. Both paths
  must return control to the initiating tab. Only successful sign-in
  changes the session, and a second profile stays signed out.
- Redirect a tab from an allowed site to a site outside the extension's
  permissions. Verify that old scripts cannot read the destination or
  receive its private tab details. Navigate back and check that the
  permitted script runs once.

### Make a resized page behave like a freshly opened page

Crossing a layout breakpoint and then returning can leave stale sizes,
scroll ranges, or click targets. Exercise nested grids, flexible rows,
vertical text, and both overlay and space-consuming scrollbars together.

- At every width on the outward and return paths, compare element bounds,
  scroll limits, and hit targets with a fresh layout at that width.
- Remove and reattach animated elements both within one style update and
  across updates. Check event order, cancellation, and completion promises.
  No animation should start twice for one insertion.

### Keep video and canvas content visible when rendering changes

Switching graphics paths can expose an old video frame, a blank canvas, or
pixels outside a clip. Keep resources alive until the last frame using them
has finished, then release them promptly.

- Play long enough to reuse every video buffer. Force a texture import
  failure, resize the window, and resume playback. Verify frame order,
  clipping, and the contents of an unchanged canvas after fallback.
- Check transparent edges, overlapping layers, and nested clips with both
  foreground and background blur. Preserve the existing pixel tolerances.

## Run desktop apps reliably

### Verify a complete workflow after packaging

Opening a window proves little about saving work, communicating between
windows, or applying an update. Exercise these operations in a distributable
sample app so failures are reproducible.

- Load a native module from the packaged app. Edit a document, confirm that
  a second window sees the change, and reopen the saved file after restart.
- Install a valid local test update and try an invalid one. Verify the
  running version, saved data, and recovery path after each attempt.

## How we evaluate progress

For a correctness fix, keep a small case that reproduces the original
failure and run it alongside the affected feature tests. For a performance
change, alternate builds on the same machine with matching inputs and build
settings. Report the spread of results and investigate regressions in
individual cases even if the overall median improves. A faster run with
missing content or lost input fails the check.

The [changelog](CHANGELOG.md) records shipped changes. The
[browser](Performance-Browser.md), [CLI](Performance-CLI.md), and
[desktop runtime](Performance-Electron.md) reports document measured results.
