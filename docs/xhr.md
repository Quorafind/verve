# XMLHttpRequest to the standard

Status: 2026-12-06. Steps 1 to 8 done: what is left of `xhr/` is below, under "Left for good".
Follows `docs/cors.md` and `docs/cookies.md`.

## Where we are

A page's `XMLHttpRequest` (`crates/verve-dom/src/bind/xhr.rs`, 430 lines) is a thin wrapper
around the page's `fetch` (the twin that `bind/fetch.rs` keeps for it, `Load::dom_xhr_fetch`).
It keeps its state as properties of a hidden object, and it has these gaps:

- `open()` checks nothing. A bogus or forbidden method passes, `xUnIcOrN` is upper-cased, a bad
  URL is kept as text. A second `open()` fires `readystatechange` again. An ongoing request is
  not stopped, so its late answer lands on the next one (`xhr/responseurl-after-abort`).
- `setRequestHeader()` checks neither the state nor the name and value. It keeps repeated names
  as separate pairs.
- `open(…, false)` is sent as an asynchronous request: `send()` returns at once with
  `readyState` 1.
- The body is read whole before anything is said. There is one `readystatechange` for
  `LOADING` and one `progress`, both at the end. `progress`, `load` and `loadend` carry no
  `loaded`/`total`. `upload` hears nothing, and `timeout` is ignored.
- `abort()` fires its events in any state, never stops the fetch, and leaves `readyState` 0
  where the standard says 4 (then 0 only for a finished request).
- The body is passed to `fetch` as given. A `Document` is not serialized, and the
  `Content-Type` charset rules are not applied.
- `responseText` is decoded as UTF-8 whatever the charset. `responseXML` parses any text as
  HTML. `overrideMimeType()` does nothing. Reading `responseText` with another `responseType`
  does not throw.
- `getAllResponseHeaders()` is in `fetch`'s order and case, not sorted and lower-cased.
  `status`/`statusText` of a failed request are not reset.

In the web-platform-tests (`wpt-results/cors-base-e2accab`) `xhr/` passes 572 of 1261
subtests:

- 339 of the 689 failures are in the 120 files that use a synchronous request.
- The 108 `.any.worker.html` files run nothing: a page's `Worker` takes only `blob:` and
  `data:` scripts.

## What changes

`XMLHttpRequest` becomes a module (`bind/xhr/`): the state machine, the request, the response,
and the synchronous wait. Its state is a Rust struct on the object (`JsData`), not hidden
properties: the state, the send/upload-complete/upload-listener/timed-out/synchronous flags,
the method, URL, author headers, the response, received bytes, and the fetch generation.

It still asks through the page's `fetch` twin. That keeps every policy a page's request has
today: the loader's claims and forwarded schemes, CORS and `corsEnabled`, the cookie jar, the
host's `webRequest`, and the guards on forbidden headers. It takes the `Response` apart for
what the standard's own fetch would hand an `XMLHttpRequest`:

- status, status text, URL and headers, already filtered for a CORS response;
- the body, read chunk by chunk through its reader;
- an `AbortController` to stop the fetch on `abort()`, on a new `open()`, and on timeout.

What a page sees follows the XMLHttpRequest Living Standard and Chromium's messages. Electron's
renderer is Chromium, so an Electron page sees the same; where the two might differ (a custom
scheme, a sync request answered by `protocol.handle`), Electron 39.8.10 is probed first.

## Where step 1 left it

`bind/xhr/` holds the request: `mod.rs` (state, attributes, `open()`, `setRequestHeader()`,
`overrideMimeType()`), `send.rs` (`send()`, `abort()`, the fetch's callbacks, timeout, the
request error steps), `response.rs` (headers, decoding, the typed response) and `mime.rs` (the
MIME Sniffing standard's parser, Fetch's "extract a MIME type"). It asks through
`bind::fetch::xhr_fetch`, which replaced the `fetch` twin (`Load::dom_xhr_fetch` is gone).

Where Chromium and the standard differ, Chromium is followed, as the tests are:

- `readystatechange` fires for each chunk while loading; `progress` at most every 50 ms.
- The end fires the `progress` that was held back, never the same `loaded` twice.
- A listener that opens or aborts the request in `readystatechange` (`DONE`) takes `load`
  and `loadend` away.
- An `upload` listener forces a preflight only for a request with a body.

The kernel gained a few things:

- `PageClient::preflight`, `as_page_with` and `Cors::forced` (the use-CORS-preflight flag).
- `verve::xhr_body` (a body's bytes and type as `fetch` extracts them).
- `verve::forbidden_request_header`.
- `fetch` sends its method in the case `Request` left it: Node's `http` upper-cases every
  method, `fetch` passes `__exactMethod`.

`responseXML` of an XML type is checked with `roxmltree` first: what it refuses as not
well-formed is `null`; what it accepts is built by `DOMParser`'s parser.

An error a listener throws reaches the console but not `window.onerror`: that is so for every
event a DOM fires from Rust, not only XHR's (`xhr/thrown-error-in-events`).

## Where step 2 left it

A synchronous request waits in `send()` in a nested beat, `verve::Focus` (`src/network/focus.rs`):

- `begin` marks the realm's last network id (sockets and lookups share the counter) and the last
  host ticket (`browser_net::fresh_id`). What comes for an id or ticket at or below the mark is
  held, in its order; `end` puts it back in front of `revoked` and of the host's inbox, and
  wakes the host to deliver it.
- The microtasks queued before `begin` are set aside, and put back in front at `end`. A focused
  turn ends without the checkpoint's own steps (unhandled rejections, kept objects,
  finalization), which wait for the next ordinary turn.
- No timer, worker message or file operation runs. The realm's waker is swapped for the
  focus's own bell while it waits, so the reactor and the host's threads wake it.
- A `fetch` made in a focus takes a connection of its own (an agent without keep-alive): a
  pooled one's events would be held.
- The host takes part through three `BrowserNet` methods, `focus_begin`, `focus_beat` and
  `focus_end`. Electron's page sends its outbox at once in each beat, and the main process's
  answers to the requests made in the wait (custom schemes, `webRequest` verdicts) skip the
  page's job queue by the page's lane (`verve-electron/src/hub/lane.rs`). An answer to a
  request made before the wait goes the usual way, so one request's answers keep their order.
- A URL the DOM's loader claims (Electron's `file:` and `data:`) is answered at once
  (`load::fetch_now`); a loader that answers later fails a synchronous request.

`send()` of a synchronous request fires no `loadstart` and no `progress`, and its `upload` hears
nothing: only `readystatechange` (`DONE`), `load` and `loadend` at the end. A failure throws
`NetworkError` (`TimeoutError`, `AbortError`) with Chromium's message, after setting `DONE`.

Two WPT subtests passed before only because the request was sent asynchronously, and now fail
for gaps of step 3: `xhr/response-method` reads a head that ends in bare LFs, and
`xhr/send-authentication-cors-setrequestheader-no-cred` expects the `error` event a synchronous
request does not fire (it throws, as the standard and Chromium have it).

## Where step 3 left it

The kernel's `fetch` and `http` gained what a page's request needs. In `src/network/`:

- `http/parser.rs` is `http.rs`'s parser, moved out. A client's parser can be lenient (Node's
  `insecureHTTPParser`), and a page's `fetch` reads with it, as Chromium reads a response:
  lines may end in a bare LF; a head the connection's end cuts short is the head; a line with
  no colon is passed over; a folded line goes on with the value before it; a `Content-Length`
  list of one length is that length; chunks win over a length. A NUL or a lone CR in a header
  line is a network error.
- Header values are byte strings both ways, for every realm, as Node has them: a byte is the
  code point of the same number when read, and a head whose characters all fit a byte is
  written byte for byte. A `Location` is read as UTF-8 when its bytes are, as undici reads it.
  A response's header value is trimmed only of HTTP white space (`\x0b` and `\x0c` stay).
- `fetch/agent.rs`: the keep-alive agent, and one retry for a request whose pooled connection
  was closed under it before any answer (`ECONNRESET`, `EPIPE`, `ECONNABORTED`), as Chromium
  retries one.
- A page's request names its headers as the page gave them (`Headers` keeps each name's first
  spelling) and the browser's own as Chromium does (`User-Agent`, `Accept-Language`). Its
  `User-Agent` is `navigator.userAgent` (`verve-dom` gives the runtime the one its options
  say).
- `fetch/referrer.rs`: a page's `fetch` and `XMLHttpRequest` go with a `Referer`, decided per
  hop by the request's referrer policy (`strict-origin-when-cross-origin` by default); a
  redirect's `Referrer-Policy` is the policy from then on. The page's address comes in
  `PageClient::referrer`. A sent `Referer` made `fetch/api/redirect/redirect-referrer*` honour
  the redirect's policy; they passed before only because nothing was sent.
- `Access-Control-Allow-Origin` and `Access-Control-Expose-Headers` are trimmed only of tabs
  and spaces: `\x0b*` is no `*` (`cors/origin`, which passed before because the strict parser
  refused the head).
- `fetch/local.rs`: `data:` and `blob:`. A `data:` address answers only its `Content-Type`,
  nothing for `HEAD`, and its base64 is forgiving-base64 (the module loader keeps reading it
  as `Buffer` does). A `blob:` address answers its type and length, and honours a single
  byte `Range` (`206`, `Content-Range`); any other `Range` is a network error.
- `fetch/auth.rs`: a URL's credentials (`open()`'s user and password become them) are taken
  out of it and sent only when a `401` challenges for `Basic` a request that includes
  credentials and is not a CORS one. The credentials that worked are kept for their origin and
  directory, per realm, and go with later requests under it from the start.

`XMLHttpRequest` keeps an author header's values apart, so the wire joins them and nothing
trims the joined value again (`x\tx, ` keeps its space). The progress of an encoded body is not
computable: its `Content-Length` says nothing of the decoded bytes that are counted.

Left for later:

- The DOM's own loads (scripts, images, styles, `cors` loads too) send no `Referer` yet.
- No prompt and no Electron `login` event for a `401` without credentials; no `Digest`.
- Only a page's `fetch` reads a response leniently: a Node realm's `http` keeps Node's strict
  parser, as Node has it.

## Order of work

1. **The asynchronous request, to the standard.**
   - `open()`: the method is a token (else `SyntaxError`); `CONNECT`/`TRACE`/`TRACK` throw
     `SecurityError`; only the standard's six methods are upper-cased. The URL parses against
     the document's base (else `SyntaxError`). A synchronous request in a window takes no
     `timeout` and no `responseType` (`InvalidAccessError`). The fetch under way is stopped.
     `readystatechange` fires only when the state was not `OPENED`.
   - `setRequestHeader()`: the state and the send flag; the name a token and the value a
     header value once trimmed (else `SyntaxError`); forbidden names dropped quietly; a
     repeated name joined with `, `.
   - `timeout`, `responseType`, `withCredentials` and `overrideMimeType()` with their state
     checks.
   - `send(body)`: no body for `GET`/`HEAD`. A `Document` is serialized. A string, a
     `Document`, `Blob`, `BufferSource`, `FormData` or `URLSearchParams` gets the standard's
     `Content-Type`, and an author's `charset` is rewritten to `UTF-8` for a string or
     `Document` body.
   - The events: `loadstart`; on `upload` (only once a listener is there) `loadstart`, then
     `progress`/`load`/`loadend` when the request body is sent; `readystatechange` for
     `HEADERS_RECEIVED`; `LOADING` and `progress` per chunk at most every 50 ms; at the end
     `progress`, `readystatechange`, `load`, `loadend`. Every `ProgressEvent` carries
     `loaded`, `total` and `lengthComputable`. `error`, `abort` and `timeout` take the
     standard's request error steps.
   - The response: `status`/`statusText`/`responseURL` of a network error are 0 and empty.
     `responseText` is decoded by the override MIME type's or the response's charset, with
     a BOM first and UTF-8 last. `response` is the type asked for: `json` parsed from UTF-8,
     else `null`; `blob` with the final MIME type; `document` only for HTML and XML types,
     through `DOMParser`. Reading `responseText` or `responseXML` under another type throws
     `InvalidStateError`.
   - `getAllResponseHeaders()` lower-cased, sorted, and combined; `getResponseHeader()`
     combined with `, `.

2. **Synchronous requests.** The runtime gets a nested pump for one piece of work
   (`verve::network`): it delivers only what is started inside it.
   - It takes the sockets, lookups and host tickets made after it began; everything else
     waits, in its order, for the next ordinary beat.
   - It runs only the microtasks queued inside it. The page's own are set aside and put back
     first.
   - It runs no timers and no other task. It sleeps on the reactor and the host's queue
     between beats.
   - `send()` of a synchronous request waits in it for the fetch to end. It fires only
     `readystatechange` (`DONE`), `load` and `loadend` (no `progress`), and throws
     `NetworkError` for a failure.
   - Checked against Electron 39.8.10 for a scheme `protocol.handle` answers: the main
     process answers on its own thread, so the wait ends.

3. **The fetch gaps the tests show through XHR.** Done (above).
   - A `data:` response carries only `Content-Type`, and a `data:` URL whose base64 is not
     forgiving-base64 (`=` misplaced, a length that leaves one character over) is a network
     error (`xhr/send-network-error-sync-events`).
   - A `blob:` request honours `Range` (206, `Content-Range`).
   - A response whose header value holds a NUL or a bare CR/LF is a network error.
   - `open()`'s user and password go with the request as the standard's URL credentials:
     Chromium's behaviour is probed first.
   - Request header names go on the wire in the case they were given, and the browser's own
     in Chromium's (`User-Agent`, `Content-Length`, `Cookie`). The `User-Agent` is the page's
     `navigator.userAgent`. The kernel lower-cases them all today, and sends `Verve`.
   - Response header values are byte strings (each byte a code point), as Chromium reads
     them; the kernel decodes them as UTF-8.
   - A response whose lines end in a bare LF, or whose head ends with the connection, is
     read (the `.asis` resources of `xhr/`).
   - A kept-alive connection that answered a chunked response serves the next request; the
     second request on it fails today, for `fetch` as for XHR
     (`xhr/split-byte-order-mark`). `xhr/send-redirect` (302, `GET`) now and then reads another
     response's headers, on the baseline too: probably the same.

## The rest of `xhr/`

After step 3 (`wpt-results/xhr-base-99d4a34`) the window's files fail 70 of 1337 subtests,
and the 106 `.any.worker.html` files (and the `xmlhttprequest-timeout-worker-*` pages) run
nothing: a browser page's `Worker` takes only `blob:` and `data:` scripts, as no worker host
is set when the page loads after `install`, and a worker has no `importScripts` and no
`XMLHttpRequest`. Steps 4 to 8 take what is left, smallest first.

4. **Odds and ends of the window's request.** Done:
   - `open`, `setRequestHeader`, `getResponseHeader` and `overrideMimeType` check their arity.
   - A `shared` `WebAssembly.Memory` (it needs a `maximum`) is seen through a
     `SharedArrayBuffer`, copied in and out as a plain memory's buffer is (wasmi has no
     threads); one that grows gets a new buffer and the old keeps its length.
   - `ProgressEventInit` is converted by WebIDL (a `boolean`, two finite `double`s), and the
     members of the kernel's web classes (`dom_events::web_class`, `streams::web_class`) are
     enumerable, as WebIDL and Node have them (`native::interface_members`).
   - `native::text_of` makes a lone surrogate U+FFFD, as Node's bindings and a `USVString`
     do: it wrote `\uD800` as six characters before, to files and URLs as well. The DOM keeps
     U+FFFD too, so a `DOMString` with a lone surrogate does not round-trip
     (`formdata/constructor-formelement` still fails on it).
   - `verve::report` asks the host's `ErrorReporter` first (`Runtime::set_error_reporter`):
     verve-dom fires `ErrorEvent` at the window for what a listener, a timer or a callback
     throws, as it did for a script's own error; a listener that cancels it keeps it from the
     console, and what the reporter's listeners throw goes to the console only (HTML's error
     reporting mode). The kernel's `report` moved to `uncaught.rs`.
   - `window.stop()` aborts the window's asynchronous requests: each fires `abort` in a task of
     its own (the page keeps them in `State::xhrs`, pruned at each `send()`).
   - `FileReader` (`bind/file_reader.rs`): the four reads, `abort()`, its events in a task of
     their own (`loadstart`, `progress`, `load`, `loadend`), a text's encoding from the label,
     the type's `charset` or a byte order mark.
5. **Documents that are not fully active.** Done:
   - `State::fully_active`: the window's document, or one a connected frame shows in a document
     that is. An `XMLHttpRequest` keeps the document of the window it was made in (its
     constructor's realm): `open()` and `send()` throw `InvalidStateError` once that is not
     fully active, and an answer that comes after is a network error (`error`, `readyState`
     4, no text), as the XHR pull request the tests follow has it.
   - A frame sent to a `javascript:` address keeps the document it shows (setting `src`
     detached it before), and its script runs in that window in a task of its own; a string
     it ends with is the frame's new document, at the old one's address. A frame whose `src`
     was such an address from the start gets its `about:blank` first.
   - `send-after-setting-document-domain` and `open-url-multi-window-6` open windows of their
     own with `window.open`, which the runner has not: left.
6. **`FormData` to the standard.** Done:
   - The kernel's `FormData` (`src/fetch/form_data.rs`): `new FormData(x)` with anything but
     `undefined` is a `TypeError` (a host with a DOM reads a form before it); `append` and
     `set` take WebIDL's overloads (two arguments at least, and with a file name only a
     `Blob`); its iterators are a `FormData Iterator` over `%IteratorPrototype%` that reads
     the entries as they are at each `next()`.
   - A form's entry list (`bind/form_data.rs`, HTML's "constructing the entry list"): the
     controls the form owns (`form=` ones included) in tree order, but no disabled one, none in
     a `<datalist>`, and of the buttons only the submitter; an image button as `name.x` and
     `name.y` (`x` and `y` with no name), a file input with no file as an empty `File`,
     `_charset_` and `dirname`. Then the `formdata` event, with a `FormData` of them its
     listeners may add to; `new FormData(form)` while it is heard is an `InvalidStateError`,
     and `submit()` does nothing. `submit()` and a submission build the list too.
   - `new FormData(form, submitter)`: a submitter that is no submit button is a `TypeError`,
     one of another form a `NotFoundError`.
   - A file input given files (`input.files = transfer.files`) holds those very `File`s, ones
     a script made too (it kept none of them before); only files on disk have a path for the
     page's submission to send.
   - The coordinate an image button was clicked at is always 0, 0: a script's `MouseEvent`
     dispatched at it is no activation here (`constructor-submitter-coordinate`). An unpaired
     surrogate in a name is written as U+FFFD, as the DOM keeps text
     (`constructor-formelement`).
7. **XML documents.** Done:
   - A document knows whether it is an HTML document (`dom/xml.rs`): one that is not has a
     content type (`contentType`) and a class, `XMLDocument` for `createDocument`'s and
     `Document` for `new Document()`'s, `DOMParser`'s and `responseXML`. An element keeps the
     case of its name there, and any element may have a prefix and a namespace beyond the
     four the DOM knew (`prefix`, `namespaceURI`); `tagName` is upper case only for an HTML
     element in an HTML document.
   - The XML parser (`xml.rs`, on `roxmltree`) reads `responseXML` and `DOMParser`'s four XML
     types: elements, attributes, namespace declarations, text, comments, processing
     instructions. Its scripts are marked already started, so they never run, moved or
     copied; an XHTML `<template>`'s children are its content. `DOMParser` answers XML that is
     not well-formed with a document whose root is a `<parsererror>`, and a type that is none
     of its five with a `TypeError`.
   - `createDocument` makes an XML document of its namespace's type, with the doctype it is
     given; `createElement` there keeps the name as given, in no namespace (XHTML's for an
     XHTML document). `createElementNS` and `createDocument` validate and extract the
     qualified name as the DOM says now; `getElementsByTagName` matches qualified names and
     `getElementsByTagNameNS` local names.
   - XML serialization writes an empty element of another namespace as `<x/>`, a void HTML one
     as `<br />`, a namespace (or a prefix's) where nothing declares it, and no entity XML
     lacks; `send()` sends a document that is no HTML document so, as
     `application/xml;charset=UTF-8`. `document.rootElement` is SVG's.
   - A document `createDocument` makes in a frame is of the frame's classes: its object is
     made before the doctype is moved in, whose object would link it to the main window's.
   - A frame loads an XML file (`application/xml`, `text/xml`, `application/xhtml+xml`, `*+xml`,
     and XML `blob:` URLs) with the XML parser (`XMLDocument`), decoding by BOM, HTTP `charset`,
     XML declaration or UTF-8, running HTML/SVG `<script>` elements outside `<template>` in tree
     order through `FrameParse`, and falling back to `<parsererror>` when malformed.
   - `responseXML` carries its final response URL (`URL`, `documentURI`, `baseURI` with HTML
     `<base>` elements, `domain`), `lastModified` (from `Last-Modified` or current local time),
     `all` (`HTMLAllCollection`), and cookie-averse `cookie` (`""`, writes ignored).
   - Left: `XMLSerializer` writes an element of an HTML document with no `xmlns`, where Chromium
     says the HTML namespace.
8. **Workers.** Done:
   - A page's `Worker` fetches its `http(s)` script through the page's loader: the worker host
     is set when a load starts, not only at `install`. A redirected entry script updates the
     worker's address (`location.href`, relative resolution and `Referer`).
   - A worker's global object is a `DedicatedWorkerGlobalScope` (and `WorkerGlobalScope`,
     `EventTarget`), with a `location` (`WorkerLocation`) of its address
     (`src/worker/scope.rs`). `importScripts()` refuses module workers (`TypeError`), resolves
     its addresses against the worker's address (`SyntaxError` for an invalid one), reads `data:`
     and shared `blob:` URLs in place, fetches classic `http(s):` scripts `no-cors` (allowing
     cross-origin URLs and redirects when the worker has outbound network permission; never
     reading `file:`), and runs them in order (`NetworkError` for one that cannot be had).
   - The kernel runs what the host gives every worker's realm on the worker's thread before its
     script (`Runtime::set_worker_setup`); the DOM gives its workers a state as a document's
     without a document (`crate::worker`): the worker's address is its URL, origin and
     referrer. There, `XMLHttpRequest` and its classes are the window's, with no `responseXML`;
     `responseType = "document"` is ignored, and a synchronous request may have a timeout and
     a response type. The worker's `fetch` and `Request` are the page's: they resolve against
     the worker's address and go out from its origin under the same-origin policy.
   - `CookieJar` is `Send + Sync` (`Arc<dyn CookieJar>`) and inherited by workers (and nested
     workers), so a browser worker's requests share the page's cookie store. `BlobStore` is
     likewise shared across the page and its workers.
   - The browser grants a page's workers the network its page has (`set_worker_permissions`);
     Electron's workers intentionally stay without direct outbound network permissions until
     wired through `RendererNet` (`webRequest`, custom protocols, session cookies).

Left for good, or for other plans:

- `send-authentication-cors-setrequestheader-no-cred` expects `error` from a synchronous
  request, which throws instead, as the standard and Chromium have it.
- `sync-xhr-supported-by-permissions-policy` and `xmlhttprequest-sync-default-permissions-
  policy` are tentative tests of `document.permissionsPolicy`.
- `idlharness` needs `interfaces/` in the sparse checkout; it is added once the interfaces
  are done.
- `xhr/send-redirect` reads another response's headers now and then, on every runner.

Each step is measured on the `xhr` and `cors` sets (the `frames` and `messages` sets too for
a change to the DOM's events or documents) against the latest baseline, and kept only if
nothing is lost.

## Left out

- Upload progress finer than the whole body: the request body goes in one write, so `upload`
  hears one `progress` at its end.
