const test = require("node:test");
const assert = require("node:assert/strict");
const vm = require("node:vm");
const fs = require("node:fs");
const path = require("node:path");
const source = fs.readFileSync(path.join(__dirname, "../native_metaai_diagnostics.js"), "utf8");
const observer = fs.readFileSync(path.join(__dirname, "../metaai_graphql_observer.js"), "utf8");

function fixture(options = {}) {
  const owner = {gateway: "http://127.0.0.1:8080", token: "PRIVATE", connectionMode: "local",
    linkedProviders: options.unlinked ? [] : ["metaai"], providerLinkEpochs: {metaai: "a"}};
  const calls = {execute: [], create: 0, remove: [], register: [], unregister: []};
  let reads = 0;
  const tab = {id: 7, url: "https://www.meta.ai/", status: "complete", active: false};
  const context = {URL, Date, Promise, Symbol, JSON,
    hasRelayConnection: s => !!s.gateway,
    requiredProviderOrigins: () => ["https://meta.ai/*", "https://*.meta.ai/*"],
    relayDiagnostics: async () => ({ok: true, gateway: {providers: [{provider: "metaai", enabled: options.enabled !== false}]}}),
    // The 38 s hard timeout never fires in tests; short waits resolve at once.
    setTimeout: (f, ms) => { if (ms < 38000) Promise.resolve().then(f); return 1; }, clearTimeout: () => {},
    chrome: {
      storage: {local: {get: async () => { reads++; return options.ownerChange && reads > 1 ? {...owner, token: "CHANGED"} : {...owner}; }}},
      permissions: {contains: async () => options.permission !== false},
      tabs: {
        query: async () => (options.existing ? [{...tab, id: 3, active: true}] : []),
        get: async id => ({...tab, id, ...(options.navigated ? {url: "https://www.meta.ai/c/PRIVATE"} : {})}),
        create: async spec => { calls.create++; assert.equal(spec.url, "https://www.meta.ai/"); assert.equal(spec.active, false); return {...tab}; },
        remove: async id => calls.remove.push(id)
      },
      scripting: {
        registerContentScripts: async scripts => calls.register.push(...scripts),
        unregisterContentScripts: async spec => calls.unregister.push(...spec.ids),
        executeScript: async spec => {
          calls.execute.push(spec.func.name);
          assert.equal(spec.world, "MAIN"); assert.equal(spec.target.allFrames, false);
          return [{frameId: 0, result: options.result}];
        }
      }
    }};
  vm.createContext(context); vm.runInContext(source, context);
  return {calls, context, run: mode => context.nativeMetaaiDiagnostic(mode, options.lease)};
}

test("classification matches the gateway's viewer-flag contract", () => {
  const {context} = fixture();
  const c = (a, i, o, origin = true) => context.classifyMetaaiAccountFlags({origin, isAuthenticated: a, isLoggedIn: i, isLoggedOut: o});
  assert.equal(c("true", "true", "false"), "verified");
  assert.equal(c("true", "true", "absent"), "verified");
  assert.equal(c("false", "false", "true"), "unauthenticated");
  assert.equal(c("absent", "absent", "true"), "unauthenticated");
  assert.equal(c("true", "false", "false"), "unknown");
  assert.equal(c("conflict", "true", "false"), "unknown");
  assert.equal(c("true", "true", "false", false), "unknown");
  assert.equal(context.classifyMetaaiAccountFlags(null), "unknown");
});

test("account check reuses an existing official tab and returns only the verdict", async () => {
  const f = fixture({existing: true, result: {origin: true, isAuthenticated: "true", isLoggedIn: "true", isLoggedOut: "false"}});
  const out = f.context.projectNativeMetaaiDiagnostic(await f.run("account"));
  assert.deepEqual({...out}, {provider: "metaai", context: "chrome_native_diagnostic", mode: "account", outcome: "verified", reason: "first_party_viewer_flags"});
  assert.deepEqual(f.calls.execute, ["probeMetaaiAccountFlags"]);
  assert.equal(f.calls.create, 0); assert.deepEqual(f.calls.remove, []); assert.equal(f.calls.register.length, 0);
});

test("graphql observation registers the observer only for a fresh inactive tab, then cleans up", async () => {
  const records = [{transport: "fetch", status: 403, headers: ["accept", "content-type"]},
    {transport: "xhr", status: 200, headers: ["x-asbd-id", "Bad Name", "SECRET VALUE"], value: "PRIVATE"}];
  const f = fixture({result: records});
  const out = f.context.projectNativeMetaaiDiagnostic(await f.run("graphql_headers"));
  assert.equal(out.outcome, "observed"); assert.equal(out.reason, "graphql_observed");
  assert.deepEqual(JSON.parse(JSON.stringify(out.records)), [
    {transport: "fetch", status: 403, headers: ["accept", "content-type"]},
    {transport: "xhr", status: 200, headers: ["x-asbd-id"]}]);
  assert.doesNotMatch(JSON.stringify(out), /PRIVATE|SECRET/);
  assert.equal(f.calls.register.length, 1);
  assert.equal(f.calls.register[0].world, "MAIN"); assert.equal(f.calls.register[0].runAt, "document_start");
  assert.deepEqual(Array.from(f.calls.register[0].matches), ["https://www.meta.ai/*"]);
  assert.deepEqual(f.calls.unregister, ["chat-gateway-metaai-graphql-observer"]);
  assert.equal(f.calls.create, 1); assert.deepEqual(f.calls.remove, [7]);
  assert.deepEqual(f.calls.execute, ["readMetaaiGraphqlObservations"]);
});

test("consent, permission, enabled state, owner and navigation fence the check", async () => {
  for (const [options, reason] of [[{unlinked: true}, "not_linked"], [{permission: false}, "permission_missing"],
    [{enabled: false}, "provider_disabled"], [{ownerChange: true}, "source_changed"],
    [{lease: async () => false}, "source_changed"], [{existing: true, navigated: true}, "source_changed"]]) {
    const f = fixture({...options, result: {origin: true, isAuthenticated: "true", isLoggedIn: "true", isLoggedOut: "false"}});
    const out = await f.run("account");
    assert.equal(out.outcome, "unknown", reason); assert.equal(out.reason, reason);
  }
  const f = fixture({ownerChange: true, result: []});
  assert.equal((await f.run("graphql_headers")).reason, "source_changed");
  assert.deepEqual(f.calls.unregister, ["chat-gateway-metaai-graphql-observer"], "observer removed on every path");
  assert.deepEqual(f.calls.remove, [7], "own tab closed on every path");
});

test("projection rejects unknown shapes", () => {
  const {context} = fixture();
  for (const bad of [null, {}, {provider: "chatgpt", context: "chrome_native_diagnostic", mode: "account", outcome: "verified", reason: "first_party_viewer_flags"},
    {provider: "metaai", context: "chrome_native_diagnostic", mode: "account", outcome: "verified", reason: "PRIVATE"},
    {provider: "metaai", context: "chrome_native_diagnostic", mode: "graphql_headers", outcome: "observed", reason: "graphql_observed", records: new Array(51).fill({})}]) {
    assert.equal(context.projectNativeMetaaiDiagnostic(bad).reason, "verification_unavailable");
  }
});

test("observer records graphql POST header names and statuses only, passing requests through", async () => {
  const seen = [];
  class FakeHeaders { constructor(init) { this.m = new Map(Object.entries(init || {}).map(([k, v]) => [k.toLowerCase(), v])); } forEach(f) { this.m.forEach((v, k) => f(v, k)); } }
  class FakeRequest { constructor(url, init) { this.url = url; this.method = init?.method || "GET"; this.headers = new FakeHeaders(init?.headers); } }
  class FakeXHR {
    constructor() { this.listeners = {}; }
    open() {} setRequestHeader() {} send() { this.status = 200; this.listeners.loadend?.(); }
    addEventListener(name, f) { this.listeners[name] = f; }
  }
  const page = {URL, Set, WeakMap, Symbol, Object, String, Array,
    location: {protocol: "https:", hostname: "www.meta.ai", href: "https://www.meta.ai/", origin: "https://www.meta.ai"},
    Headers: FakeHeaders, Request: FakeRequest, XMLHttpRequest: FakeXHR,
    fetch: async (input, init) => { seen.push(init?.body); return {status: 403}; }};
  page.globalThis = page;
  vm.createContext(page); vm.runInContext(observer, page);
  await page.fetch("/api/graphql", {method: "POST", headers: {"Content-Type": "application/x-www-form-urlencoded", "X-FB-LSD": "SECRET"}, body: "PRIVATE"});
  await page.fetch("/api/other", {method: "POST", headers: {"x-ignored": "1"}});
  await page.fetch("/api/graphql", {headers: {"x-get": "1"}});
  const xhr = new page.XMLHttpRequest();
  xhr.open("POST", "https://www.meta.ai/api/graphql"); xhr.setRequestHeader("X-ASBD-ID", "SECRET"); xhr.send("PRIVATE");
  await new Promise(resolve => setImmediate(resolve));
  const records = page[Symbol.for("chatGatewayMetaaiGraphqlObservations")];
  assert.deepEqual(JSON.parse(JSON.stringify(records)), [
    {transport: "fetch", headers: ["content-type", "x-fb-lsd"], status: 403},
    {transport: "xhr", headers: ["x-asbd-id"], status: 200}]);
  assert.doesNotMatch(JSON.stringify(records), /SECRET|PRIVATE/);
  assert.deepEqual(seen, ["PRIVATE", undefined, undefined], "requests pass through unchanged");
});
