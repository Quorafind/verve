# Frames: a realm per frame, and the origin boundary

Status: 2026-12-05. Frames load their documents since 21d1a569a; the seven steps below are done
(`crates/verve-dom/src/bind/frames.rs`, `crates/verve-dom/src/load/frame_parse.rs`,
`crates/verve-dom/src/bind/messages.rs`, `crates/verve-dom/src/bind/window_proxy.rs`,
`crates/verve-dom/src/load/frame_policy.rs`, `crates/verve-dom/src/load/frame_tree.rs`,
`crates/verve-electron/src/api/sub_frames.rs`); "Later" is what is left.

## Where we are

An `<iframe>` gets the document its `src` names (`crates/verve-dom/src/load/frames.rs`): read in its
own encoding, at its own address, with its own base URL and origin. Its document lives in the one
arena (`Dom`) beside the window's and is laid out inside the frame's box. Before step 2 its
scripts did not run (the frame had no realm) and `contentWindow` was a plain object copying some of
the window's globals; steps 2 and 3 gave it a realm and a parser of its own.

## What Chromium does, and what goes wrong with it

Chromium gives every frame a realm, and puts a frame of another site in a process of its own (site
isolation). The web sees the HTML rules: a frame of another origin is a `WindowProxy` with a dozen
members (`postMessage`, `location`'s `href` setter, `frames`, `length`, `top`, `parent`, `opener`,
`closed`, `close`, `focus`, `blur`) and everything else throws `SecurityError`. The trouble people
meet with frames comes from that boundary and from what it costs:

1. "Blocked a frame with origin … from accessing a cross-origin frame": a `SecurityError` that
   does not say what to do instead.
2. A frame that refuses to show (`X-Frame-Options`, CSP `frame-ancestors`) is a grey box, and the
   reason is in the console only.
3. `postMessage` is the one way across, and it is easy to get wrong: `targetOrigin` `*`, a
   listener that does not check `event.origin`, a message sent before the frame listens.
4. An app (Electron) that owns both sides still cannot reach in: it turns `webSecurity` off for
   the whole window, or strips headers, or injects preloads into every subframe.
5. A process per site costs memory and start-up time, and every message crosses a process.
6. A frame's cookies and storage are a third party's: logins inside frames break.

## What Verve does

All frames run in the one context, each in a realm of its own (a world, `src/world.rs`). There is
no process to cross, so the boundary is drawn by the objects a realm is given, not by a process.

### Same origin

- A frame's document gets a world when it first needs one: a script to run, a handler to compile,
  or `contentWindow` asked for. A frame that only shows (an ad's static page, a picture, text)
  costs no realm.
- Its global is the frame's `Window`: `document` is the frame's document, `location` its address,
  `parent`, `top`, `frameElement`, `frames`, `length` and `name` say where it is. Timers, the job
  queue and the event loop are the runtime's, shared.
- A node has one object for all the page's realms: the one of the realm of its document (where it
  was made, for a node made outside a document). `iframe.contentDocument instanceof
  iframe.contentWindow.Document` holds. Electron's isolated worlds keep objects of their own.
- The frame's scripts run in its realm in document order, as the window's do; its `load` comes
  after its own subresources, then the frame element's, then the window's.
- When the frame goes elsewhere or is removed, its world is discarded: its timers stop and its
  realm can be collected.

### Another origin

- The web sees exactly the HTML rules, so pages behave as in Chromium. `contentWindow` of a frame
  of another origin is a cross-origin `WindowProxy` made for the realm that asks. Its `SecurityError`
  names both origins and points at `postMessage`, which is item 1 fixed without loosening anything.
- `postMessage` is delivered as a task in the receiving realm, its data cloned with the runtime's
  structured clone (no serialization to bytes, no process). `event.origin` and `event.source` are
  the sender's, found from the realm that called (a small Boa patch: `Context::caller_realm`).
- A frame refused by `X-Frame-Options` or `frame-ancestors` shows a document that says so, and
  the console says which header refused it (item 2).
- The embedder decides where the boundary may be crossed, per frame, without turning security off
  for the window (item 4): Electron's `webSecurity: false` makes every frame of the window
  same-origin to it, as Electron does; `webFrameMain.executeJavaScript` runs in any frame's realm;
  an app frames a site that refuses it the way Electron apps do, taking `X-Frame-Options` away in
  `session.webRequest.onHeadersReceived`, and an embedder of verve-dom can name origins that may be
  framed whatever they answer (`Options::framing_allowed`). A browser (verve-browser) crosses
  none.
- In one process, item 5 is gone: a frame of another site costs a realm, and a message costs a
  clone.

### Later

Storage and cookies partitioned by top-level site (item 6), `sandbox`, `allow`, `loading=lazy`
for frames, a frame's own viewport for media queries and scrolling.

What a frame's window still shares with the window's, until it is its own: the custom element
registry, `localStorage` and `document.cookie` (the window's origin), `matchMedia` and the
viewport sizes, the selection, and the session history (a frame's navigations add no entry).
`iframe.sandbox` is read from the attribute only: the IDL attribute (a `DOMTokenList`, as
`relList` is) is not there yet.

Left from the steps below: the initial `about:blank` window reused for the first same-origin
document (step 5); code still running in a discarded frame's realm taken for the top window's
(step 5); `Content-Security-Policy-Report-Only`, violation reports and `securitypolicyviolation`
(step 6); preloads and `ipcRenderer` in frames (`nodeIntegrationInSubFrames`, step 7). Found
once the tests of other origins ran: `document.domain` is not implemented (Chromium ignores its
setter by default since 115, so the tests that rely on it fail there too), and a module script of
another origin runs without a CORS check (`module/crossorigin.html`).

## Order of work

Each step is merged when its tests and the WPT frame set (`E:/verve-test/wpt-results/frames-set.txt`)
show no loss.

1. Worlds that can be discarded; `Context::caller_realm`. Done.
2. A world per frame document: its window, `document`, `location`; `contentWindow`; one object per
   node across the page's realms; the event path from a frame's document to its window. Done:
   scripts and handlers put in a frame's document run there; those its own markup brings are
   held back until step 3. A frame sandboxed without `allow-scripts` runs none, and without
   `allow-same-origin` has an opaque origin. A node out of any tree keeps its node document.
3. A frame's scripts and handlers run in its realm, in order; its `DOMContentLoaded` and `load`.
   Done: a frame's document (its `srcdoc`, a `blob:`, what the loader brought) is read by a
   `StreamParser` of its own, as far as the first script at once and on from there as the page is
   pumped. Each script on the page's one list notes the document it is of: a frame's scripts go in
   their own order after their own parse and wait for no sheet; one with a `src` holds only its own
   frame's parser; what it `document.write`s goes in where that parser stands. The frame's
   document then turns `interactive`, hears `DOMContentLoaded` once its deferred scripts ran, and
   turns `complete` with `load` at its window and then at its `<iframe>` once its scripts, the
   sheets, scripts and frames its elements asked for, and its own frames are in (its pictures are
   not waited for: their loads are not kept by element). The window's `load` waits for every frame
   still being read. A frame's events are fired only when its realm exists: none was made, so no
   listener can hear them. In a page that does not load (no loader, no page handed over), a frame's
   document is read whole at once and its scripts do not run, as before. A frame's import map is
   ignored: the page keeps one, the window's.
4. `postMessage` across windows with `origin` and `source`. Done: the window posted to is the
   realm whose method was called, the poster the realm that called it (`Context::caller_realm`).
   Both overloads (`targetOrigin, transfer` and an options dictionary); `/` is the poster's
   origin; a `targetOrigin` that is no address throws `SyntaxError`. The message is copied at once
   in the realm it goes to (`verve::messaging::window_message`, ports moved as themselves) and heard
   there as a task; `origin` is the poster's document's (its parent's for `about:srcdoc`, `null`
   when sandboxed, `file://` for local pages as Chromium writes it), `source` the poster's window
   as the receiver sees it: the same object as its `contentWindow`, `parent` or `window`. A
   message meant for another origin is dropped when it arrives, and the console names both
   origins. `self.origin` is the document's origin now (not its URL's).
5. The cross-origin `WindowProxy` and `Location`, with their `SecurityError`. Done
   (`bind/window_proxy.rs`, on a Boa patch for host exotic objects, `HostExotic`, and one for a
   realm's global `this`, `Context::create_realm_with_this`). A frame has one `WindowProxy` for as
   long as its `<iframe>` stays in the document, whatever the frame shows: `contentWindow`,
   `frames[i]`, `window[i]`, `document.defaultView`, a message's `source`, and inside the frame
   `window`, `self`, `frames`, `globalThis` and the global `this`. An event heard at a frame's window
   has the proxy as its `target`, `currentTarget` and `this`. Code of the origin of the document the
   frame shows has every operation forwarded to its window (the forwarding is found again for each
   operation, nothing is inline cached), so a `contentWindow` taken from the initial `about:blank`
   reaches the document the frame went to. Code of another origin gets HTML's cross-origin
   properties alone: `window`, `self`, `frames`, `length`, `top`, `parent`, `opener`, `closed`,
   `close`, `focus`, `blur`, `postMessage`, the frame's frames by index and by name, and `location`
   (a cross-origin `Location`: `href` can be set, `replace` called; both send the frame elsewhere,
   but never the window: a frame of another origin may not navigate the page, the console says
   so). The functions handed out are the same object each time the same realm asks while the same
   document is shown; `then`, `@@toStringTag`, `@@hasInstance` and `@@isConcatSpreadable` read as
   `undefined`. Anything else throws a `SecurityError` naming both origins and what crosses
   ("Blocked a frame with origin "http://a" from accessing a cross-origin frame with origin
   "http://b": reading 'document' is not allowed across origins. ... post it a message, and listen
   for its answer."). The window's own browsing context has a proxy too, handed to code of a frame
   of another origin as its `parent` and `top`; code of the window's origin gets the window
   itself. `contentDocument`, `document.location` and `defaultView` are judged against the running
   window's origin, not the top window's. An `<iframe>` that leaves the document discards its
   browsing context: its proxy keeps standing for the last window (code of its origin still reads
   its `document`; `closed` is `true`, `parent` and `top` are `null`), and the `<iframe>` put back
   gets a new one. A frame's `parent`, `top`, `frameElement`, `name` and `closed` ask the window's
   own document, not the running world.
   Not done: the window of the initial `about:blank` is not reused for the same-origin document
   the frame goes to first (HTML reuses it, so `location` and expandos survive); code still
   running in a discarded window's realm is taken for the top window's (`verve::current_world`
   finds no world for it), so its `location` reads the top window's address.
6. `X-Frame-Options` and `frame-ancestors`, with a document that says why
   (`crates/verve-dom/src/load/frame_policy.rs`). Before a frame reads what came, the
   `frame-ancestors` directive of each enforced `Content-Security-Policy` (the first of a policy)
   is matched against the origin of every document the frame is in: an opaque origin matches
   nothing, a source with a path other than `/` matches no origin. When no policy says
   `frame-ancestors`, `X-Frame-Options` is read as HTML has it: `deny` refuses, `sameorigin`
   refuses unless every document the frame is in has the response's origin, values that differ
   refuse when one of them is known, anything else is ignored. A refused frame shows a document
   of Verve's that says which header refused it, what the header said and which page it was
   asked for, at a `data:` address, so its origin is opaque (as Chromium's error page:
   `contentDocument` is `null`, its `location` throws); the frame hears `load`, and the console
   says what Chromium says. The embedder names origins that may be framed whatever they answer
   (`Options::framing_allowed`; Electron's session gets it in step 7). The network path keeps the
   two headers for it. Not done: `Content-Security-Policy-Report-Only`, violation reports and the
   `securitypolicyviolation` event. The web-platform-tests that frame another origin run since
   `wpt serve` names its origins `web-platform.test`, `www1.web-platform.test`, … and
   `not-web-platform.test`, which `verve-wpt` resolves to `127.0.0.1` itself (`verve::map_host`):
   the framing set went from 90 to 184 of 192 subtests. The unit tests in
   `crates/verve-dom/tests/frames.rs` cover the same cases.
7. Electron: `webSecurity: false`, frames in `webFrameMain`. Done, as Electron 39.8.10 does it
   (probes in `E:/verve-test/frames-probe`):
   - `webPreferences.webSecurity: false` turns `Options::web_security` off: every document of the
     page reaches into every other (Blink's universal access), frames of another origin, sandboxed
     and refused ones too, while `X-Frame-Options` and `frame-ancestors` still hold. The page's
     loader then lets any page read a file on this machine (`fetch`, XHR, `<img>`, `<script>`).
     Not as Electron: a `file:` frame in an `http:` page stays closed to it there (its own
     process), and is open here.
   - verve-dom numbers each frame and says what happens to it among the load events
     (`LoadEvent::Frame`, `crates/verve-dom/src/load/frame_tree.rs`): made, sent to a document
     (said before the frames that document makes; the frames of the one before are gone), loaded,
     failed (a refused frame: `-27`, `ERR_BLOCKED_BY_RESPONSE`), gone with the frames in it.
     `Document::frame_world` is the realm of a frame's document.
   - The main process keeps one `WebFrameMain` for each frame (`api/sub_frames.rs`): `frames`,
     `framesInSubtree` (level by level), `parent`, `top`, `url` (a refused frame keeps the address
     it was sent to, of origin `null`), `origin`, `name`, `routingId` and `frameTreeNodeId` (one
     number, no other frame of the app has it), the page's `processId`, `executeJavaScript` in the
     frame's realm, `reload`, `webFrameMain.fromId` and `fromFrameToken`; `webContents` emits
     `frame-created`, `did-frame-navigate`, `did-frame-finish-load`, `did-fail-provisional-load`
     and `did-fail-load` for them with `isMainFrame` false. A frame taken out of the page is
     disposed of: `detached` and `isDestroyed()` are true, and the rest throws "Render frame was
     disposed before WebFrameMain could be accessed". A frame's document has no `ipcRenderer`
     (there is no `nodeIntegrationInSubFrames`), so what `send` and `postMessage` send it is
     dropped.
   - An app that takes `X-Frame-Options` away in `onHeadersReceived` gets the frame shown: the
     header is read after the session's listeners changed the response. Electron has no call
     that names origins to be framed, so `Options::framing_allowed` is not given to its pages.
