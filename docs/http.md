# HTTP: a network service for the browser

Status: 2026-12-09. Steps 1–6 merged.

## Where we are

A page's requests go out through the runtime's `fetch` (`src/network/fetch.rs`): its own `fetch`
and `XMLHttpRequest`, and also the DOM's own loads of the document, scripts, sheets, images, fonts,
frames, media and worker scripts (`crates/verve-dom/src/load/net.rs` `through_fetch`). `fetch`
sends each hop with the realm's `http.request` or `https.request`, which is Node's HTTP/1.1 client
over the realm's reactor (`src/network/reactor.rs`). That is one mio thread per realm, with rustls
on it and a new `ClientConfig` for every connection. The keep-alive pool is the realm's
`__fetchAgent`: idle for 4 s, with no limit per host (`src/network/fetch/agent.rs`). A navigation
makes a new realm and starts with no connection. Two tabs on one site share none, and neither do a
page and its workers. Only WebSocket opens connections another way (`src/network/websocket.rs`).

Measured on 2026-12-08. The Verve runs are headless `TabSession` loads; Chrome 143 was driven
through CDP for comparison, with each run cold. This machine reaches foreign sites through a local
HTTP proxy at `127.0.0.1:7890`, the way many users in China do.

| en.wikipedia.org/wiki/Rust_(programming_language) | Chrome (HTTP/2) | Chrome (`--disable-http2`) | Verve |
|---|---|---|---|
| load | 2.9–5.0 s | 6.1 s | 4.6–13 s |
| first paint | 1.6–2.6 s | 3.7 s | 8.2 s |
| connections that carried a request | 4 | 16 | 47 |

Chrome also opened 9 connections it never used: preconnects. It has two HTTP/2 connections to
en.wikipedia.org, one for requests with credentials and one for requests without, because Chromium
keeps those apart.

- **A new connection is expensive.** Through the proxy, a new TLS connection waits 0.7–0.9 s for
  the server's first byte. A request on a kept connection waits 0.22–0.28 s.
- **Many new connections at once stall.** Some of them stall about 5 s inside the proxy. Chrome
  over HTTP/1.1 meets the same stalls (5 of its 16 connections). Over HTTP/2 it rarely opens
  enough connections to meet them.
- **A request is bound to the connection opened for it.** `ClientRequest` takes its socket when it
  is made (`src/network/http.rs`). On Wikipedia, a render-blocking stylesheet got a connection that
  stalled while the document's own connection sat idle. First paint waited out the 5 s
  `BLOCKING_SHEET_TIMEOUT` (`crates/verve-browser/src/page_guest.rs`). Chrome binds a request to
  whichever connection of its origin is ready first; this is called late binding.
- **No limit per host.** Verve held 24 connections to en.wikipedia.org and 22 to
  thumb.wikimedia.org at once, and made 65 TLS handshakes for bilibili's home page.
- **Nothing is cached.** Every navigation fetches every script, sheet and image again; bilibili's
  app bundle alone is 1.7 MB. Request.`cache` is parsed (`src/fetch.rs`) and then dropped.

The measuring tools live outside the repository, in `E:\verve-test\mem-ab\`:
- `loadprobe.rs` reports when the display list reaches 50% and 90% of its items, when load ends,
  and the CPU used;
- `connlog.py` is a logging CONNECT proxy chained to the system proxy, and `connreport.py` reads
  its log;
- `chrome-load.mjs` times the same pages in Chrome.

## What changes

The browser gets a network service, `crates/verve-net`: one per process, on threads of its own,
owning every connection its pages use. A realm keeps everything the Fetch standard puts above the
network:
- CORS and preflights;
- cookies, `Referer`, and 401 credentials;
- redirects;
- content decoding;
- the host's `BrowserNet` gates;
- outbound permissions.

For each hop, the realm hands the service the request it would have written to a socket, and reads
back a response head and a body stream. The service decides how the bytes travel:
- **Shared pool.** One pool per (scheme, host, port, route, credentials), shared by every tab,
  frame and worker, and kept across navigations.
- **Late binding.** A request takes the first connection of its pool that becomes free, whether a
  new one or a released one. It never waits for one particular connection.
- **Connection limits.** At most six HTTP/1.1 connections per pool, as browsers keep, and 256 in
  all. One HTTP/2 connection carries every request of its pool (step 4).
- **TLS.** rustls with one shared `ClientConfig`, so sessions resume, and the roots the kernel
  uses (webpki-roots and the system's). ALPN offers `http/1.1`, plus `h2` from step 4.
- **Proxies.** The route the realm resolved: direct, or through an HTTP proxy, as a `CONNECT`
  tunnel for `https:` or an absolute-form request for `http:`.
- **An HTTP cache** (RFC 9111), in memory and on disk, that honours the request's cache mode
  (step 5).

Node's `http`, `https` and `fetch`, Electron, WebSocket, and any realm whose embedder installs no
transport work exactly as they do now.

## Step 1: the kernel's transport seam (`src/`)

A realm may be given a transport (`Runtime::set_transport`). With one set, `fetch` sends every
`http:` and `https:` hop through it instead of `http.request`. Everything before the hop and after
the response head is unchanged.

```rust
/// Carries a realm's HTTP hops in place of its own sockets. Called on the realm's thread.
pub trait Transport: Send + Sync {
    /// Sends `request`. The answer comes through `reply`, from any thread.
    fn start(&self, request: TransportRequest, reply: TransportReply);
    /// The reader of `id`'s body wants one more chunk (one chunk per pull, as `BrowserNet::pull`).
    fn pull(&self, id: u64);
    /// Nobody wants `id` any more: stop it, and free or close its connection.
    fn cancel(&self, id: u64);
}

pub struct TransportRequest {
    /// A `fresh_id()` taken for this hop, so a synchronous request's wait hears it.
    pub id: u64,
    pub method: String,
    pub url: url::Url,
    /// The headers as `wire_list` finished them, in order and spelled as sent. The transport adds
    /// only `Host` (or `:authority`), `Connection` and the framing.
    pub headers: Vec<(String, String)>,
    /// Read whole, as today.
    pub body: Option<Vec<u8>>,
    /// Direct, or through an HTTP proxy: `Proxy { host, port, authorization }`. Resolved by the
    /// realm from `BrowserNet::proxy` or its proxy configuration, as `set_route` and
    /// `http.rs route` do today (`NO_PROXY`, and `fetch`'s fallback to `HTTP_PROXY` for `https:`).
    pub route: TransportRoute,
    /// A web page's realm: responses are read as browsers read them (`insecureHTTPParser` today).
    pub lenient: bool,
    /// Whether the request carries credentials (`Hop::credentials`); the pool keeps the two apart.
    pub credentials: bool,
    /// The Request's `cache` mode, carried from `src/fetch.rs` (it is dropped today).
    pub cache: CacheMode,
}

/// `Send`. It queues on the realm's inbox and rings the realm's wake slot.
impl TransportReply {
    /// One final head. Informational responses (1xx) are not passed on.
    pub fn head(&self, status: u16, reason: String, headers: Vec<(String, String)>);
    pub fn chunk(&self, bytes: Vec<u8>);
    pub fn end(self);
    /// `code` is the Node-style code the realm path gives today (`ECONNREFUSED`, `ENOTFOUND`,
    /// `ECONNRESET`, `ETIMEDOUT`, a TLS one…), which becomes `fetch`'s `cause` as it is now.
    pub fn fail(self, code: &str, message: String);
}
// Dropped without `end` or `fail`: the request fails with `ECONNRESET`.
```

- **Delivery.** The reply reuses `browser_net`'s `Inbox`, its tickets and its delivery on the
  beat (`browser_net::deliver`, and `deliver_after` inside a `Focus`). A synchronous
  `XMLHttpRequest` therefore completes through a transport with no further work. The wake must be
  the realm's slot (`realm_waker`), never the host's own closure, or a `Focus` naps 50 ms per step.
- **Routing what arrives.** `hear()` sends a transport ticket to its fetch and hop, in place of
  `custom::heard`:
  - **Head:** what `on_response` does (preflight, `gate::ask_response`, `proceed`).
  - **Chunk:** `on_body_data`.
  - **End:** `on_body_end`.
  - **Fail:** `on_request_error` before the head, `on_body_error` after it.
- **Response source.** The response's source becomes an abstraction with two kinds: the Node
  message, and the transport. The fetch uses the message in a few ways, and each maps to the
  transport:

  | The fetch does | With a transport |
  |---|---|
  | `drain`, `destroy` | `cancel` |
  | `pause` | stop pulling |
  | `resume`/`pull_body` | `pull` |
  | `teardown` | `cancel` |
  | `reusedSocket` and `agent::retry` | not used: the transport retries a request that a reused connection dropped before any answer itself, once |

- **Workers.** A worker realm uses its page's transport: `Grant` gets the field.
- **Host mapping.** `map_host` gets a public lookup (`verve::mapped_host`), so the service can
  honour what `verve-wpt` maps.
- **Request cache mode.** `cache` travels in `Outgoing`, `InternalFetch` and `Hop`, and nothing
  reads it yet. Without a transport, nothing at all changes.
- **Tests** (`tests/`) drive `fetch` through a transport written for them. It answers in a thread
  of its own from a loopback server, or from canned responses, and checks:
  - CORS and a preflight, cookies stored and sent, and a redirect chain;
  - gzip and br decoding;
  - abort before and after the head, `cancel` when a body is dropped, and one chunk per pull;
  - a synchronous XHR and a worker's fetch;
  - the failure codes.

### Where step 1 left it

Step 1 is on `http/1-transport-seam`. `Runtime::set_transport` takes an `Arc<dyn Transport>`; the
new module `src/transport.rs` holds the trait, `TransportRequest`, `TransportRoute` and
`TransportReply`, and `src/network/fetch/flight.rs` is the realm's side of one hop out on a
transport. A realm with no transport runs the code it ran before, except for the refactor named
below.

**How it is built.**
- **Hops.** `dispatch` asks `flight::transport_for` first. An `http:` or `https:` hop with a
  transport takes `fresh_id()` as its id, resets the fetch's message, puts a `Flight` in the
  realm's `flights` map (rooted, as `custom::Custom` is) and calls `Transport::start`. Every hop
  has an id of its own: a redirect's next hop and a preflight too.
- **Answers.** `TransportReply` pushes onto the realm's `Inbox` through its `WakeSlot`, so the
  beat and a `Focus` hear it as they hear a `Responder`. `Inbound` gained `Broke { code, message }`
  for `fail` and for a reply dropped unanswered (`ECONNRESET`, "socket hang up"); `Fail` stays
  what a host's `Responder` sends. `hear()` hands a ticket to `Flight::heard` when a flight owns
  it, else to `custom::heard`, which drops what it does not know.
- **The response source.** `on_response`'s work is split into `Source`
  (`src/network/fetch/source.rs`: `Message` or `Transport(id)`), `answered` (the head's
  preflight, gate and `proceed`), `feed` (decode and enqueue one chunk) and `body_end`. The Node
  path calls the same functions, so this part of the diff touches code both paths run.
- **After the head.** What the transport says of the body before the body has a stream is kept on
  the `Flight` and heard once the response is in its reader's hands (`Source::handed_over`, called
  at the end of `respond`). The host may take its time over the head, and a transport may end a
  request that needs no pull (`Content-Length: 0`, `HEAD`, `204`, `304`) right after its head, so
  an end that came during the decision is not lost. An end with no head is a hang-up: the fetch
  fails as the Node path does when the server closes the connection unanswered, `ECONNRESET`
  with "socket hang up". The `Transport` documentation states what a transport may say, and when.
- **Pulling.** `Hop::paused` means "the stream will want the next chunk". A chunk sets it before
  `feed` enqueues, so a pending read's pull inside `feed` asks for the next chunk at once, and
  `pull_body` asks the transport only when the flag is set. A chunk that decodes to nothing asks
  again by itself. There is never more than one pull out.
- **Cancelling.** `Source::drain` is `cancel` on a transport: a redirect, a preflight, a `204`
  or `HEAD` answer, a stale hop. `teardown` cancels a hop still out. An end or a failure removes
  the flight first, so the realm never cancels what the transport finished. A realm that goes
  away (`Runtime`'s `Drop`, which a worker's realm reaches when its thread ends, and the realm
  that fetches a remote worker script) cancels each hop it still has out
  (`flight::cancel_all`); a hop a transport keeps busy would hold one of its pool's connections
  until the server closed it.
- **Route.** `chosen_route` (what `set_route` does) picks the host's `BrowserNet::proxy`;
  `Route::Realm` resolves the realm's `ProxyEnv` with `proxy::Config::route(https, true, ...)`,
  so `NO_PROXY` and the `https:` fallback to `HTTP_PROXY` match the `fetch` path. A proxy the
  realm cannot use fails the fetch with `ERR_PROXY_INVALID_CONFIG`, before the transport. A
  proxy the host names is held to the realm's own sockets' rule (`reactor.rs`, `ConnectVia`): it
  must be one the embedder configured, or have an outbound rule of its own, else the fetch fails
  with `EACCES` ("connect EACCES") and the transport is not asked.
- **Headers.** The headers go to the transport as `http.request` would have been given them: a
  name the host's `before_send` adds a second time is one header, at the place of its first, with
  the value of its last (`agent::merged`).
- **Workers.** `Grant` carries the transport, for the worker's realm and for the realm that
  fetches a remote worker script.
- **Tests.** `tests/support/transport.rs` is a canned transport on a thread of its own; its log
  counts `pull`s, `double pull`s and `cancel`s. `tests/transport.rs` drives the realm through it
  and `crates/verve-dom/tests/transport.rs` drives a page (a synchronous XHR, the document's
  loads, a worker). Nothing opens a socket but the one test of a realm with no transport, which
  stays on the loopback.

**Where it differs from the sketch.**
- `TransportRequest` is `Clone` and `Debug` and `TransportRoute` is `PartialEq`, for the tests.
- `CacheMode` is in `fetch::wire` and re-exported as `verve::transport::CacheMode`. It travels in
  `Outgoing` and `Hop`; `InternalFetch` has no `cache`, because a host's own fetch has no
  `Request` to read it from, and its hops go out with `Default`.
- `mapped_host` answers `Option<IpAddr>`, as the table has one address for each domain. The
  rename touched `src/network/proxy.rs` by one token.
- The `url` of a request has no fragment, and no credentials: `fetch` takes them out of each hop's
  address (`auth::of_url`) and sends them as `Authorization`. `headers` has a `host` only when
  the caller set one.
- `Transport::cancel` may reach a transport after it finished the request, when the realm had not
  heard the end yet. A transport ignores it; the canned one logs `cancel after the end`.
- `Inbound::Fail` carries a host's `NetError`, not a Node code, so `Inbound::Broke` is new.
- A `Transport` is called from the threads of the realms that use it, not from one: a page's, and
  each of its workers'. Its documentation says so.
- The `cause` of a failure a transport reports is an error with the `code` and the `message` it
  gave. The Node path's errors also have `errno`, `syscall`, `address` and `port`; a transport
  does not give them, and nothing in the realm reads them.

**What step 1 did not do.**
- No `agent::retry`. A transport retries a request that a reused connection dropped before any
  answer, once, as the table says.
- No `ERR_PROXY_TUNNEL` to `UND_ERR_ABORTED` wrapping on the transport path: a proxy's refusal
  reaches the page as the code the transport gives.
- A response the fetch does not read (a redirect's, a preflight's) is cancelled, not drained into
  the pool as the Node path does with `agent`'s sockets. The transport decides whether to close
  the connection or to read the rest of a small body and keep it.
- `cache` is carried and heeded nowhere.
- Hops of other schemes (`data:`, `blob:`, `file:`, the host's custom schemes), WebSocket and
  Node's own `http` and `https` do not use the transport.

**Known issues and open questions.**
- The tests were written by an agent that does not run `cargo test`; the coordinator ran them,
  with the review's fixes (below): all 35 of `tests/transport.rs` (four runs) and 4 of
  `crates/verve-dom/tests/transport.rs` pass, as do the paths the refactor touches
  (`fetch_network`, `browser_net`, `fetch`, `worker`, `network`, `proxy`, `network::fetch`, and
  verve-dom's `cors` and `xhr`). Two of the first tests read `result` before their loops had
  filled it, and were fixed.
- A response whose body nobody reads, nor cancels, keeps its flight, and so the fetch, rooted
  until the transport ends it or its realm goes away. The Node path holds the message the same
  way. An idle timeout in the transport bounds it; the realm does not yet cancel a body whose
  `Response` is collected.
- `cargo clippy -p verve --all-targets -- -D warnings` stops on three lints in files this step
  does not touch, with this toolchain (1.95): `type_complexity` in `src/blob.rs:17` and
  `src/network/http/parser.rs:326`, and `double_ended_iterator_last` in
  `src/network/fetch/referrer.rs:40`. With those allowed it is clean.
- A synchronous `XMLHttpRequest` in a document cannot set a `timeout`, so the transport's wait
  for a hop that never answers has no test there; a worker's synchronous request can, and has
  none yet.

**What the review changed.**
- An end that came while the host was deciding about the head was lost, and the body never ended.
  The flight now keeps what the transport says after the head until the response has a reader
  (see "After the head"); an end with no head fails the fetch. Tests: an end or a failure that
  needs no pull, under a host that decides late, and without a host; an end with no head.
- The headers a transport gets are the ones `http.request` would send, a repeated name merged
  (`agent::merged`). A test compares them with what the realm's own client writes to a loopback
  server.
- A realm that goes away cancels the hops it has out. Tests: a page realm that is dropped, and a
  worker that is terminated.
- A proxy the host names is checked against the permissions as the reactor checks it. Test: the
  refused, the ruled and the configured cases.
- The transport's contract says what it may say and when, and that it is called from several
  threads. The public items have documentation.
- The tests that asserted an absence (no pull after a cancel, no cancel after an end) now run
  the realm on, and wait for the transport's thread to handle what it was sent, before they count.

## Step 2: `crates/verve-net`, HTTP/1.1

The service on its own. It has no dependency on the realm, and its tests run against loopback
servers. It runs on a multi-threaded tokio runtime with two workers named `verve-net-{n}`, with
`tokio-rustls` over rustls built with `ring`, as the kernel's is.

- **API.** It mirrors the transport, so that step 3 is glue:
  - `NetService::new(NetConfig)`, then `start(Request, Box<dyn Sink>)`, `pull(id)`, `cancel(id)`;
  - `Request` has the fields of `TransportRequest`, and `Sink` has the four calls of
    `TransportReply`.
- **Config.**
  - `NetConfig.resolve` is an optional host-mapping function, which step 3 points at
    `verve::mapped_host`. Otherwise names go to the system resolver on a blocking thread.
  - `extra_roots` is for tests.
- **Pool.** Keyed by scheme, host, port, route and credentials, with late binding:
  - A request with no free connection waits in its pool's queue. If the pool has fewer than six
    connections open or opening, it starts a connect job that is not bound to any request.
  - A connection that comes up, or is released with keep-alive, takes the oldest waiting request;
    with none waiting, it idles.
  - A failed connect job fails the oldest waiting request, and starts another connect job if
    requests still wait and nothing is opening.
  - An idle connection is closed after 300 s when it has served a request, and after 10 s when
    it never has (as Chromium does).
- **Requests.**
  - The service writes the request line, `Host`, `Connection: keep-alive` and the request's own
    headers exactly as given.
  - It reads responses with the kernel's HTTP/1 parser, `lenient` for web pages. The parser
    (`src/network/http/parser.rs`, which needs only `httparse`) moves into a crate of its own,
    `crates/verve-http1`, that both the kernel and the service use. This is a pure move, so the
    service's builds and tests do not compile the kernel.
  - Bodies follow chunked, `Content-Length`, close-delimited and `HEAD` framing.
  - 1xx heads are skipped.
- **A dropped reused connection.** If a reused connection closes or resets before the response
  head, the request is sent once more on another connection.
- **Body flow.** As Chromium's network service fills a page's data pipe, the first 512 KB of a
  body go to the reader as they are read, unasked, and the rest one chunk of up to 64 KB for each
  pull. The service also reads ahead, up to 512 KB it has not handed over, so a response that fits
  frees its connection as soon as it is read. (Step 2 read the socket only for a pull; step 3
  found why that cannot work. See "Where step 3 left it".)
- **Cancel.** A cancelled request whose body is not finished closes its connection.
- **Proxies.** `CONNECT host:port` carrying `Proxy-Authorization` when it is given, then TLS
  inside the tunnel. An `http:` request through a proxy is sent in absolute form.
- **Failures.** Errors become the Node-style codes listed in step 1.
- **Tests** (`crates/verve-net/tests/`) use loopback servers only, bound to `127.0.0.1`, and TLS
  with an `rcgen` certificate. They cover:
  - reuse across requests;
  - late binding: while one connect stalls in a test proxy, a released connection serves the
    waiting request;
  - six per pool;
  - chunked, close-delimited and lenient responses;
  - the retry on a dropped reused connection;
  - backpressure and cancel;
  - a `CONNECT` proxy with authorization;
  - idle expiry;
  - credentials kept apart.

### Where step 2 left it

Built, with clippy at `-D warnings` and the style check clean. All tests pass: `verve-http1` and
`verve-net`'s own, five runs in a row for `verve-net`, and the kernel's tests that read HTTP
through the moved parser. A review against the locked rustls, tokio-rustls and tokio sources found
eight faults, all fixed with a test where one can show them: a TLS connection closed without
`close_notify`, a pool stalled at the process's limit, a sink called after `cancel`, a retry
passed over in a full pool, idle connections that had never carried a request, tokio's task budget
in the idle check, one timeout for every address of a name, and the table entry of a request
removed by id alone.

- **What is there.**
  - `crates/verve-http1` is the parser, moved with no change in behaviour (commit of its own),
    then given doc comments and a name for the one type clippy found too complex. It does not
    take `[lints] workspace = true`: the parser's `step` is far over the 80-line limit, and this
    step does not rewrite it.
  - `crates/verve-net` is about 1,500 lines in `src/`, unit tests included, and depends on nothing
    of the kernel:
    - `service.rs`: `NetService`, `NetConfig`, and the table of requests in flight by id, which
      is how `pull` and `cancel` reach a request from any thread.
    - `pool.rs`: one task that owns every pool, so that the pool's decisions are made in one place
      and in order. Connections are counted by a `Slot` that is dropped with the connection or
      the connect job, which gives the room back at once.
    - `request.rs`: one request's task: take a connection, write, read the head, relay the body
      (by pulls then; pushed and read ahead since step 3).
    - `connect.rs`: name, TCP, `CONNECT` tunnel, TLS. `wire.rs`: the request as bytes, and
      whether a response keeps the connection. `stream.rs`: plain or TLS. `tls.rs`: the shared
      `ClientConfig`. `failure.rs`: Node's codes.
- **The API as built.**
  - `NetService::new(NetConfig)` returns `io::Result`: the runtime may fail to start.
  - `Sink::head` and `chunk` take `&mut self`; `end` and `fail` take `self: Box<Self>`, so the
    last call is the last one by type.
  - `Route` is `Direct` or `Proxy { host, port, authorization }` (the whole `Basic …` value).
    `CacheMode` has the six Fetch modes and is carried, not read.
  - `NetConfig` has `resolve`, `extra_roots` (DER, for tests), `max_per_pool` (6), `max_total`
    (256), `idle_used` (300 s), `idle_unused` (10 s) and `connect_timeout` (30 s for each stage: the
    lookup, each address, and the tunnel with the handshake; it fails with `ETIMEDOUT`).
- **How it differs from the plan above.**
  - A connect job is made for each waiting request that has none under way, not for each
    arrival. A request that a released connection serves first leaves no job idle behind it.
  - A connection taken from the idle list counts as reused, whether or not it carried a request
    (Chromium's rule): one dropped before any answer sends its request again, once, whatever the
    method, as Chromium does. The retry takes only a connection that has just come up, never one
    from the list, so it cannot meet a second stale one. In a full pool the requests behind a
    retry no connect job will reach do not take the idle connection; it is closed for a new one.
  - A cancelled request is dropped where it stands: its sink gets no call, not an error. The
    realm side must not turn that into one (`TransportReply`'s drop-as-`ECONNRESET` is for a
    request nobody cancelled).
  - A pull before the head counts for the first chunk. A response that the parser can finish
    from what it holds (a body of known length, `HEAD`, 204, 304) ends with no further pull.
  - A refused tunnel fails with `ERR_PROXY_TUNNEL`; the status is in the message
    (`… through the proxy: HTTP/1.1 407 …`), so step 3 reads it from there if `fetch`'s cause
    needs it as a field.
  - `resolve` is asked for the proxy's host too, as `map_host` answers any connect.
  - The threads are named by a counter, `verve-net-0`, `-1`, …; tokio gives the same names to its
    blocking threads (the system resolver's), so the counter passes 1.
- **Not done.**
  - No happy eyeballs: a name's addresses are tried one after another, each within its own
    connect timeout.
  - No timeout on a response head, and no use of a server's `Keep-Alive: timeout`.
  - A request whose server answers before it has read the body (a 413 on an upload) fails on the
    write rather than reading the answer.
  - A `101` response fails: WebSocket does not go through the service.
  - `DEPTH_ZERO_SELF_SIGNED_CERT` is not told from `UNABLE_TO_VERIFY_LEAF_SIGNATURE` (the kernel
    reads the certificate with `x509-parser` for it).
  - No client certificates, no SOCKS, no `Expect: 100-continue`.
- **Check before relying on it.** The idle check (`Stream::is_open`) polls an idle connection
  once with a waker that does nothing, outside tokio's task budget: rustls reads a TLS 1.3
  session ticket there as it must, and only an end of stream or unexpected data says no. If TLS
  connections turn out to be discarded when they should be reused, that is the place.
- **Where step 4 goes.**
  - `tls.rs` offers `h2` next to `http/1.1`, and `Dialer::handshake` is where the protocol the
    server chose is read and kept with the stream.
  - `pool.rs`: `Connection` is exclusive today. An `h2` connection is one object per pool that
    requests take streams of; `Idle`, `Pool::dispatch` and `wants_connection` are the three places
    that count whole connections. For a pool whose protocol is not known yet, `wants_connection`
    allows one connect under way and the rest wait for it.
  - `request.rs`: `answer` is the HTTP/1 exchange; an `h2` request gets an exchange of its own
    behind `exchange`'s loop, with the same `Sink` and pull credit.
- **Tests to run.** `cargo test -p verve-http1`, `cargo test -p verve-net` (the unit tests in
  `wire` and `failure`, and `exchange`, `backpressure`, `pool` and `tls` under `tests/`), and
  the kernel's tests that read HTTP through the moved parser: `network`, `fetch_network`,
  `proxy` and `fetch`.

## Step 3: the browser uses it

- **Install.** verve-browser makes one `NetService` per process and installs it as the transport
  of every tab realm, its frames and its workers (`build_sandbox_runtime`). `verve-wpt` does the
  same, with `resolve` pointed at `verve::mapped_host`.
- **WPT.** No losses on the `cors`, `xhr`, `loads` and `frames` sets against the baselines in
  `wpt-results/`. Every loss is checked alone on both runners before it counts.
- **Load measurements**, through `connlog.py`:
  - Wikipedia uses at most six connections per host;
  - a waiting stylesheet takes the document's connection once it is free;
  - a second page of the same site in the same tab opens no new connection;
  - first paint no longer waits out `BLOCKING_SHEET_TIMEOUT`.

### Where step 3 left it

Built, with clippy at `-D warnings` and the style check clean. Tests run, one crate at a time, all
passing:
- `verve-http1`;
- `verve-net`: every test, the new ones in `backpressure` and `exchange` included;
- the kernel's `transport` (38) and `verve-dom`'s `transport` (6);
- the kernel's `network`, `fetch_network`, `proxy` and `fetch`, which read HTTP through the
  parser.

- **What is there.**
  - `crates/verve-browser/src/net.rs` holds one `NetService` for the process, started on first use
    with `resolve` pointed at `verve::mapped_host`.
  - `build_sandbox_runtime` installs it in every tab, frame and worker realm. `verve-wpt` builds
    its tabs the same way, so it uses it too.
  - `VERVE_NET_SERVICE=0` leaves the tabs on their realm's own client, for A/B runs with one
    binary.
  - `verve-wpt` grows by 0.55 MB.
- **What the browser found, and what changed for it.** Each fix has a test that fails without it.
  - *A body read only on a pull deadlocks a synchronous request.*
    - WPT `xhr/responsetype.any.js` sends about twenty asynchronous requests to `/`, finishes
      some of them at `HEADERS_RECEIVED` without reading, then sends a synchronous one to the
      same origin.
    - The unread bodies held all six connections, and the page, waiting in its nested beat,
      never pulled. Every later test in that process timed out.
    - The service now reads a body ahead of its reader, up to 512 KB it has not handed over. A
      response that fits frees its connection as soon as it is read.
  - *One pull for every chunk costs a busy page a turn per response.*
    - The first chunk of every response waited for the page to come back and pull.
    - The first 512 KB of a body now go to the reader as they are read, as Chromium's network
      service fills a page's data pipe. The pieces of one read are joined into chunks of up to
      64 KB, and past the first 512 KB a chunk comes for each pull.
    - The kernel's `Transport` contract now allows chunks before a pull: the realm already
      queued them in the body's stream, and held them while the host decided about the head.
  - *Junk before a status line.*
    - wptserve writes a body after a `304`. When it arrived after the connection had gone back
      to the pool, the next response on it began with `TEST`, and `xhr/send-redirect.htm` lost
      its `399` case.
    - A lenient parser now passes over up to four bytes before `HTTP`, as Chromium's
      `HttpUtil::LocateStartOfStatusLine` does. This applies to the realm's own client too.
- **WPT**, against the runner of steps 1 and 2 (`*-http12`). Each difference was run alone on
  both runners, twice:

  | set | step 3 | steps 1–2 | difference |
  |---|---|---|---|
  | `xhr` | 1816/1826 | 1816/1826 | none |
  | `cors` | 6424/6827 | 6508/6827 | -84: `fetch/api/request/request-bad-port.any.html` |
  | `loads` | 2417/3773 | 2414/3773 | +3: `module/crossorigin.html`, which varies from run to run |
  | `frames` | 371396/375278 | 371405/375278 | -9: `Document.currentScript.html` -11, `module/crossorigin.html` +2 |

  - The `request-bad-port` loss is not a real one: the test is 0/84 on both runners when run
    alone, and passes or fails in full runs by chance.
  - `Document.currentScript.html` is not a real loss either. It loads
    `http://some.nonexistant.test/fail`, and on this machine the proxy's fake-IP DNS gives that
    name an address. The connection to it hangs for 12.7 s, longer than the test's 10 s. Both
    runners score 5/18 or 16/18 depending on how long that takes.
- **Load measurements**, made 2026-12-09:
  - Setup: through `connlog.py` and the local proxy, a new process for every run, three runs
    for each of the realm's own client and the service, the two alternating.
  - Medians:

    | page | first 50% of items | `load` | connections |
    |---|---|---|---|
    | Wikipedia, Rust article | 3.6 s → 3.2 s | 10.4 s → 6.4 s | 37–40 → 13, at most 6 per host |
    | MDN, JavaScript | 6.9 s → 2.7 s | 9.2 s → 5.3 s | 25–44 → 7 |
    | bilibili home | 1.34–1.48 s → 1.28–1.29 s to 471 items | 5.2 s → 7.1 s | 55–64 → 34–39 |

  - The proxy was slower on 2026-12-09 than on 2026-12-08, so compare these numbers with each
    other, not with the measurements of 2026-12-08.
  - Bilibili's `visual50` cannot be compared as measured:
    - Through the service the page ends with about 1,400 display items, against 942: it loads
      24 more images, its banner among them.
    - `loadprobe`'s new `LOADPROBE_ITEMS` gives the time to fixed counts instead: 471 and 848
      items come as soon or a little sooner through the service.
    - Its `load` is later because its 0.8–1 MB banner PNGs wait their turn on six HTTP/1.1
      connections to `i0.hdslb.com`. Step 4 fixes that.
  - The blocking stylesheet of bilibili arrives in 180 ms, so first paint waits for no
    timeout.
  - Wikipedia opened twice in one process:
    - The second load opens no connection: 13 in all, against 89 on the realm's own client.
    - It reaches half of its items in 1.8 s, against 3.1 s for the first.
- **Not done.**
  - Six bodies over 1 MB that a page does not read, on one origin, with a synchronous request
    to it, still deadlock. Chromium can too, in principle.
  - A tab closed while its synchronous request waits never drops its realm, so its requests
    are not cancelled. The wait has its `timeout`, if the page set one, and nothing else.
  - Past the first 512 KB of a body, each 64 KB chunk takes a turn of the page.
- **Where step 4 goes.** `request.rs`'s `Body` holds the push, read-ahead and credit logic. An
  `h2` exchange can use it unchanged and let `READ_AHEAD` set its stream's flow-control window.

## Step 4: HTTP/2

- **ALPN and connections.** ALPN offers `h2`. An `h2` connection, through the `h2` crate, carries
  every request of its pool, and a pool's waiting requests take streams up to the server's
  `MAX_CONCURRENT_STREAMS`. While a pool's first connection is still negotiating, its other
  requests wait for it and do not open more connections.
- **Headers.** They are sent lower-cased, without connection-specific headers (`Connection`,
  `Keep-Alive`, `Proxy-Connection`, `Transfer-Encoding`, `Upgrade`), and with `:authority` in
  place of `Host`.
- **Flow control.** Windows are released as the reader pulls, with a large connection window like
  Chromium's (15 MB per session, 6 MB per stream).
- **Errors.** After a `GOAWAY`, streams the server did not process are retried on a new
  connection. A `RST_STREAM` fails only its own request.
- **Tests.** An `h2` server from the same crate, over loopback TLS: multiplexing, flow control
  with a slow reader, `GOAWAY` retry, and a mixed pool that falls back to `http/1.1`.
- **Measurements.** Wikipedia and GitHub through the proxy. WPT runs `wpt serve --no-h2` and is
  not affected.

### Where step 4 left it

Built, with clippy at `-D warnings` and the style check clean. All of `verve-net`'s tests pass,
three runs in a row. Among them:
- `tests/http2.rs`: 13 tests against an `h2` server over loopback TLS (`tests/support/h2server.rs`,
  from the same crate), covering:
  - streams on one connection;
  - requests made before the first connection is up;
  - `GOAWAY` and its retry;
  - a reset stream, a refused stream, and `MAX_CONCURRENT_STREAMS`;
  - a body nobody reads, held to its stream window;
  - a cancelled request;
  - the head as sent;
  - an idle session that expires;
  - an origin that speaks only HTTP/1.1;
  - a first connection that stalls in its proxy.
- `http2.rs`'s own unit tests, on the head.

- **What is there.**
  - `tls.rs` offers `h2` before `http/1.1` in ALPN.
  - A connection that comes up as `h2` becomes its pool's session (`http2.rs`, through the `h2`
    crate 0.4). Every request of the pool takes a stream on it, and `h2` queues those past the
    server's `MAX_CONCURRENT_STREAMS`. A second session that comes up for the pool is closed, and
    the pool's other connects are aborted.
  - The session's windows are Chromium's: 6 MB for each stream, 15 MB for the connection, and a
    256 KB header list. Push is off.
  - A body goes through the same `Body` as an HTTP/1.1 one: the first 512 KB are pushed, and the
    read ahead is 512 KB. The service releases a stream's window as it takes the data in, so an
    unread body holds at most its 6 MB window, plus the 512 KB read ahead.
  - A session left idle expires as a connection does (300 s once used, 10 s before), and it
    counts in the pool's six and the service's 256.
- **Changes from the plan.**
  - *The pool's other requests wait 300 ms, not until the first connection is up.*
    - The A/B showed `github.githubassets.com` given twelve connections on first contact, six
      for each of its two pools, with one of each carrying requests.
    - A secure pool whose origin is not known to speak only HTTP/1.1 now opens one connection.
      Its other requests wait for that connection up to `NetConfig::session_wait`, 300 ms, as in
      Chromium's `kHTTP2ThrottleMs`. After the wait they open their own connections, as they
      would if the first stalled in its proxy.
    - An origin known to speak only HTTP/1.1 is not held.
  - *A refused stream is retried.* A `RST_STREAM` with `REFUSED_STREAM`, which a server sends
    for a stream it did not process, is sent once more, like a stream past a `GOAWAY`. It goes on
    the same session if that is still usable.
  - An I/O error or a `GOAWAY` on a session already used fails the request in the same way
    (`Attempt::Lost`). The request is then sent once more on a fresh connection, as an HTTP/1.1
    request on a reused connection is, and as Chromium's `ShouldResendRequest` does for a reused
    session.
  - Any other `RST_STREAM` fails only its own request, with `ERR_HTTP2_STREAM_ERROR`. A
    `GOAWAY` with an error fails with `ERR_HTTP2_SESSION_ERROR`.
- **WPT**, against step 3's runner (`*-http3d`). `wpt serve --no-h2` speaks HTTP/1.1 only, so
  this checks that nothing else changed:

  | set | step 4 | step 3 | difference |
  |---|---|---|---|
  | `xhr` | 1816/1826 | 1816/1826 | none |
  | `cors` | 6508/6827 | 6424/6827 | +84: `request-bad-port.any.html`, which passes or fails by chance |
  | `loads` | 2416/3773 | 2417/3773 | -1: `module/crossorigin.html` |
  | `frames` | 371406/375278 | 371396/375278 | +10; -1 in `module/crossorigin.html` |

  Run alone twice on each runner, `module/crossorigin.html` scores 3/8 or 4/8 on both.
- **Load measurements**, made 2026-12-09. Same setup as step 3: three runs each of the step-3
  probe and the step-4 probe, alternating, through `connlog.py` and the local proxy. Medians:

  | page | first 50% of items | `load` | connections |
  |---|---|---|---|
  | Wikipedia, Rust article | 1.93 s → 1.48 s | 3.17 s → 2.58 s | 13 → 8 |
  | MDN, JavaScript | 1.65 s → 0.99 s | 2.26 s → 1.14 s | 7 → 2 |
  | GitHub, `rust-lang/rust` | 3.38 s → 3.01 s | 4.64 s → 4.09 s | 18–19 → 15–16 |
  | bilibili home, 848 items | 5.06 s → 5.26 s | 6.97 s → 7.10 s | 33–38 → 14–23 |

  - Bilibili is even. An earlier A/B the same day, without the 300 ms wait, had it 0.4 s
    faster, so the difference is within its spread. Its two pools for each host, with and
    without credentials, each take an `h2` session.
  - GitHub's assets host still opens twelve connections. Its CONNECT through the proxy takes
    more than 300 ms, so the waiting requests open their own; the ten not used carry only the
    proxy's reply before they are aborted. `github.com` itself went from four connections to
    one.
- **Not done.**
  - No connection coalescing: a host whose certificate the session of another host covers, at
    the same address, still opens its own.
  - A stream reset with `HTTP_1_1_REQUIRED` fails; it is not retried over HTTP/1.1.
  - No `PING` before an idle session is used again. A session the network cut silently is
    found when a stream on it fails, and that request is then sent once more.
  - No stream priorities.
  - Unread bodies hold their stream windows, so about three bodies over 6.5 MB that a page
    does not read use up the 15 MB connection window. The session's other streams then stall,
    a synchronous request among them. Chromium has the same windows.
- **Where step 5 goes.** `request::run` consults the cache before `exchange` and stores what
  `Body::keep` sees, for HTTP/1.1 and `h2` alike. The top-level site comes from the tab.

## Step 5: the HTTP cache

- **Store.** In memory, plus on disk under the browser's profile folder, with size caps and LRU
  eviction.
- **Partition.** Entries are partitioned by the top-level site, as Chromium partitions them; the
  embedder tells the realm its site.
- **Freshness.** From `max-age`, `Expires`, or a heuristic of a tenth of the age since
  `Last-Modified`.
- **Validation.** `If-None-Match` and `If-Modified-Since`; a 304 updates the stored headers.
- **Matching.** `Vary` is honoured. `no-store` and `private` are respected (this is a private
  cache).
- **Cache modes.** `default`, `no-store`, `reload`, `no-cache`, `force-cache` and
  `only-if-cached`.
- **Acceptance.** WPT `fetch/http-cache/`, and the repeat-visit load times.

### Where step 5 left it

Built, with clippy at `-D warnings` clean for `verve-net` and for what changed in `verve-browser`
(`page_guest.rs`'s `publish` was over clippy's line limit before). Tests pass:
- `verve-net`, every test, among them:
  - `tests/cache.rs`, 19 tests: what is stored, freshness, validation and `304`, the six cache
    modes, `Vary`, the partition and credentials, invalidation, the entry limit, the disk cache
    read by a later service, and a response over HTTP/2;
  - the unit tests of `cache/rules.rs` (freshness, age, what may be stored, `Pragma`, a `304`'s
    headers, `Vary`) and `cache/disk.rs` (the file format, eviction, a reopened folder);
- the kernel's `origin` tests, with the new `OriginValue::site`;
- `verve-browser`'s `page_guest` tests (14).

- **What is there.**
  - `crates/verve-net/src/cache/`, a private cache in front of `request::exchange`, for
    HTTP/1.1 and HTTP/2 alike:
    - `rules.rs` holds RFC 9111 as functions of the heads: what may be stored, freshness,
      age, the request's own `Cache-Control`, and how a `304` freshens a stored head.
    - `mod.rs` decides what to do with each request: use the stored response, validate it,
      or go to the network and store the answer. It keeps 64 MB of bodies in memory, at most an
      eighth of that per entry, and drops the least recently used past the limit.
    - `disk.rs`, when `CacheConfig::folder` names a folder, keeps a file for each entry, up to
      512 MB. Each file is written under a temporary name and renamed into place, and the
      folder's index is rebuilt from it on first use.
  - The key is the top-level site, whether the request carries credentials, and the URL without
    its fragment. A response is stored with the request's values of the headers it varies on,
    one variant for each URL.
  - Stored heads lose `Set-Cookie` and the connection's headers. A `304` that validates a stored
    response passes its own `Set-Cookie` on, so the realm still sets it.
  - The bytes of a response that may be stored are kept as `Body::keep` takes them in, up to
    the entry limit. The entry is stored once the response has ended whole.
  - The cache modes follow Fetch's HTTP-network-or-cache fetch:
    - `no-store` and `reload` send `Pragma: no-cache` and `Cache-Control: no-cache`;
    - `no-cache` sends `Cache-Control: max-age=0`;
    - a page's own conditional request counts as `no-store`;
    - `only-if-cached` with nothing stored fails with `ERR_CACHE_MISS`.
  - Following RFC 9111 and the WPT tests:
    - a request's `Cache-Control: only-if-cached` with nothing usable stored is answered `504`;
    - a successful unsafe method drops the stored URL, and its `Location` and
      `Content-Location` on the same origin;
    - a response with `Pragma: no-cache` is validated each time unless it is `immutable`, as
      Chromium and Firefox now do;
    - `public` allows the heuristic freshness for any status.
  - The browser (`crates/verve-browser/src/net.rs`) gives each tab a `Partition`. The tab sets
    it from the URL it loads and the URL it commits. Its transport, which its frames and workers
    share, puts the partition on every request.
- **Changes from the plan.**
  - *No profile folder.* The browser keeps its cookies in memory and has no folder of its own,
    so the cache is in memory unless `VERVE_CACHE_DIR` names a folder. `VERVE_HTTP_CACHE=0`
    turns it off.
  - *The partition is the tab's top-level site.* Frames are not keyed apart from their top-level
    document (Chromium also keys by the frame's site), and a link's navigation request carries
    the site of the document it leaves.
- **WPT**, against step 4's runner (`*-http4`):

  | set | step 5 | step 4 | difference |
  |---|---|---|---|
  | `fetch/http-cache` (new) | 240/280 | 143/280 | +97, no losses |
  | `xhr` | 1816/1826 | 1816/1826 | none |
  | `cors` | 6483/6827 | 6508/6827 | +59, and -84 in `request-bad-port.any.worker.html` |
  | `loads` | 2415/3772 | 2416/3773 | -1: `module/currentScript-null.html` |
  | `frames` | 371405/375278 | 371406/375278 | -1: `module/crossorigin.html` |

  - The `cors` gains:
    - every `request-cache-*` test, in a window and in a worker: `default` 8/8, `force-cache`
      16/16, `only-if-cached` 14/14, `reload` 12/12;
    - `cors/304.htm` 4/4;
    - `basic/conditional-get` 1/1.
  - `request-bad-port` scores 168/168 run alone on both runners.
  - `module/currentScript-null.html` passes or fails by chance on both runners, alone, cache or
    no cache: its inline module's import fails at times with "Failed to fetch dynamically
    imported module". That is a module-loading race in the kernel, left for later.
  - `fetch/http-cache` still fails:
    - `partial` (ranges: none are stored or served from the cache);
    - `no-vary-search` (tentative);
    - `post-patch` (a `POST` response used for a later `GET`);
    - one `vary` test, which wants two variants kept for one URL;
    - `split-cache.html`, which needs popups that are top-level documents of their own.
- **Repeat visits**, measured 2026-12-09. Same setup as steps 3 and 4: through `connlog.py` and
  the local proxy, three rounds, the step-4 probe and the step-5 probe alternating. Each run
  loads the page twice in one process, the second time in a new tab. Medians:

  | page, second visit | first 50% of items | `load` | bytes down, both visits |
  |---|---|---|---|
  | Wikipedia, Rust article | 0.99 s → 0.88 s | 2.10 s → 1.55 s | 189 KB → 71 KB |
  | MDN, JavaScript | 0.55 s → 0.30 s | 0.77 s → 0.36 s | 67 KB → 42 KB |
  | GitHub, `rust-lang/rust` | 0.86 s → 0.63 s | 1.93 s → 1.55 s | 146 KB → 94 KB |
  | bilibili home | 471 items: 0.75 s → 0.64 s | 8.25 s → 7.91 s | 1.79 MB → 0.75 MB |

  - The first visits are even, as they should be: nothing is stored yet.
  - Bilibili's `load` waits on its own scripts and timers more than on the network, so the
    cache moves it little.
- **Not done.**
  - Ranges: a request with `Range` goes to the network, and a `206` is not stored.
  - One variant for each URL.
  - No stale-while-revalidate.
  - The cache does not share one network request between two requests for one URL made at
    once; each goes to the network.
  - Frames are not keyed by their own site.
  - The disk cache's index lives in memory and is rebuilt by listing the folder: thousands of
    entries cost a listing on the first miss.

## Step 6: the document is read as it arrives

The page's own load timelines after step 5 show the delay. Wikipedia's document arrives from
0.69 to 0.95 s, and its first subresource goes out at about 1.1 s. GitHub's arrives from 1.1 to
1.5 s, and its assets connection opens at 1.55 s. `load/net.rs` reads the whole document with
`arrayBuffer()` before the parser sees any of it. The sheets and scripts in `<head>` wait for the
whole page.

- **Head.** For the window's document, `load/net.rs` passes the response's head on at once, then
  reads `response.body` with a reader. Each piece goes to a queue of its own (`Pieces`, by the
  load's token), next to the inbox of whole results. `LoadResult` stays as it is: a `Loader`
  answers whole, and frames, the scripts, the sheets and the rest still read whole.
- **Encoding.** The document commits once its encoding is known, as `charset::read_document`
  chooses it:
  - from a `charset` in `Content-Type`, after the first three bytes (where a byte order mark
    would be);
  - or from a prescan of the first 1024 bytes;
  - or at the end, if the document is shorter.
  An `encoding_rs` decoder with BOM sniffing then decodes it piece by piece, and a character
  split between pieces comes out whole. A document of a scheme that is not a network scheme (a
  custom scheme's) is still held to its end: one that is all UTF-8 is read as UTF-8.
- **Parser.** `Committed`, the encoding and `lastModified` are set at the commit. The
  `StreamParser` is made then, and `feed()` gets each piece. At the end comes `finish()`. The
  parser already stops at the end of what it has (`NeedMore`), and `document.write` goes in at
  its insertion point.
- **Errors.** A body that breaks off after some of the page has come leaves that page, as
  Chromium does. One that breaks off before anything has come fails the load.
- **Rendering between scripts.** Streaming moves the scripts' requests earlier. On a repeat
  visit their answers come from the cache before the parse ends, and `advance` ran every ready
  script in one go, before the sheet that the page waited for was taken. On GitHub that held
  the first paint until load: four scripts, about 0.8 s together. As in HTML, where each script
  is a task and the page may render between tasks:
  - `advance` runs one script at a time. What arrived meanwhile is taken before the next one
    runs.
  - A page that can be shown is shown before the next script runs, unless markup has come that
    the parser has not read yet (`StreamParser::has_unread`). The parser reads that first, so
    what is shown is all that has come.
  - `pump_loads` returns once the page can first be shown, and once a page already shown has
    been read to its end. `pending_loads()` counts one more until the next call, so the
    browser and Electron guests call again within 5 ms.
- **Painting while it is read.** A page shown before it has all been read is laid out again
  once the rest is read. Wikipedia's article has 9,733 display items and takes about 0.4 s to
  lay out. It was shown while its parser waited for a script from the cache, then laid out a
  second time, so its repeat visit loaded 0.4 s later than before.
  - `Document::holds_paint()` holds the browser's frames while the document is still being
    read, for at most a second after it commits, as head sheets already held them. It is
    still being read while more of it is arriving, or while its parser waits for a script.
  - The browser's `publish` asks it instead of `has_blocking_sheets()`.
  - A document read within the second is laid out once, whole. A slower one is shown as it
    grows after that second.
- **Not markup.** Text, pictures and what is saved are held to the end and read whole, as
  before. Attachments are still caught at the head.
- **Tests.** `crates/verve-dom/tests/stream.rs`, against a server on the loopback that sends the
  page in chunks:
  - the sheet in `<head>` is asked for before the rest of the page is sent;
  - the encoding comes from a `<meta>` in the first bytes, and a UTF-8 character split between
    pieces;
  - a body that breaks off;
  - the page is held from painting while the rest of it arrives;
  - a page that is not markup.

  And in `tests/load.rs`: a page whose sheet and deferred scripts come at once is shown before
  the scripts run, and `pending_loads()` says there is more.
- **Acceptance.** The WPT sets of steps 3 and 5 against their `*-http5` baselines, and first
  requests in the load timelines.

### Where step 6 left it

Built, with clippy clean in what changed. Two lints in the files it touches were there before:
`load/net.rs`'s `iter().any()` and the length of `page_guest.rs`'s `publish`. Tests pass:
- `verve-dom`, every test (70 binaries, 901 tests), among them `tests/stream.rs` (5) and the new
  test in `tests/load.rs`;
- `verve-browser` (35), `verve-electron` (641) and `verve-page` (42).

- **What is there.**
  - `load/net.rs` reads the window's document with `response.body.getReader()`. Each piece goes
    to `Pieces`: the head first, then the bytes, then the end or the error that broke it off.
  - `load.rs` holds the bytes until the encoding is known (`charset::document_encoding`, the
    choice `read_document` makes, now made on the first bytes). It commits, then decodes each
    piece and feeds it to the `StreamParser`.
  - `advance` runs one script at a time. A page that can be shown is shown before the next one
    runs, unless the parser has markup it has not read (`StreamParser::has_unread`).
    `pump_loads` returns for it.
  - `Document::holds_paint()` holds the browser's frames while the document is still being
    read, for at most a second after it commits.
- **Changes from the plan.**
  - *Rendering between scripts* and *painting while it is read* were not in the plan. The A/B
    runs found the need for them:
    - GitHub's repeat visit painted only at `load`, as its scripts all ran before its sheet was
      taken;
    - Wikipedia's repeat visit laid its article out twice, 0.4 s each time.
  - A document of a scheme that is not a network scheme is still read whole, as is one that is
    not markup.
- **WPT**, against step 5's runner (`*-http5`):

  | set | step 6 | step 5 | difference |
  |---|---|---|---|
  | `stream` (new set, below) | 8028/8520 | 8028/8520 | none |
  | `loads` | 2424/3773 | 2415/3772 | +9 |
  | `frames` | 371407/375278 | 371405/375278 | +2: `module/crossorigin.html` |
  | `xhr` | 1816/1826 | 1816/1826 | none |
  | `cors` | 6567/6827 | 6483/6827 | +84: `request-bad-port.any.worker.html` |
  | `fetch/http-cache` | 240/280 | 240/280 | none |
  | `messages` | 877/1630 | 877/1630 | none |
  | `nodes` | 11683/13887 | 11680/13884 | +3 |
  | `forms` | 4115/4937 | 4105/4927 | +10 |
  | `domparsing` | 354/2537 | 354/2537 | none |

  - The `stream` set holds the tests of the parser and the document's encoding:
    `html/webappapis/dynamic-markup-insertion`, and `charset`, `speculative-charset`,
    `speculative-parsing`, `xmldecl` and `parsing` under `html/syntax`. It is even. Those tests
    load their documents from the WPT server, which sends them whole; streaming changes how
    they are read, not what comes of it.
  - Nothing was lost. Two `mode-no-cors` subtests show as lost and gained because their names
    carry the server's port.
  - `loads` gains in the `load-error-events` tests of CSS, JSON and inline module scripts (+8).
    With step 5 those files timed out before these subtests ran; now they run, and pass. The
    gain came in both full runs of this step. That `module/currentScript-null.html` passed this
    time (+1) is chance, as with step 5.
  - `module/crossorigin.html`, `request-bad-port` and `NodeList-static-length-getter-tampered-*`
    (the `nodes` gain) pass or fail by chance. `forms` gains two runs of
    `focus-dynamic-type-change-on-blur.html` that timed out with step 5.
- **Load times**, measured 2026-12-09 on 5cdc385f5, the tip this step was rebased on. Same setup
  as step 5: through `connlog.py` and the local proxy, three rounds, the two probes alternating.
  Each run loads the page twice in one process, the second time in a new tab. Medians, step 5 →
  step 6:

  | page, visit | first 50% of items | `load` | CPU at `load` |
  |---|---|---|---|
  | Wikipedia, Rust article, first | 1.53 s → 1.27 s | 2.60 s → 2.47 s | 1.58 s → 1.48 s |
  | Wikipedia, second | 1.02 s → 0.73 s | 1.46 s → 1.15 s | 1.03 s → 0.97 s |
  | MDN, JavaScript, first | 1.86 s → 0.83 s | 2.16 s → 1.10 s | 0.27 s → 0.23 s |
  | MDN, second | 0.23 s → 0.05 s | 0.28 s → 0.25 s | 0.28 s → 0.27 s |
  | GitHub, `rust-lang/rust`, first | 3.66 s → 2.91 s | 4.51 s → 3.70 s | 0.89 s → 0.91 s |
  | GitHub, second | 0.49 s → 0.54 s | 1.13 s → 1.09 s | 0.86 s → 0.83 s |
  | bilibili home, first | 4.43 s → 4.73 s | 6.42 s → 6.91 s | 6.14 s → 6.45 s |
  | bilibili, second | 4.46 s → 4.19 s | 6.55 s → 4.35 s | 6.50 s → 4.38 s |

  - The subresources go out while the document is still arriving. In GitHub's connection logs,
    the assets connection opens 63 ms after the document's first byte, against 340–660 ms with
    step 5.
  - The network moves single runs more than this step does. MDN's first visit reached 50% in
    1.07–2.55 s with step 5. One of GitHub's step-6 rounds met the proxy's stalls: its document
    waited 2.2 s for its first request and its assets 2.9 s. Its other two second visits reached
    50% in 0.50 and 0.54 s, against 0.47–0.50 s.
  - Bilibili is bound by its scripts. Its runs reached 50% anywhere from 1.2 s to 5.0 s with
    either build.
- **Not done.**
  - Frames still read their documents whole (on the Later list).
  - There is no preload scanner. While the parser waits for a script, the markup after it is
    not looked through for more requests (on the Later list).
  - Electron's renderer has no paint hold, for sheets or for this. It shows a page loaded over
    the network as it grows, as before; its own custom-scheme and `file:` pages are read whole.

## Later, each on its own

- Preconnect to a navigation's origin when it starts, and `<link rel=preconnect>` and
  `dns-prefetch`.
- `<link rel=preload>`, and a preload scanner that fetches the scripts and sheets ahead of the
  parser.
- Content decoding in the service, off the page's thread.
- Stream a frame's document into its parser, as step 6 does the window's.
- WebSocket through the service.

## How the work is split

- **Step 1** changes `src/network/fetch.rs`, `src/network/fetch/*`, `src/browser_net*`,
  `src/fetch.rs`, `src/fetch/wire.rs`, `src/worker.rs` (`Grant`), `src/network/dns.rs` (the
  lookup), `src/lib.rs` and `tests/`.
- **Step 2** adds `crates/verve-net/`, the workspace entries, and `crates/verve-http1/`. The
  parser's move out of `src/network/http/parser.rs`, with the imports in `src/network/http.rs`
  and the kernel's `Cargo.toml`, is a commit of its own.

The two steps touch no file in common except possibly `Cargo.lock`: whichever merges second
rebases. Step 3 waits for both.
