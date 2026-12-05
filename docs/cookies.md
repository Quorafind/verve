# Cookies on a page's requests, and the headers a page may not set

Status: 2026-12-06. Steps 1 and 2 done. Follows `docs/cors.md`.

## Where we are

verve-browser's jar (`crates/verve-browser/src/cookies.rs`) answers only `document.cookie`: no
request carries a cookie, a document's or a subresource's included, and the `Set-Cookie` of a
response is dropped. A site that logs in with a cookie cannot be used.

Electron's renderer attaches the session's cookies in its hook (`crates/verve-electron/src/
net_watch.rs`) to every request of the page and stores every `Set-Cookie`, whatever the
request's credentials mode: `fetch(url, {credentials: "omit"})` sends them, and a cross-origin
`fetch` in the default `same-origin` mode sends them and stores what it is told.

A page may set any request header: `Cookie`, `Host`, `Origin`, `Sec-*`, `Proxy-*`. `Headers` has
no guard but `immutable`, so `new Request(url, {headers: {Cookie: "a=b"}})` keeps it, and a
`Response`'s headers take a `Set-Cookie`.

In the web-platform-tests (`wpt-results/cors-base-b6ddade`, `loads-base-b6ddade`) the cookies
cost about 25 subtests (`fetch/api/credentials/cookies`, `cors/credentials-flag`,
`script-crossorigin-network`, the module `credentials` tests); the headers a page may not set
about 110 (`fetch/api/basic/request-forbidden-headers` 30 of 96, `fetch/api/request/
request-headers` 24 of 61, `fetch/api/headers/headers-basic` 14 of 23).

## What changes

The runtime's `fetch` decides for each hop whether it includes credentials, as the Fetch
standard's HTTP-network-or-cache fetch does: always in `include` mode, in `same-origin` mode while
the hop is on the page's origin (its tainting is still `basic`), never in `omit` mode, and never
for a preflight. A request that is not a page's ([`InternalFetch::client`] is `None`) includes
them unless its mode is `omit`: the DOM's own `no-cors` loads and the document's navigation are
`include` in the standard, and Node's `fetch` has no jar to read. The host sees the decision as
`RequestHead::credentials`.

A realm may have a cookie jar (`verve::browser_net::CookieJar`, `Runtime::set_cookie_jar`). A hop
that includes credentials gets the jar's `Cookie` header before the host is asked about it
(`before_send`): Chromium attaches it before `onBeforeSendHeaders`, as Electron 39.8.10 shows.
Each `Set-Cookie` of its response, a redirect's too, is stored once the host has seen the head
(`headers_received`), so what a listener changed is what is stored, and before the CORS check:
a response the page may not read still sets its cookies, in the standard and in Chromium. A
realm without a jar sends what it sends now.

verve-browser's jar is that jar too: what a request carries includes `HttpOnly` cookies, longest
path first; a response may set one; `Expires` is read (`Max-Age` wins); a `Secure` cookie goes only
over `https` or to the loopback and is set only from there. Electron keeps its own jar and its
hook, which now attaches and stores only when `credentials` says so.

In a page's realm `Headers` get the standard's guards: a `Request`'s headers drop the forbidden
request headers (and, in `no-cors` mode, all but the safelisted ones), a `Response`'s drop
`Set-Cookie` and `Set-Cookie2`, silently, as the standard has it. `XMLHttpRequest.setRequestHeader`
drops the same names, and `withCredentials` may only change before `send()`. Node's realm keeps
undici's rules (it forbids nothing), so the guards are on only where verve-dom installs a page.

## Where step 1 left it

`Hop::credentials` (`src/network/fetch.rs`) and `Cors::credentials` make the decision;
`src/network/fetch/cookies.rs` attaches the jar's cookies in `start` and stores what a response
sets in `proceed`. verve-browser's pages get their jar with `Runtime::set_cookie_jar`
(`page_guest.rs`). Both jars read `Expires` with `verve_dom::cookie_expires`, RFC 6265 5.1.1's
lenient reading: the `cookie` crate's strict one ignored an expiry without a week day (wptserve
writes them so), and a cookie meant to be removed stayed.

The WPT checkout now has `cookies/resources`, which tests in our sets call. The cors set went
2336 to 2348 of 4086, the loads set 2267 to 2273 of 3452 (`script-crossorigin-network` passes);
frames, messages and framing are level. The module `credentials` tests still fail on their
descendant modules, which a frame's `load` does not wait for (`docs/cors.md`).

## Where step 2 left it

`Headers` carry a `Guard` (`src/fetch/guard.rs`): a `Request` or `Response` made in a web page's
realm (`Runtime::set_web_page`, set by verve-dom's install) takes its init's headers through
it, a fetched response's are `Immutable`. The DOM's loads call `fetch` inside
`browser_net::as_host`, where nothing is guarded. `XMLHttpRequest.withCredentials` throws
`InvalidStateError` once the request is sent. The cors set went 2348 to 2554 of 4086
(`request-forbidden-headers` 96 of 96, `request-headers` 61 of 61); the others are level.

Left for later: workers' realms are not marked as pages; `Headers`' own WebIDL (`new
Headers(null)`, a custom iterator, enumerable methods, iteration while `Set-Cookie` changes), 9
subtests of `headers-basic`; XHR's own forbidden-name check (`setRequestHeader` silently drops
`X-HTTP-Method-Override: TRACE`, but the combined value of two calls is checked only by fetch).

## Order of work

1. The credentials decision, the jar hook, verve-browser's jar, Electron's hook heeding it.
2. The guards of a page's `Headers`, and `XMLHttpRequest`'s forbidden names and
   `withCredentials`.

## Left out

- `SameSite`, and Chromium's `Lax` by default, in verve-browser's jar (Electron's has them); the
  WPT run on hosts of one site, so it shows nothing yet.
- Third-party cookie blocking and partitioned (`CHIPS`) cookies.
- Keeping verve-browser's cookies across runs; the public suffix list (a `Domain` of a public
  suffix is taken).
- `cookieStore`, and the WPT `cookies/` directory (not in the checkout).
- `Referer` on preflights, cached credentials for HTTP authentication.
