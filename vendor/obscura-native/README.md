# Pinned native cookie snapshot correction

This Apache-2.0 crate is copied from `h4ckf0r0day/obscura` commit
`0e2ee76383b95a14e51203799c4abc6790d6c7df`. All other Obscura crates
remain Git dependencies at that revision.

`UPSTREAM_SHA256.json` records the original source bytes. `changes.patch`
contains the exact correction and explicit crate metadata. CI verifies both
against the pinned upstream checkout. The original license is included.

The cookie jar internally records host-only scope, but its public export
previously discarded that distinction. The gateway then saved Domain cookies
as host-only cookies, breaking saved-session recovery on provider subdomains.
Exported domain-scoped cookies now retain their leading dot; host-only cookies
remain unprefixed. The export reads the actual jar scope and never guesses from
an older snapshot, cookie name, or credential value.

`tests/native_cookie_snapshot.rs` checks two export/replay generations: Domain
cookies continue to reach a subdomain, while host-only cookies never do. No
provider accounts or network requests are used. Expiry and SameSite visibility
in the gateway wrapper remain separate limitations; this change makes no claim
of verified provider login.

## obscura-render: linear inline boundary-edge handling

`obscura-render` is carried from the same pinned commit so one line-breaking
correction can ship before it lands upstream. A live ChatGPT page held one
inline formatting context with ~900 inline owners. Three per-line helpers
scanned every boundary event and, for each, linearly searched every owner
box, and owner line fragments were merged through a linear search over all
earlier fragments. A full layout took ~15 s, the V8 watchdog terminated the
page task, and the chat turn failed (gateway issue #1864).

The correction keeps results identical: each boundary event records whether
its owner box is empty (computed once, after final clamping, from the first
box of that owner, exactly as the old lookup did); per-line event scans use
a binary-searched position range (events are recorded in non-decreasing
position); and fragment merging uses a keyed index. The captured page now
lays out in ~0.25 s, and 600 inline owners take ~1.3 s in a debug build
versus ~50 s before (`inline_layout_cost_tests`).

## obscura-net: stealth transport idle timeout instead of a total deadline

The stealth (wreq) client used a 30 s *total* request timeout, which also
covered the response body. Page `fetch()` calls go through this client, so
every ChatGPT reply stream was cut 30 s after it started. ChatGPT resumes a
cut stream, but a cut inside its rich-markup (DIL) answer leaves the page
showing "This response couldn't load" (#1933, #1944). The client now bounds
connecting and every read (response headers, then each body frame) at 30 s,
so a stream that keeps sending data or keepalives completes, and a silent
server is still cut at the same bound. `stream_longer_than_idle_bound_completes`
fails with the old total deadline; `stalled_stream_times_out_at_idle_bound`
keeps the stall bound.

## obscura-js: XHR state survives page-installed response accessors

Obscura's `XMLHttpRequest` stored its state (`readyState`, `status`,
`statusText`, `responseText`, `responseXML`, `responseURL`, `response`) by
plain assignment. Monitoring SDKs on provider pages (chat.qwen.ai loads
Alibaba's AES API tracker) install getter-only accessors for those fields on
`XMLHttpRequest.prototype`. Assigning to an inherited getter-only accessor
throws in strict code, so `open()` threw and every XHR on the page failed;
axios reported "Network Error". Qwen's signed-in user lookup then always
failed, its route guard sent the page to the sign-in route, the sign-in page
found a valid token and redirected back, and the page reloaded itself until
the 10-document client-navigation limit (gateway #2084, #2095).

Native XHR keeps this state internally, so the state is now written with
`Object.defineProperty` as own data properties, which never consult inherited
accessors. Reads by the page see the real values.
`xhr_survives_page_installed_getter_only_response_accessors` (gateway) fails
with the old assignments ("Cannot set property readyState ... which has only a
getter") and passes with this change. No provider network or account is used.

## obscura-js: XHR state lives behind prototype accessors

Native `XMLHttpRequest` keeps its state in internal slots behind getter/setter
accessors on `XMLHttpRequest.prototype` (handlers such as `onload` on
`XMLHttpRequestEventTarget.prototype`), and its own algorithms read the slots.
Obscura had no such accessors. Alibaba's tracker on chat.qwen.ai wraps the
native accessors and calls the original descriptor's `get`/`set`; with no
original descriptor `new XMLHttpRequest()` threw, so no Qwen API call could
run and the signed-in page never rendered its composer (gateway #2144).

The state now lives in a `WeakMap` behind accessors defined on the prototypes;
Obscura's XHR code reads the internal state, never the page-visible
properties. A network error now reaches DONE through `_setReadyState`, so
`onreadystatechange` is notified as in browsers.
`xhr_works_through_page_wrappers_of_native_accessors` (gateway) throws on
`new XMLHttpRequest()` without this change. No provider network or account is
used.

## obscura-js: workers start from URL objects, import scripts, own their global; Web Locks exclude

Lumo's search-index worker never answered in Obscura (gateway #2205), for
three reasons, all browser-semantics gaps:

- `new Worker(new URL(...))`, webpack 5's worker pattern, did nothing: only a
  string started a worker. Browsers stringify the URL argument.
- Worker scopes had no `importScripts`. Obscura has no synchronous fetch, so a
  source not fetched yet is recorded and the call throws a `NetworkError`.
  During startup the worker fetches it and reruns startup in a fresh scope,
  holding that pass's outgoing messages so nothing is delivered twice; later
  callers (webpack's chunk loader retries) find it cached. `blob:` sources are
  read from the blob store.
- `globalThis` inside a worker was the page's global, so the worker's webpack
  runtime took over the page's chunk array. The scope is now its own
  `globalThis`; the browser APIs (names present at the realm's first
  `__obscura_init`, before any page script) stay reachable through its
  prototype, the page's own globals do not, and assigning a global shadows it
  in that worker only.

`navigator.locks` granted every request at once (gateway #2198). It is now a
per-realm lock manager: FIFO per name, exclusive vs shared, `ifAvailable`
calling back with `null` when held, `steal`, `signal`, callbacks run
asynchronously, and `query()` reporting held and pending locks.

Tests: `web_locks_exclude_queue_and_report_state`,
`worker_from_url_object_runs_imported_scripts_once`,
`network_worker_reruns_startup_once_imports_are_fetched` (local server only),
`worker_global_is_its_own_and_hides_page_globals`. No provider network or
account is used.
