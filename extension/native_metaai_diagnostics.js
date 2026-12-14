/* Fixed read-only Meta AI diagnostics for the native bridge (#1329, #1903).
 * Credentials, header values, bodies and URLs never leave the first-party page. */

// Serialized into the official page (MAIN world). Same contract as the
// gateway's METAAI_ACCOUNT_STATE_JS: Meta AI's own server-rendered viewer flags.
function probeMetaaiAccountFlags() {
  const origin = location.protocol === "https:" && location.hostname === "www.meta.ai";
  const result = {origin};
  if (!origin) return result;
  const chunks = [];
  const flight = self.__next_f;
  if (Array.isArray(flight)) {
    for (const entry of flight) if (Array.isArray(entry) && typeof entry[1] === "string") chunks.push(entry[1]);
  }
  if (!chunks.length) {
    for (const script of document.querySelectorAll("script:not([src])")) chunks.push(script.textContent || "");
  }
  for (const key of ["isAuthenticated", "isLoggedIn", "isLoggedOut"]) {
    const pattern = new RegExp('\\\\?"' + key + '\\\\?":(true|false)\\b', "g");
    const seen = new Set();
    for (const chunk of chunks) for (const match of chunk.matchAll(pattern)) seen.add(match[1]);
    result[key] = seen.size === 0 ? "absent" : (seen.size === 1 ? [...seen][0] : "conflict");
  }
  return result;
}

// Serialized into the official page (MAIN world): read the observer's records.
function readMetaaiGraphqlObservations() {
  if (location.protocol !== "https:" || location.hostname !== "www.meta.ai") return null;
  const records = globalThis[Symbol.for("chatGatewayMetaaiGraphqlObservations")];
  return Array.isArray(records) ? JSON.parse(JSON.stringify(records)) : null;
}

/** Same classification as the gateway's classify_metaai_account_state. */
function classifyMetaaiAccountFlags(observed) {
  if (!observed || observed.origin !== true) return "unknown";
  const flag = key => (["true", "false", "absent", "conflict"].includes(observed[key]) ? observed[key] : "absent");
  const a = flag("isAuthenticated"), i = flag("isLoggedIn"), o = flag("isLoggedOut");
  if (a === "true" && i === "true" && (o === "false" || o === "absent")) return "verified";
  if ((a === "false" || a === "absent") && ((i === "false" && (o === "true" || o === "absent")) || (i === "absent" && o === "true"))) return "unauthenticated";
  return "unknown";
}

const METAAI_OBSERVER_ID = "chat-gateway-metaai-graphql-observer";
const METAAI_OBSERVE_MS = 15000;

/* mode: "account" or "graphql_headers". `lease` re-checks that the native
 * port is still the owner before any tab is created or script injected. */
async function nativeMetaaiDiagnostic(mode, lease = async () => true) {
  const base = {provider: "metaai", context: "chrome_native_diagnostic", mode};
  const unknown = reason => ({...base, outcome: "unknown", reason});
  const keys = ["gateway", "token", "connectionMode", "linkedProviders", "providerLinkEpochs"];
  const firstParty = value => {
    try { const u = new URL(value); return u.protocol === "https:" && u.hostname === "www.meta.ai" && !u.port && !u.username && !u.password; }
    catch (_) { return false; }
  };
  const owned = (before, after) => hasRelayConnection(after) &&
    before.gateway === after.gateway && before.token === after.token &&
    before.connectionMode === after.connectionMode &&
    Array.isArray(after.linkedProviders) && after.linkedProviders.includes("metaai") &&
    before.providerLinkEpochs?.metaai === after.providerLinkEpochs?.metaai;
  let active = true, timer, created = null, registered = false;
  const closeOwnedTab = async id => {
    try { const tab = await chrome.tabs.get(id); if (tab && tab.active === false) await chrome.tabs.remove(id); }
    catch (_) { /* Never expose browser errors. */ }
  };
  const waitComplete = async tab => {
    const deadline = Date.now() + 15000;
    while (tab?.status !== "complete" && active && Date.now() < deadline) {
      await new Promise(resolve => setTimeout(resolve, 100));
      tab = await chrome.tabs.get(tab.id);
    }
    return tab;
  };
  const work = async () => {
    if (mode !== "account" && mode !== "graphql_headers") return unknown("unsupported_mode");
    const before = await chrome.storage.local.get(keys);
    if (!hasRelayConnection(before) || !Array.isArray(before.linkedProviders) ||
        !before.linkedProviders.includes("metaai")) return unknown("not_linked");
    const origins = requiredProviderOrigins("metaai");
    if (!await chrome.permissions.contains({origins})) return unknown("permission_missing");
    const snapshot = await relayDiagnostics(false);
    if (!active) return unknown("verification_timeout");
    const row = snapshot?.gateway?.providers?.filter(r => r?.provider === "metaai");
    if (!snapshot?.ok || row?.length !== 1) return unknown("verification_unavailable");
    if (row[0].enabled !== true) return unknown("provider_disabled");
    if (!chrome.tabs?.query || !chrome.tabs?.create || !chrome.scripting?.executeScript) return unknown("tab_unavailable");
    let tab = null;
    if (mode === "account") {
      const tabs = await chrome.tabs.query({url: ["https://www.meta.ai/*"]});
      tab = (Array.isArray(tabs) ? tabs : []).filter(t => Number.isSafeInteger(t?.id) && firstParty(t.url))
        .sort((a, b) => Number(b.active) - Number(a.active) || (b.lastAccessed || 0) - (a.lastAccessed || 0))[0] || null;
    } else {
      // Observe from document_start in a fresh tab only; unregistered below.
      if (!chrome.scripting.registerContentScripts) return unknown("tab_unavailable");
      if (!active || !await lease()) return unknown("source_changed");
      await chrome.scripting.registerContentScripts([{id: METAAI_OBSERVER_ID, matches: ["https://www.meta.ai/*"],
        js: ["metaai_graphql_observer.js"], runAt: "document_start", world: "MAIN", allFrames: false,
        persistAcrossSessions: false}]);
      registered = true;
    }
    if (!tab) {
      if (!active || !await lease()) return unknown("source_changed");
      tab = await chrome.tabs.create({url: "https://www.meta.ai/", active: false});
      if (Number.isSafeInteger(tab?.id)) created = tab.id;
      tab = await waitComplete(tab);
    }
    if (!active) return unknown("verification_timeout");
    if (!Number.isSafeInteger(tab?.id) || !firstParty(tab.url) || tab.status !== "complete") return unknown("tab_unavailable");
    const tabId = tab.id;
    if (mode === "graphql_headers") {
      await new Promise(resolve => setTimeout(resolve, METAAI_OBSERVE_MS));
      if (!active) return unknown("verification_timeout");
    }
    const midway = await chrome.storage.local.get(keys);
    if (!active || !owned(before, midway) || !await lease()) return unknown("source_changed");
    if (!await chrome.permissions.contains({origins})) return unknown("permission_missing");
    const runs = await chrome.scripting.executeScript({target: {tabId, allFrames: false}, world: "MAIN",
      func: mode === "account" ? probeMetaaiAccountFlags : readMetaaiGraphqlObservations});
    if (!active) return unknown("verification_timeout");
    const afterTab = await chrome.tabs.get(tabId);
    // The account verdict belongs to the document read; any navigation voids it.
    if (afterTab?.id !== tabId || !firstParty(afterTab.url) ||
        (mode === "account" && afterTab.url !== tab.url)) return unknown("source_changed");
    const value = Array.isArray(runs) && runs.length === 1 && runs[0]?.frameId === 0 ? runs[0].result : undefined;
    if (mode === "account") {
      const outcome = classifyMetaaiAccountFlags(value);
      return {...base, outcome, reason: outcome === "unknown" ? "flags_inconclusive" : "first_party_viewer_flags"};
    }
    if (!Array.isArray(value)) return unknown("observer_unavailable");
    return {...base, outcome: "observed", reason: value.length ? "graphql_observed" : "no_graphql_requests", records: value};
  };
  try {
    return await Promise.race([work(), new Promise(resolve => {
      timer = setTimeout(() => { active = false; resolve(unknown("verification_timeout")); }, 38000);
    })]);
  } catch (_) { return unknown("verification_unavailable"); }
  finally {
    active = false; clearTimeout(timer);
    if (registered) { try { await chrome.scripting.unregisterContentScripts({ids: [METAAI_OBSERVER_ID]}); } catch (_) {} }
    if (created !== null && chrome.tabs?.remove) await closeOwnedTab(created);
  }
}

/** Fixed-shape projection for the native port: enumerations, bounded header
 * names (lowercase token syntax) and HTTP statuses only. */
function projectNativeMetaaiDiagnostic(r) {
  const F = mode => ({provider: "metaai", context: "chrome_native_diagnostic", mode, outcome: "unknown", reason: "verification_unavailable"});
  const mode = r?.mode === "account" || r?.mode === "graphql_headers" ? r.mode : "unknown";
  if (!r || typeof r !== "object" || r.provider !== "metaai" || r.context !== "chrome_native_diagnostic" || mode === "unknown") return F(mode);
  const reasons = ["first_party_viewer_flags", "flags_inconclusive", "graphql_observed", "no_graphql_requests",
    "unsupported_mode", "not_linked", "permission_missing", "verification_timeout", "verification_unavailable",
    "provider_disabled", "tab_unavailable", "source_changed", "observer_unavailable", "busy"];
  const outcomes = mode === "account" ? ["verified", "unauthenticated", "unknown"] : ["observed", "unknown"];
  if (!reasons.includes(r.reason) || !outcomes.includes(r.outcome)) return F(mode);
  const out = {provider: "metaai", context: "chrome_native_diagnostic", mode, outcome: r.outcome, reason: r.reason};
  if (mode === "graphql_headers" && r.outcome === "observed") {
    if (!Array.isArray(r.records) || r.records.length > 50) return F(mode);
    out.records = r.records.map(rec => ({
      transport: rec?.transport === "xhr" ? "xhr" : "fetch",
      status: Number.isInteger(rec?.status) && rec.status >= 0 && rec.status <= 599 ? rec.status : null,
      headers: (Array.isArray(rec?.headers) ? rec.headers : []).filter(n => typeof n === "string" && /^[a-z0-9-]{1,64}$/.test(n)).slice(0, 40)
    }));
  }
  return out;
}
