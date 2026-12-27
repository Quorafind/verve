# Browser automation

Use **Copy page elements** in the command bar (Ctrl/Cmd+T) for a one-time JSON
export to the clipboard. For repeated observations and clicks, start an
interactive browser with the local control channel enabled. The default build
includes the required `devtools` feature.

## Try one click and save the result

Build both executables from the repository root.

```sh
cargo build --locked -p verve-browser --bin verve-browser --bin verve-console
```

Run this Python 3 example from the same directory in a desktop session. It uses
a local data URL, creates a fresh directory and leaves the browser open for
inspection. Adjust `bin_dir` if you use a custom Cargo target directory.

```python
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
from urllib.parse import quote

bin_dir = Path("target/debug").resolve()
suffix = ".exe" if os.name == "nt" else ""
root = Path(tempfile.mkdtemp(prefix="verve-demo-"))
ctl = root / "control"
data = root / "data"
html = """<!doctype html><body>
<button aria-label="Count" style="width:120px;height:48px">Count</button>
<script>
document.addEventListener("click", () => {
  document.querySelector("button").setAttribute("aria-label", "Done");
  document.querySelector("button").textContent = "Done";
});
</script>"""
browser = subprocess.Popen([
    bin_dir / ("verve-browser" + suffix), "--control-file", ctl,
    "--data-dir", data, "data:text/html," + quote(html)
])

def command(*args):
    return subprocess.check_output(
        [bin_dir / ("verve-console" + suffix), "--ctl", ctl, *map(str, args)],
        encoding="utf-8", timeout=15
    ).strip()

def observe(label):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline and browser.poll() is None:
        time.sleep(0.25)
        if not ctl.exists():
            continue
        try:
            page = json.loads(command("elements"))
        except subprocess.CalledProcessError:
            continue  # The first frame may still be pending.
        for e in page["elements"]:
            if e["tag"] == "button" and e["label"] == label and e["window_click"]:
                return page, e
    raise RuntimeError("No clickable button with label " + label)

page, button = observe("Count")
print(command("click-at", page["tab_id"], page["generation"],
              button["node"], *button["window_click"]))
observe("Done")
print(command("snapshot"))
print("Data directory:", data)
```

Look for **Done** on the button and **Snapshot saved** in the browser.
Use **Saved snapshots** (Ctrl/Cmd+Shift+H) to review the capture.

## Control channel

`--control-file <path>` requires a new file in a private writable directory.
The file contains a loopback endpoint and an authorization token. Keep it out
of logs, model inputs, shared directories and source control. A client with
access can navigate, evaluate JavaScript and dispatch trusted input. Keep the
client local and treat page text as untrusted data.

Control sessions default to in-memory storage. Supply a dedicated
`--data-dir <dir>` for persistent snapshots and history. Omit `--in-memory`
when specifying a data directory. Use an interactive main window for control.
Headless `--check` and Little windows do not provide this workflow.

Run `verve-console --ctl <path> elements` to get a single JSON document on
stdout. Check the exit status before parsing. For an interactive prompt, run
`verve-console --shell <path>` and type `help`. Use `detach` to leave the prompt
or `quit` to close the browser.

- `tabs` lists the current Space and Profile scope. `select <index>` uses the
  zero-based position in that list. Read the list again after changing tabs.
- `elements` describes the focused page, including a focused split pane or Peek.
- `click <tab_id> <generation> <node>` picks a live point on the requested node.
- `click-at <tab_id> <generation> <node> <x> <y>` checks a specific window point.
  Pass the two values from `window_click` unchanged.
- `snapshot` queues a capture of the current page. Check the active tab before
  calling it. This command takes no identity arguments.

## Interpret the frame

Keep `tab_id`, `generation` and `node` together. A tab ID differs from the
list index. Node numbers can recur across documents. Reloading or restoring a
discarded page can change its generation. Treat all three numbers as local to
the live session. `revision` describes the rendered content and can stay the
same across scrolls. It is informational and never passed to a click command.

`viewport` gives the page size as `[width, height]` in CSS pixels. `scroll` gives
the root scroll offset and `window_origin` locates the page inside the window.
`scale` describes display scaling. The console accepts logical window pixels,
so applying DPI scaling or adding the desktop window position will misplace a click.

Each entry in `elements` describes a DOM element represented in the paint data.
This can include offscreen content. Browser chrome, unpainted DOM nodes and
individual shapes inside a canvas have no separate entries. Use `tag`, `role`
and `label` to identify candidates. Labels can be empty, shortened or shared.
`interactive` is a hint. Check `disabled` and the available click points.

Rectangles use `[x, y, width, height]` with a top-left origin.

| Element field | Interpretation |
| --- | --- |
| `viewport` | Bounds relative to the page viewport |
| `document` | Viewport bounds shifted by the root scroll offset |
| `window` | Viewport bounds shifted by `window_origin` |
| `visible` | Clipped viewport bounds or `null`. Other content may still cover the element. |
| `click` | Candidate viewport point `[x, y]` for locating the target on a capture |
| `window_click` | Corresponding window point for `click-at` |

A null point means no usable point was found. Avoid guessing a rectangle center.
Reobserve after scrolling, resizing, switching panes, Spaces or Profiles,
navigating or changing page content. Close blocking dialogs and overlays first.
Verve checks the active document and current hit target before dispatch.
A stale point may still land on the same node even if its meaning changed.
Verify the intended effect after `OK clicked`. If the command times out, inspect
the page before deciding whether to retry.

## Manual snapshots and history

Choose **Save snapshot** (Ctrl/Cmd+Shift+S) or send `snapshot`.
`OK snapshot queued` acknowledges scheduling. With default storage locations,
wait for the new entry in `<data-dir>/snapshots/<profile-key>/snapshots.jsonl`.
The corresponding `<snapshot-id>/` directory next to that index contains
`page.png` (a software rendering of the viewport), `elements.json` from the
same frame and `visit.json` with visit metadata. A capture cannot restore a
running script or provide live click handles. Reopen the page and read a fresh frame.

**History** (Ctrl/Cmd+H) records HTTP(S) visits separately, including repeat
visits, under `<data-dir>/history/<profile-key>/visits.jsonl`. Manual captures
remain available when automatic history is disabled. **Storage locations**
can change the default roots after restart. Existing files stay in place.
Treat screenshots, URLs including query strings, titles and labels as sensitive.
