# CORS: the same-origin policy for what a page fetches

Status: 2026-12-06. Steps 1 to 4 done.

## Where we are

A page's `fetch` and `XMLHttpRequest` go out through the runtime's `fetch` (`src/network/fetch.rs`)
the way Node's do: nothing compares the address with the page's origin. A page on one site reads
the responses of any other, an intranet service or a server on `127.0.0.1` included; `mode:
"no-cors"` gives a readable `basic` response, not an opaque one; a cross-origin `PUT` with a custom
header goes out without a preflight. The web-platform-tests show it: `cors/` 43 of 414 subtests,
`fetch/api/` 1163 of 2411, `xhr/` 519 of 1261 (`wpt-results/cors-base-a93eab1`).

Requests carry no cookies (the jar only answers `document.cookie`), so what is read across origins
is never someone's logged-in page; it is still anything the network position of the browser
reaches.

The DOM's own loads (scripts, sheets, images, fonts, frames) call the runtime's `fetch` directly,
not the page's (`crates/verve-dom/src/load/net.rs`), and read every response whole, as they must.

## What changes

The runtime's `fetch` learns whose request it sends. `InternalFetch` gets the origin of the web
page whose script made the request (`client`). The page's `fetch` and `XMLHttpRequest`
(`crates/verve-dom/src/bind/fetch.rs`) call the original `fetch` inside
`verve::browser_net::as_page`, when web security is on; the realm's `fetch` takes that origin as
it starts (taken, so a load or a fetch that its init's getters start is not the page's). Without
a client nothing changes: Node's `fetch`, Electron's main process and `net`, a page with
`webSecurity: false`, the DOM's own loads, workers, and custom schemes (answered before the
policy is reached) fetch as they do now. The policy itself is `src/network/cors.rs`.

With a client, `fetch` does what the Fetch standard's main fetch does with a request's origin,
mode and credentials mode:

- Each hop's URL is compared with the request's origin (the page's, `null` for an opaque one and
  for a `file:` page, as Chromium sends it). A same-origin hop is `basic`: the response loses
  `Set-Cookie`. A cross-origin hop is `cors` in `cors` mode, `opaque` in `no-cors` mode, and a
  network error in `same-origin` mode.
- A `cors` request carries `Origin`. Its response (a redirect's too) must answer
  `Access-Control-Allow-Origin` with the origin, or `*` when credentials are not included, and
  `Access-Control-Allow-Credentials: true` when they are. Otherwise the fetch fails with
  `TypeError: Failed to fetch`, as Chromium's does, and the console says what was missing.
- A `cors` response shows only the safelisted headers and those `Access-Control-Expose-Headers`
  names. An `opaque` one has status 0, no headers, no body and no URL; a `manual` redirect is an
  `opaqueredirect`.
- A redirect to another origin from a cross-origin URL makes the request's origin `null` (the
  tainted origin flag); a `cors` redirect to a URL with credentials fails.
- `no-cors` takes only `GET`, `HEAD` and `POST`, and drops the headers that are not safelisted.
- A `cors` request that is not simple (another method, a header that is not safelisted) is first
  asked with `OPTIONS` (the preflight), and goes only if the answer allows its method and headers.

`XMLHttpRequest` is a `cors` request whose credentials are included when `withCredentials` is set;
a failure is its `error` event.

### Further than Chromium

Chromium's console message names the missing header. Verve's also names what the server did
answer (`Access-Control-Allow-Origin: https://a.example` when the page is `https://b.example`), and
for a preflight which method or header it did not allow, so the fix on the server is read off the
message. The exception the page sees stays `TypeError: Failed to fetch`: anything more would tell a
page about servers it may not read.

## Where step 1 left it

`cors/` 43 → 141 of 414 subtests, `fetch/api/` 1163 → 1419 of 2411, `xhr/` 519 → 553: 1725 → 2113 of
4086 in all (`wpt-results/cors-cors1`). One loss is on purpose: `redirect-origin.any.html` wants no
`Origin` on a same-origin `POST` after a 307 or 308, where the standard (and Chromium) send one.
Most of what still failed wanted preflights (step 2), `Origin` on every non-`GET` request with
the referrer policy's say, or cookies.

## Where step 2 left it

The preflight is `src/network/cors/preflight.rs`: `start` sends it as the hop's first request
(`OPTIONS`, no body, the host not asked, as Chromium's `webRequest` is not), `on_response` hands
its answer to the policy, and a request that may go is sent on the same hop. What an answer
allows is kept per realm (`network::State::preflights`) per request origin, URL and credentials,
for its `Access-Control-Max-Age` (5 seconds without one, two hours at most, as Chromium caps it).
A refusal names the method or header that was not allowed, or the answer's status.

`cors/` 141 → 231 of 414 subtests, `fetch/api/` 1419 → 1538, `xhr/` 553 → 568: 2113 → 2337
(`wpt-results/cors-cors2`). Not done: the preflight sends no `Referer`, and an `XMLHttpRequest`
with upload listeners is not forced to preflight (the standard's use-CORS-preflight flag).

## Where step 3 left it

A load says how it may cross origins (`verve_dom::CorsMode` on `LoadRequest`): `NoCors`, read
whole as before, or `Cors`, which `load/net.rs` sends through the realm's `fetch` inside
`as_page` with `mode: "cors"` and the origin of the document of the element that asked. A module
script (its imports too) and a font are always `cors`; a classic `<script>` and an `<img>` are
when they have `crossorigin` (`use-credentials` includes credentials). A refused load fails as a
network error does: the element hears `error`, the module graph fails, the face does not load.
The console names what asked (`Access to script at ...`, `font`, `image`), as Chromium's does.

An image is still marked tainted by its origin when it arrives; drawn from an `<img
crossorigin>` whose `cors` fetch the server allowed, it does not taint the canvas, while the same
bytes drawn from an element without the attribute still do.

Left for later:
- the errors of a classic script of another origin fetched `no-cors` are not muted (`Script
  error.`), which needs Boa to remember each function's script;
- `<link rel=stylesheet crossorigin>`, `<video crossorigin>`, CSS's `cross-origin()` modifier, the
  `cssRules` of a sheet of another origin (`SecurityError`), workers' scripts;
- an image fetched once without `cors` is not fetched again for a later `<img crossorigin>`, so
  it stays tainted (Chromium keeps the two apart);
- an inline module in a frame that imports another module: the frame's `load` does not wait for
  its graph (`module/crossorigin.html`'s imported cases log nothing, with or without CORS).

## Where step 4 left it

Probed on Electron 39.8.10 (`E:/verve-test/probe-cors4`, `probe-cors4b`), a page's request for a
scheme `protocol.handle` answers goes as follows. The page's own origin reads the answer. Another
origin reads it whole, `basic`, when the scheme was registered `corsEnabled`: the handler gets
no `Origin` (a module load's does), no preflight, and no `Access-Control-Allow-Origin` is asked
for. In `no-cors` mode the answer is opaque. Any other `cors` request (a `fetch`, an
`XMLHttpRequest`, a module script, an element with `crossorigin`) is refused before the handler
is asked: `Cross origin requests are only supported for protocol schemes: ...`.

The kernel asks `BrowserNet::cors_schemes` and decides in `Cors::custom` before
`begin_custom`. An opaque answer leaves the page nothing (`browser_net/custom.rs`). A custom
standard scheme's address now has an origin in the policy, as `pageapp://site`, where the URL
standard gives such schemes an opaque one. The DOM asks `Loader::cors_schemes` for the loads
the loader answers (`load/net.rs`). Chromium's list of schemes also names its `chrome:` ones;
Verve's names `data`, `http`, `https` and the app's.

An `Access-Control-Allow-Origin` that `webRequest.onHeadersReceived` adds was already read by
the check, which comes after the host's change. Electron does the same, and a test now holds
it.

## Order of work

1. A page's `fetch` and `XMLHttpRequest`: the client origin, the modes, `Origin`, the CORS check,
   `basic`/`cors`/`opaque`/`opaqueredirect` responses and their headers, redirects, `no-cors`'s
   limits, the console message.
2. Preflights, and their cache (`Access-Control-Max-Age`).
3. The DOM's loads that the standard makes `cors`: module scripts and module workers, and the
   `crossorigin` attribute of `<script>`, `<img>`, `<link>`, `<video>` and `<audio>`; fonts of
   another origin. A classic script of another origin without `crossorigin` runs, and its errors
   reach `onerror` as `Script error.`; a canvas drawn with a cross-origin image without CORS is
   tainted by the CORS answer, not by the origin alone.
4. Electron: a custom scheme's `corsEnabled` privilege, a `protocol.handle` answer's headers, an
   `Access-Control-Allow-Origin` that `webRequest.onHeadersReceived` adds (checked after the
   host's change, as Chromium does), checked against Electron 39.8.10 probes.

Left out: CORB/ORB, Private Network Access. Cookies on requests are `docs/cookies.md`.
