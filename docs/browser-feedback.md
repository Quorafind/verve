# Capture and read a Verve Browser feedback report

If a tab stalls or shows **This tab stopped unexpectedly**, **copy the report
from that tab before reloading**. Verve starts recording as soon as you open a
page, so you can reproduce the problem with the console closed. The standard
`verve-browser` build uses Rune by default as of 0.2.4.

## Copy a report from the tab

1. Keep the affected tab selected. Press **Ctrl+Shift+P** (**⇧⌘P** on macOS),
   choose **Library → Copy Feedback Report** in the sidebar, or type `>feedback`
   in the command bar and select the command.
2. Paste the clipboard contents into a text editor. The first line should read
   `Verve Browser feedback v1`. To keep watching the tab, press **F12**
   (**⌥⌘I** also works on macOS) and open **Performance** (**Perf** in narrow
   panels). **Refresh** updates the snapshot without changing the page state.
   **Copy report** copies the report.
3. Review the text before sharing it. Include what you did, what you expected,
   what happened and roughly how long you waited. For a public page, you can
   also share the URL after removing any private parameters.

The browser window builds the report from existing records without waiting for
the page to respond. If the renderer exits unexpectedly, the recovery page
keeps the original document's report. Navigating or reloading starts a new
recording. If the browser window itself closes, the shortcut cannot recover
the previous recording.

**Privacy.** Verve generates reports locally and never uploads them automatically.
They include the version, operating system, architecture, viewport and zoom,
and may include a renderer process ID, error codes and exit codes. Verve omits
URLs, titles, page content, typed input, cookies, file paths and console text.
Keep credentials and private content out of any notes you add.

## Read the report

Check `backend` before comparing results. The default window reports `rune`
and command-line checks report `check`. Launching the GUI with `--console`,
`--control` or `--control-file` selects GPUI diagnostics. Compare results from
the same mode.

Next, check `state`. For `renderer_exited`, start with the [renderer exit details](#renderer-exits).
If the page is still running, take a second snapshot a few seconds later.
Compare snapshots from the same tab and `generation`. Times are in milliseconds.
`n/a` means no observation was available.

| Symptom | Fields to check | What to look for |
| --- | --- | --- |
| The page keeps loading | `commit_ms`, `dom_content_loaded_ms`, `load_ms`, `load_error` | The first three measure time from navigation until the host observes document commit, DOM readiness and load completion, respectively. `navigation_ms` is the document's age at capture, including time spent on the page after loading. |
| The page loaded but looks frozen | `frames_received`, `first_frame_ms`, `last_frame_ago_ms` | The host counts frames as they arrive. The first frame may lack text or may still be waiting for display. A static page can go a long time without a new frame. |
| Animation or scrolling stutters | `requested_intervals`, `max_interval_ms` | Verve measures gaps between frames received while the page is visible and the previous frame requested another. The maximum is the worst gap since navigation. It cannot tell you the average frame rate. |
| Clicks, typing or wheel input feel slow | `input_to_frame` fields `samples`, `last_ms`, `max_ms`, `pending_ms` | Timing starts when the host sends input to the main document and ends when a frame acknowledges that input sequence. Consecutive inputs can merge. If `pending_ms` keeps growing, inspect the job queue and completed slow phases. |
| The renderer may be falling behind | `jobs_enqueued`, `jobs_applied`, `jobs_pending`, `jobs_in_flight` | Compare snapshots to see whether the applied sequence advances and whether queued and in-flight work keeps growing. A nonempty queue in a single snapshot can be normal. |

### Completed slow phases

`completed_slow_phases` covers phases that finished, took at least 50 ms and
reached the host. `longest` identifies the slowest phase and `peak_ms` gives
its duration. Each row lists the observation count (`count`), peak duration
(`max_ms`), latest duration (`last_ms`) and time since the host received the
latest record (`received_ago_ms`).

| Phase | Work |
| --- | --- |
| `js::timers_and_microtasks` | Timers, workers and microtasks |
| `dom::pump_loads` | Document loading, including response handling and script compilation and execution |
| `dom::frame_or_animation` | Animation frames, callbacks and related observers |
| `dom::input_dispatch` | Input event dispatch and page event handlers |
| `browser::layout` | Style, typesetting and layout updates |
| `browser::media` | Media decoding and playback |
| `browser::gc_sweep` | Garbage collection and document resource cleanup |
| `browser::publish` | Frame preparation and publication, image and canvas synchronization |

After a slow button click, check the latest `input_to_frame` duration. Then look
for a recent `dom::input_dispatch` or `browser::layout` record. A historical
peak may belong to an earlier action. Avoid adding durations because they can
overlap.

A phase may still be running, fail to reach the host before exit or be skipped
when the event queue is busy. `none_observed` means only that the host received
no qualifying records. The snapshot contains neither full call stacks nor a
continuous flame graph.

### Renderer exits

- `ipc_phase` tells you whether the renderer was starting (`launch`), connecting
  (`handshake`) or ready (`ready`). `ipc_source` and `ipc_error` identify where
  the host first detected trouble and the error category. If a read reached
  the end of a pipe, check the exit status to understand what happened.
- `termination=observed` means the host obtained the process status before
  requesting termination. Windows exit codes appear in hexadecimal. Unix may
  also report a `signal`. With `host_requested`, the host had yet to observe
  an independent exit. `unknown` and `unavailable` mean no reliable value was
  available. Neither establishes memory exhaustion or a crash in specific code.
- Locally rendered built-in pages have no separate renderer communication
  records. If a queue lock is busy, the window can return immediately with
  `queue=unavailable` or `inbox=unavailable`.

## Revisit a public page from the command line

A command-line check starts a fresh in-memory session without the current
window's sign-in state. A protected page may show a sign-in prompt or a
page-not-found message. In that case, keep the original tab's report.

Each command below visits the page twice in the same browser host and writes
both reports in order to one file. Choose a new filename to avoid overwriting
an earlier report.

**Windows PowerShell** — Run from the extracted folder.

```powershell
.\verve-browser.exe --check "https://example.org/" --feedback --web-fonts --repeat-once > feedback.txt
```

**Linux** — Run from the extracted folder.

```sh
./verve-browser --check 'https://example.org/' --feedback --web-fonts --repeat-once > feedback.txt
```

**macOS** — Run from the folder containing the app.

```sh
"./Verve Browser.app/Contents/MacOS/verve-browser" --check 'https://example.org/' --feedback --web-fonts --repeat-once > feedback.txt
```

Omit `--repeat-once` for a single visit. Omit `> feedback.txt` to read standard
output directly. Share only the report text. Keep standard error and raw timing
logs local. The separate `--timings` logs can contain URLs and page titles,
so avoid posting them publicly.
