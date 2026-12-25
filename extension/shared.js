const PROVIDERS = {
  qwen: ["qwen.ai", "aliyun.com"],
  metaai: ["meta.ai", "facebook.com", "fbcdn.net"],
  claude: ["claude.ai", "anthropic.com"],
  chatgpt: ["chatgpt.com", "openai.com"],
  gemini: ["gemini.google.com", "google.com", "googleusercontent.com"],
  grok: ["grok.com", "x.com", "twitter.com", "x.ai"],
  mistral: ["mistral.ai"],
  perplexity: ["perplexity.ai"],
  manus: ["manus.im"],
  // Only Lumo's own host: Proton's other apps share proton.me (#2176).
  lumo: ["lumo.proton.me"]
};

// The same full host-permission contract must guard cookie capture and the
// final POST dispatch. One canonical list prevents provider scopes drifting.
function requiredProviderOrigins(provider) {
  if (typeof provider !== "string" || !Object.hasOwn(PROVIDERS, provider)) {
    throw new Error("Unsupported provider.");
  }
  return PROVIDERS[provider].flatMap(domain => [
    "https://" + domain + "/*", "https://*." + domain + "/*"
  ]);
}

const PROVIDER_LOGIN_URLS = Object.freeze({
  chatgpt: "https://chatgpt.com/",
  claude: "https://claude.ai/",
  gemini: "https://gemini.google.com/",
  qwen: "https://chat.qwen.ai/",
  metaai: "https://www.meta.ai/",
  grok: "https://grok.com/",
  mistral: "https://chat.mistral.ai/",
  perplexity: "https://www.perplexity.ai/",
  manus: "https://manus.im/app",
  lumo: "https://lumo.proton.me/"
});

function normalizeGateway(value) {
  const url = new URL(value);
  if (url.username || url.password || url.search || url.hash || (url.pathname !== "/" && url.pathname !== "")) {
    throw new Error("Gateway URL must be an origin without credentials, path, query, or fragment.");
  }
  if (url.protocol === "http:" && ["127.0.0.1", "localhost", "[::1]"].includes(url.hostname)) {
    return url.origin;
  }
  if (url.protocol === "https:" && url.hostname && !url.hostname.endsWith(".localhost")) {
    return url.origin;
  }
  throw new Error("Gateway URL must be local HTTP or an explicitly configured HTTPS remote origin.");
}

function isLocalGateway(value) {
  try {
    return new URL(normalizeGateway(value)).protocol === "http:";
  } catch { return false; }
}

function hasRelayConnection({gateway, token, connectionMode}) {
  return Boolean(gateway && (token || (connectionMode === "local" && isLocalGateway(gateway))));
}

function relayIdentity(state) {
  return state.connectionMode === "local" && isLocalGateway(state.gateway)
    ? "local" : state.token;
}

function randomHex(bytes = 16) {
  const value = crypto.getRandomValues(new Uint8Array(bytes));
  return Array.from(value, byte => byte.toString(16).padStart(2, "0")).join("");
}

// The gateway itself permits up to 30 seconds for session activation. Give
// persistence/network overhead additional time, but never strand a provider's
// serialized sync/logout queue behind an unbounded credential transfer.
const RELAY_FETCH_TIMEOUT_MS = 60_000;

// Avoid constructing a credentialed URL by concatenating an origin with an
// unchecked suffix. Current callers use fixed /relay/v1 API paths; enforce
// that contract here so a future relative "@host" or protocol-relative
// suffix cannot redirect an install token or browser cookie POST.
function relayApiUrl(origin, path) {
  if (typeof path !== "string" || !path.startsWith("/relay/v1/") ||
      path.startsWith("//") || /[\\?#\u0000-\u001f\u007f]/.test(path)) {
    throw new Error("Invalid relay API path.");
  }
  let url;
  try { url = new URL(path, origin); }
  catch { throw new Error("Invalid relay API path."); }
  if (url.origin !== origin || !url.pathname.startsWith("/relay/v1/") ||
      url.search || url.hash) {
    throw new Error("Invalid relay API path.");
  }
  return url.href;
}

async function relayFetch(path, options = {}, expectedConnection = null) {
  const {gateway, token, connectionMode} = await chrome.storage.local.get(["gateway", "token", "connectionMode"]);
  // Cookie snapshots must never switch destinations after they were collected.
  // This also protects a caller that re-pairs while a browser cookie read is
  // pending: a new install token is not consent to upload the old snapshot.
  if (expectedConnection && (
    gateway !== expectedConnection.gateway || token !== expectedConnection.token ||
    (expectedConnection.connectionMode !== undefined && connectionMode !== expectedConnection.connectionMode)
  )) {
    throw new Error("Gateway connection changed during provider sync; retry linking.");
  }
  if (!gateway) throw new Error("Set the local gateway URL first.");
  // Treat browser storage as untrusted: a stale or tampered gateway value must
  // never redirect provider cookies or the relay token to a remote origin.
  const localGateway = normalizeGateway(gateway);
  const targetUrl = relayApiUrl(localGateway, path);
  const hasGatewayPermission = await chrome.permissions.contains({origins:[localGateway + "/*"]});
  if (!hasGatewayPermission) {
    throw new Error("Gateway host permission is missing. Re-pair and grant access only to the configured gateway origin.");
  }
  if (expectedConnection) {
    const latest = await chrome.storage.local.get(["gateway", "token", "connectionMode", "linkedProviders", "providerLinkEpochs"]);
    if (latest.gateway !== gateway || latest.token !== token ||
        (expectedConnection.connectionMode !== undefined && latest.connectionMode !== expectedConnection.connectionMode) ||
        (expectedConnection.provider && (!Array.isArray(latest.linkedProviders) ||
          !latest.linkedProviders.includes(expectedConnection.provider))) ||
        (expectedConnection.provider &&
          latest.providerLinkEpochs?.[expectedConnection.provider] !== expectedConnection.linkEpoch)) {
      throw new Error("Provider consent or gateway connection changed during sync.");
    }
  }
  // The provider's Chrome host permission can be revoked while the snapshot
  // is hashed or the gateway permission/storage checks above are awaited.
  // Reconfirm at the last pre-fetch boundary for cookie POST only. Logout
  // after permission revocation and ordinary status requests remain usable.
  if (expectedConnection && Object.hasOwn(expectedConnection, "provider") &&
      String(options.method || "GET").toUpperCase() === "POST") {
    const origins = requiredProviderOrigins(expectedConnection.provider);
    if (!await chrome.permissions.contains({origins})) {
      throw new Error("Provider host permissions were revoked before relay upload.");
    }
  }
  const headers = new Headers(options.headers || {});
  headers.set("X-Relay-Timestamp", String(Math.floor(Date.now() / 1000)));
  headers.set("X-Relay-Nonce", randomHex());
  if (token && connectionMode !== "local") headers.set("Authorization", "Bearer " + token);
  if (options.body) headers.set("Content-Type", "application/json");
  // Fail closed on HTTP redirects: a 307/308 could replay the provider
  // cookie snapshot body to a different origin before CORS responds.
  // Abort only the client wait; a timed-out POST may already have persisted
  // on the gateway, so never automatically replay it as a "failed" import.
  const controller = new AbortController();
  const upstreamSignal = options.signal;
  let cancelledByCaller = false;
  const abortFromCaller = () => {
    cancelledByCaller = true;
    controller.abort();
  };
  if (upstreamSignal?.aborted) abortFromCaller();
  else upstreamSignal?.addEventListener?.("abort", abortFromCaller, {once:true});
  const deadline = setTimeout(() => controller.abort(), RELAY_FETCH_TIMEOUT_MS);
  try {
    // Never even dispatch a provider cookie snapshot with an already-aborted
    // owner request. Relying on native fetch rejection is not a sufficient
    // security boundary for browser shims or test doubles.
    if (cancelledByCaller) {
      throw new Error("Gateway request cancelled; check provider status before retrying.");
    }
    return await fetch(targetUrl, {
      ...options, headers, cache:"no-store", redirect:"error", signal:controller.signal
    });
  } catch (error) {
    if (controller.signal.aborted) {
      if (cancelledByCaller) {
        throw new Error("Gateway request cancelled; check provider status before retrying.");
      }
      throw new Error("Gateway request timed out; the session may have changed. Check provider status before retrying.");
    }
    throw error;
  } finally {
    clearTimeout(deadline);
    upstreamSignal?.removeEventListener?.("abort", abortFromCaller);
  }
}

// Return categories only. Keep every source key and URL inside Chrome.
function classifyChatgptPartitionKey(p) {
  if (p === null || p === undefined) return "unpartitioned";
  if (typeof p !== "object" || Array.isArray(p)) return "unknown";
  for (const key of Object.keys(p)) {
    if (key !== "topLevelSite" && key !== "hasCrossSiteAncestor") return "unknown";
  }
  if (!Object.hasOwn(p, "topLevelSite") || typeof p.topLevelSite !== "string") return "unknown";
  const ancestorPresent = Object.hasOwn(p, "hasCrossSiteAncestor");
  if (ancestorPresent && typeof p.hasCrossSiteAncestor !== "boolean") return "unknown";
  let u;
  try { u = new URL(p.topLevelSite); } catch (_) { return "unknown"; }
  if ((u.protocol !== "http:" && u.protocol !== "https:") ||
      u.username || u.password || u.port || u.search || u.hash || u.pathname !== "/" ||
      u.origin !== p.topLevelSite || u.href !== u.origin + "/" ||
      !u.hostname || u.hostname !== u.hostname.toLowerCase()) return "unknown";
  if (u.origin === "https://chatgpt.com" && u.hostname === "chatgpt.com") {
    if (!ancestorPresent) return "current_ancestor_unspecified";
    return p.hasCrossSiteAncestor ? "current_cross_site_ancestor" : "current_site";
  }
  // A noncanonical ChatGPT scheme/subdomain is unknown, not safely foreign.
  if (u.hostname === "chatgpt.com" || u.hostname.endsWith(".chatgpt.com")) return "unknown";
  return "foreign_site";
}

const PARTITION_COUNT_FIELDS = ["unpartitioned", "current_site", "current_cross_site_ancestor", "current_ancestor_unspecified", "foreign_site", "unknown"];
function chatgptPartitionDiagnostics(cookies) {
  const counts = Object.fromEntries(PARTITION_COUNT_FIELDS.map(key => [key, 0]));
  const seen = new Set();
  counts.limited = false;
  for (const cookie of cookies) {
    const scope = JSON.stringify([cookie.domain, cookie.path, cookie.name, cookie.partitionKey ?? null]);
    if (seen.has(scope)) continue;
    if (seen.size >= 512) { counts.limited = true; break; }
    seen.add(scope);
    counts[classifyChatgptPartitionKey(cookie.partitionKey)]++;
  }
  return counts;
}


const PARTITION_DETAIL_FIELDS = ["app_partitioned", "auxiliary_partitioned", "shape", "extra_fields", "ancestor_type", "missing_site", "opaque_site", "extension_site", "non_web_scheme", "invalid_url", "noncanonical_site", "chatgpt_alias", "other"];
function chatgptPartitionUnknownReason(p) {
  if (!p || typeof p !== "object" || Array.isArray(p)) return "shape";
  if (Object.keys(p).some(key => !["topLevelSite","hasCrossSiteAncestor"].includes(key))) return "extra_fields";
  if (Object.hasOwn(p,"hasCrossSiteAncestor") && typeof p.hasCrossSiteAncestor !== "boolean") return "ancestor_type";
  if (!Object.hasOwn(p,"topLevelSite") || typeof p.topLevelSite !== "string") return "missing_site";
  if (!p.topLevelSite || p.topLevelSite === "null") return "opaque_site";
  let u;
  try { u=new URL(p.topLevelSite); } catch (_) { return "invalid_url"; }
  if (u.protocol === "chrome-extension:") return "extension_site";
  if (!["http:","https:"].includes(u.protocol)) return "non_web_scheme";
  if (u.username || u.password || u.port || u.search || u.hash || u.pathname !== "/" || u.origin !== p.topLevelSite) return "noncanonical_site";
  if (u.hostname === "chatgpt.com" || u.hostname.endsWith(".chatgpt.com")) return "chatgpt_alias";
  return "other";
}
function chatgptPartitionDetails(cookies) {
  const details=Object.fromEntries(PARTITION_DETAIL_FIELDS.map(key=>[key,0]));
  const seen=new Set();
  for (const cookie of cookies) {
    const scope=JSON.stringify([cookie.domain,cookie.path,cookie.name,cookie.partitionKey ?? null]);
    if (seen.has(scope)) continue;
    if (seen.size >= 512) break;
    seen.add(scope);
    if (cookie.partitionKey == null) continue;
    const host=cookie.domain.replace(/^\./, "").toLowerCase();
    details[host === "chatgpt.com" || host.endsWith(".chatgpt.com") ? "app_partitioned" : "auxiliary_partitioned"]++;
    if (classifyChatgptPartitionKey(cookie.partitionKey) === "unknown") details[chatgptPartitionUnknownReason(cookie.partitionKey)]++;
  }
  return details;
}

// Every provider reads the unpartitioned (first-party) cookie profile. The
// relay and the Obscura jar cannot replay partitioned cookies, and an
// all-partitions query made Google's embedded-context partitioned cookies
// reject every Gemini snapshot before upload (#2083).
const SESSION_REJECTION_REASON = /^[a-z_]{1,48}$/;
function sessionRejectedMessage(reason) {
  return "The gateway rejected this provider session (reason: " + reason + "). Your saved session was kept.";
}

function providerCookieQuery(provider, domain) {
 return {domain};
}

// Reviewed localStorage keys per provider; must match the gateway's
// relay_local_storage_allowlist. Qwen's web app keeps its sign-in only in
// localStorage, so cookies alone cannot authenticate it (#2084).
const PROVIDER_LOCAL_STORAGE = Object.freeze({
  qwen: Object.freeze({
    origin: "https://chat.qwen.ai",
    keys: Object.freeze(["qwen_access_token_state", "token", "at_expire_time"]),
    required: Object.freeze(["qwen_access_token_state", "token"])
  }),
  // Proton keeps each signed-in account as `ps-<slot>`; the slot is the N in
  // the tab's /u/N/ path. Send only the slot of the open Lumo tab (#2176).
  lumo: Object.freeze({
    origin: "https://lumo.proton.me",
    keys: Object.freeze([]),
    required: Object.freeze([]),
    slotFromPath: true
  })
});

// The Proton session key for a signed-in Lumo tab URL, or none.
function protonSessionSlotKeys(url) {
  let path;
  try { path = new URL(url).pathname; } catch (_) { return []; }
  const match = /^\/u\/([0-9])(?:\/|$)/.exec(path);
  return match ? ["ps-" + match[1]] : [];
}

// Read only the allowlisted keys from an already open, signed-in provider tab.
// Never opens a tab, never reads other keys, never reflects values anywhere
// but the returned snapshot.
async function providerLocalStorageSnapshot(provider) {
  const spec = Object.hasOwn(PROVIDER_LOCAL_STORAGE, provider) ? PROVIDER_LOCAL_STORAGE[provider] : null;
  if (!spec) return {};
  if (!chrome.tabs?.query || !chrome.scripting?.executeScript) {
    throw new Error("Provider sign-in storage cannot be read in this browser; session snapshot was not sent.");
  }
  const tabs = await chrome.tabs.query({url: spec.origin + "/*"});
  for (const tab of tabs) {
    if (typeof tab?.id !== "number") continue;
    const keys = spec.slotFromPath ? protonSessionSlotKeys(tab.url) : Array.from(spec.keys);
    const required = spec.slotFromPath ? keys : spec.required;
    if (keys.length === 0) continue;
    let runs;
    try {
      runs = await chrome.scripting.executeScript({
        target: {tabId: tab.id, allFrames: false},
        args: [spec.origin, keys],
        func: (origin, keys) => {
          if (location.origin !== origin) return null;
          const out = {};
          for (const key of keys) {
            const value = localStorage.getItem(key);
            if (typeof value === "string" && value.length > 0) out[key] = value;
          }
          return out;
        }
      });
    } catch (_) {
      continue;
    }
    const result = runs?.[0]?.result;
    if (!result || typeof result !== "object") continue;
    const entries = {};
    for (const key of keys) {
      if (typeof result[key] === "string" && result[key].length > 0 && result[key].length <= 65536) {
        entries[key] = result[key];
      }
    }
    if (required.some(key => Object.hasOwn(entries, key))) return entries;
  }
  throw new Error("Open " + spec.origin + "/ in a tab while signed in, then sync again; the existing gateway session was preserved.");
}

async function providerCookieSnapshot(provider, afterPermissionCheck = null) {
  // Never authorize an inherited Object.prototype name as a provider.
  if (typeof provider !== "string" || !Object.hasOwn(PROVIDERS, provider)) {
    throw new Error("Unsupported provider.");
  }
  const domains = PROVIDERS[provider];
  // A partial permission grant must never overwrite a valid gateway session
  // with an incomplete cookie set. Check every declared root and subdomain
  // pattern before reading or transmitting any session material.
  const requiredOrigins = requiredProviderOrigins(provider);
  const hasAllPermissions = await chrome.permissions.contains({origins:requiredOrigins});
  if (!hasAllPermissions) {
    throw new Error("Missing provider host permissions. Refusing to send a partial cookie snapshot; re-link the provider and grant all requested domains.");
  }
  // The caller's progress function is timing-only; never pass cookies,
  // required host patterns or the permission response into diagnostics.
  if (afterPermissionCheck) afterPermissionCheck();
  // Independent domain reads run concurrently instead of serializing each
  // browser API round-trip. Promise.all preserves configured domain order for
  // deterministic deduplication; any failed read rejects the whole snapshot.
  // ChatGPT uses the declared unpartitioned credential profile supported by
  // the relay and Obscura jar. Chrome selects this profile when partitionKey
  // is omitted. Other providers retain their prior all-scope queries.
  // Never filter a returned partitioned cookie: validation below still rejects
  // the entire snapshot if the browser returns an unsupported context.
  const domainCookies = await Promise.all(domains.map(domain =>
    chrome.cookies.getAll(providerCookieQuery(provider, domain))
  ));
  // Chrome permissions may be revoked while asynchronous cookie reads are
  // pending. Never return collected session material after consent changes.
  if (!await chrome.permissions.contains({origins:requiredOrigins})) {
    throw new Error("Provider host permissions were revoked during cookie collection.");
  }
  const loginHost = new URL(PROVIDER_LOGIN_URLS[provider]).hostname.toLowerCase();
  // Measurement only: partitioned snapshots still fail before any upload.
  // Raw scope keys exist only in this Chrome realm, never in diagnostics.
  const eligibleForDiagnostics = provider === "chatgpt" ? domainCookies.flat().filter(cookie => {
    const host = cookie.domain.replace(/^\./, "").toLowerCase();
    const hostOnly = !cookie.domain.startsWith(".");
    return domains.some(root => host === root || host.endsWith("." + root)) &&
      !(hostOnly && host !== loginHost && domains.includes(host));
  }) : null;
  const partitionCounts = eligibleForDiagnostics ? chatgptPartitionDiagnostics(eligibleForDiagnostics) : null;
  const partitionDetails = eligibleForDiagnostics ? chatgptPartitionDetails(eligibleForDiagnostics) : null;
  const all = [];
  for (const cookies of domainCookies) {
    for (const cookie of cookies) {
      const normalized = cookie.domain.replace(/^\./, "").toLowerCase();
      if (domains.some(root => normalized === root || normalized.endsWith("." + root))) {
        // A host-only cookie is only sent to its exact host. A host-only copy on
        // a provider root (for example `google.com`) therefore cannot
        // authenticate the provider origin (`gemini.google.com`), and uploading
        // it next to the domain-scoped twin forces the gateway to discard one.
        // Drop the unusable host-only root copy and keep the domain scope.
        const hostOnly = !cookie.domain.startsWith(".");
        if (hostOnly && normalized !== loginHost && domains.includes(normalized)) continue;
        // Apply the existing scope exclusion before validating attributes of
        // cookies that will never enter this provider's snapshot.
        // Partitioned cookies have an additional top-level-site scope.
        // Neither the relay snapshot schema nor the pinned Obscura jar can
        // restore that scope. Never flatten it into an ordinary cookie or
        // publish a partial provider snapshot. Do not reflect partitionKey.
        if (cookie.partitionKey != null) {
          const error = new Error("Unsupported browser cookie partition scope; existing gateway session was preserved.");
          if (partitionCounts) error.partitionCounts = partitionCounts;
          if (partitionDetails) error.partitionDetails = partitionDetails;
          throw error;
        }
        // Preserve browser cookie policy rather than silently replacing
        // SameSite=None/Strict with a default and persistent cookies with
        // session-only cookies on gateway restoration.
        const sameSite = {
          strict: "Strict", lax: "Lax", no_restriction: "None", unspecified: undefined
        };
        if (cookie.sameSite !== undefined &&
            !Object.prototype.hasOwnProperty.call(sameSite, cookie.sameSite)) {
          throw new Error("Unsupported browser cookie SameSite attribute; session snapshot was not sent.");
        }
        const expiry = cookie.session || cookie.expirationDate === undefined
          ? undefined : cookie.expirationDate;
        if (expiry !== undefined && (!Number.isFinite(expiry) || expiry < 0)) {
          throw new Error("Invalid browser cookie expiry; session snapshot was not sent.");
        }
        all.push({
          name: cookie.name, value: cookie.value, domain: cookie.domain,
          path: cookie.path || "/", secure: Boolean(cookie.secure), http_only: Boolean(cookie.httpOnly),
          ...(sameSite[cookie.sameSite] ? {same_site: sameSite[cookie.sameSite]} : {}),
          ...(expiry !== undefined ? {expires: expiry} : {})
        });
      }
    }
  }
  const deduped = new Map(all.map(cookie => [cookie.domain + "\n" + cookie.path + "\n" + cookie.name, cookie]));
  const cookiesOut = Array.from(deduped.values());
  // No cookies means no browser session; keep the existing "no_cookies" path.
  const local_storage = cookiesOut.length > 0 ? await providerLocalStorageSnapshot(provider) : {};
  return {cookies:cookiesOut, local_storage, ts:new Date().toISOString()};
}

async function cookieSnapshotVersion(snapshot, scope) {
  if (!crypto.subtle?.digest || typeof TextEncoder === "undefined") return null;
  const ordered = [...snapshot.cookies].sort((a, b) =>
    (a.domain + "/" + a.path + "/" + a.name).localeCompare(b.domain + "/" + b.path + "/" + b.name));
  // Qwen rotates its sign-in in allowlisted localStorage while cookies can
  // stay the same (#2156): the digest must change with it, or the rotation is
  // reported "unchanged" and the gateway keeps a revoked token. Providers
  // without allowlisted storage keep their existing cookie-only digest.
  const storage = snapshot.local_storage && typeof snapshot.local_storage === "object"
    ? Object.keys(snapshot.local_storage).sort().map(key => [key, String(snapshot.local_storage[key])])
    : [];
  const parts = storage.length > 0 ? [scope, ordered, storage] : [scope, ordered];
  const encoded = new TextEncoder().encode(JSON.stringify(parts));
  const bytes = new Uint8Array(await crypto.subtle.digest("SHA-256", encoded));
  return Array.from(bytes, byte => byte.toString(16).padStart(2, "0")).join("");
}

// Fixed, bounded timing categories. Stopwatch uses a monotonic clock when
// available; the callback receives only stage names and aggregate durations.
const SYNC_STAGE_MAX_MS = 120_000;
const SYNC_STAGE_NAMES = ["permission", "cookie_read", "digest", "upload"];
function createSyncPhaseClock(onProgress) {
  const now = () => globalThis.performance?.now?.() ?? Date.now();
  let stage = null;
  let startedAt = now();
  const durations = {};
  const publish = () => {
    if (typeof onProgress !== "function") return;
    // Progress reporting must never block a cookie transfer or make a
    // successful upload fail. Do not pass arbitrary values or objects.
    try { onProgress({phase:stage, durations_ms:{...durations}}); } catch (_) {}
  };
  const transition = next => {
    const current = now();
    if (stage !== null) {
      const elapsed = current - startedAt;
      durations[stage] = Math.max(0, Math.min(SYNC_STAGE_MAX_MS,
        Number.isFinite(elapsed) ? Math.floor(elapsed) : SYNC_STAGE_MAX_MS));
    }
    stage = SYNC_STAGE_NAMES.includes(next) ? next : null;
    startedAt = current;
    publish();
  };
  return {transition, finish:() => transition(null)};
}

// Local isolated callers share a promise queue; the Chrome worker supplies
// its broader consent-mutation queue so link/logout and digest updates have
// one storage writer. A failed mutation must not poison later providers.
let lastSnapshotVersionMutation = Promise.resolve();
function queueSnapshotVersionMutation(work) {
  const pending = lastSnapshotVersionMutation.catch(() => {}).then(work);
  lastSnapshotVersionMutation = pending.catch(() => {});
  return pending;
}

async function syncProvider(provider, {
  force = false, onProgress = null,
  snapshotVersionMutation = queueSnapshotVersionMutation
} = {}) {
  if (typeof provider !== "string" || !Object.hasOwn(PROVIDERS, provider)) {
    throw new Error("Unsupported provider.");
  }
  const {gateway, token, connectionMode, linkedProviders = [], providerLinkEpochs = {}} =
    await chrome.storage.local.get(["gateway", "token", "connectionMode", "linkedProviders", "providerLinkEpochs"]);
  // Chrome storage is not a typed trust boundary. A string containing a
  // provider name is NOT an owner-approved list of linked providers.
  if (!hasRelayConnection({gateway, token, connectionMode}) ||
      !Array.isArray(linkedProviders) || !linkedProviders.includes(provider)) return "skipped";
  const linkEpoch = providerLinkEpochs[provider];
  // Legacy pre-upgrade linked consent has no epoch. Invalid nonempty state
  // is not permission to silently bypass the epoch check.
  if (Object.hasOwn(providerLinkEpochs, provider) &&
      (typeof linkEpoch !== "string" || linkEpoch.length === 0)) return "skipped";
  const timing = createSyncPhaseClock(onProgress);
  timing.transition("permission");
  try {
  const snapshot = await providerCookieSnapshot(provider, () => timing.transition("cookie_read"));
  timing.transition("digest");
  // A permission/cookie read can await long enough for unpair, re-pair or
  // explicit provider unlink. Re-check ownership and consent immediately
  // before preparing the upload, and bind the relay fetch to that snapshot.
  const current = await chrome.storage.local.get(["gateway", "token", "connectionMode", "linkedProviders", "providerLinkEpochs"]);
  if (current.gateway !== gateway || current.token !== token ||
      current.connectionMode !== connectionMode ||
      (!Array.isArray(current.linkedProviders) || !current.linkedProviders.includes(provider)) ||
      current.providerLinkEpochs?.[provider] !== linkEpoch) return "skipped";
  // Missing permissions or an expired browser session must not overwrite a
  // previously valid gateway session with an empty snapshot.
  if (snapshot.cookies.length === 0) return "no_cookies";
  // Storage reads also await; recheck host consent at the final upload
  // boundary rather than relying only on the snapshot-time checks.
  const requiredOrigins = requiredProviderOrigins(provider);
  if (!await chrome.permissions.contains({origins:requiredOrigins})) {
    throw new Error("Provider host permissions were revoked before session sync.");
  }
  // Scope the stored snapshot digest to the consent generation. The same
  // cookies after an explicit logout/relink must not count as unchanged.
  const identity = gateway + "|" + relayIdentity({gateway, token, connectionMode}) +
    (provider === "chatgpt" ? "|profile:unpartitioned_credentials" : "");
  const version = await cookieSnapshotVersion(snapshot,
    linkEpoch === undefined ? identity : identity + "|consent:" + linkEpoch);
  const {relaySnapshotVersions = {}, providerLinkEpochs:latestEpochs = {}} =
    await chrome.storage.local.get(["relaySnapshotVersions", "providerLinkEpochs"]);
  if (latestEpochs[provider] !== linkEpoch) return "skipped";
  if (!force && version && relaySnapshotVersions[provider] === version) return "unchanged";
  timing.transition("upload");
  const response = await relayFetch("/relay/v1/session/" + encodeURIComponent(provider), {
    method:"POST", body:JSON.stringify(snapshot)
  }, {gateway, token, connectionMode, provider, linkEpoch});
  if (!response.ok && response.status === 409) {
    const failure = await response.json().catch(() => null);
    if (failure?.error?.code === "provider_uses_oauth") return "oauth_managed";
  }
  if (!response.ok && (response.status === 422 || response.status === 400)) {
    const failure = await response.json().catch(() => null);
    if (response.status === 422 && failure?.error?.code === "cookie_scope_conflict") {
      throw new Error("This session contains cookie scopes the gateway cannot preserve. Your saved session was kept. Try the gateway's dedicated login browser.");
    }
    if (response.status === 400 && failure?.error?.code === "session_missing_credentials") {
      throw new Error("No provider cookies reached the gateway. Sign in to the provider and retry linking.");
    }
    // The gateway names which validation refused the snapshot as a fixed
    // category (#2176). Show only a well-formed category, never other text.
    if (response.status === 400 && failure?.error?.code === "session_import_rejected") {
      const reason = typeof failure.error.reason === "string" && SESSION_REJECTION_REASON.test(failure.error.reason)
        ? failure.error.reason : "unspecified";
      throw new Error(sessionRejectedMessage(reason));
    }
  }
  if (!response.ok && (response.status === 504 || response.status === 500)) {
    let failure = null;
    try { failure = await response.json(); } catch {}
    if ((response.status === 504 && failure?.error?.code === "session_activation_timeout") ||
        (response.status === 500 && failure?.error?.code === "session_refresh_failed")) {
      // Encrypted persistence completed before the typed activation failure.
      // Do not cache this digest as activated or replay an uncertain upload.
      return "saved_activation_pending";
    }
  }
  if (!response.ok) throw new Error("Gateway rejected session update (" + response.status + "). Check vault mode and provider permissions.");
  if (version) {
    // Re-read and validate inside the shared writer, not before awaiting it.
    // Different providers can upload concurrently, while logout/relink can
    // rotate this provider's consent epoch. Never overwrite another digest.
    await snapshotVersionMutation(async () => {
      const latest = await chrome.storage.local.get([
        "gateway", "token", "connectionMode", "linkedProviders",
        "providerLinkEpochs", "relaySnapshotVersions"
      ]);
      if (latest.gateway !== gateway || latest.token !== token ||
          latest.connectionMode !== connectionMode ||
          (!Array.isArray(latest.linkedProviders) || !latest.linkedProviders.includes(provider)) ||
          latest.providerLinkEpochs?.[provider] !== linkEpoch) return;
      await chrome.storage.local.set({
        relaySnapshotVersions:{...(latest.relaySnapshotVersions || {}), [provider]:version}
      });
    });
  }
  return "uploaded";
  } finally {
    timing.finish();
  }
}

