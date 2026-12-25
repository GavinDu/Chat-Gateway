const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");
const { webcrypto } = require("node:crypto");
const { TextEncoder } = require("node:util");

function loadShared(cookieFixtures = [], hasAllPermissions = true, storageValues = {}, hooks = {}) {
  let cookieReads = 0;
  const cookieQueries = [];
  const fetchCalls = [];
  const context = {
    URL,
    Headers,
    crypto: webcrypto,
    TextEncoder,
    AbortController,
    performance: hooks.performance || {now: () => Date.now()},
    setTimeout: hooks.setTimeout || setTimeout,
    clearTimeout: hooks.clearTimeout || clearTimeout,
    fetch: async (url, options) => {
      fetchCalls.push({url, options});
      if (hooks.onFetch) return hooks.onFetch(url, options);
      return hooks.fetchResponse || {ok:true, status:200};
    },
    chrome: {
      cookies: {
        // Return the full fixture set to simulate a permissive/misbehaving
        // browser API; providerCookieSnapshot must still enforce its own scope.
        getAll: async query => {
          const {domain,partitionKey}=query;
          cookieReads += 1;
          cookieQueries.push({domain,partitionKey});
          if (hooks.onCookieRead) await hooks.onCookieRead(storageValues, domain);
          return hooks.cookieQueryResponse ? hooks.cookieQueryResponse(query, cookieFixtures) : cookieFixtures;
        }
      },
      permissions: {
        contains: async ({origins}) => {
          if (hooks.onPermissionCheck) await hooks.onPermissionCheck(origins, storageValues);
          return hooks.hasPermissions ? hooks.hasPermissions(origins, storageValues) : hasAllPermissions;
        }
      },
      tabs: hooks.tabs,
      scripting: hooks.scripting,
      storage: { local: {
        get: async () => storageValues,
        set: async update => {
          if (hooks.onStorageSet) return hooks.onStorageSet(update, storageValues);
          Object.assign(storageValues, update);
        }
      } }
    }
  };
  vm.createContext(context);
  const source = fs.readFileSync(require.resolve("../shared.js"), "utf8");
  vm.runInContext(source + "\nglobalThis.__testApi = { normalizeGateway, providerCookieSnapshot, relayFetch, syncProvider, PROVIDERS, classifyChatgptPartitionKey, cookieSnapshotVersion };", context);
  return { ...context.__testApi, getCookieReads: () => cookieReads,
    getCookieQueries: () => cookieQueries, fetchCalls };
}

test("gateway normalization accepts local HTTP and explicit HTTPS origins", () => {
  const api = loadShared();
  assert.equal(api.normalizeGateway("http://127.0.0.1:8080"), "http://127.0.0.1:8080");
  assert.equal(api.normalizeGateway("http://localhost:3000/"), "http://localhost:3000");
  assert.equal(api.normalizeGateway("http://[::1]:8080"), "http://[::1]:8080");
  assert.equal(api.normalizeGateway("https://gateway.example.com"), "https://gateway.example.com");
});

test("gateway normalization rejects remote HTTP and malformed HTTPS origins", () => {
  const api = loadShared();
  for (const value of [
    "http://gateway.example",
    "https://gateway.example.com/path",
    "https://user:pass@gateway.example.com",
    "http://localhost.attacker.example",
    "http://127.0.0.2:8080",
    "file:///tmp/gateway"
  ]) {
    assert.throws(() => api.normalizeGateway(value), undefined, value);
  }
});

test("relayFetch rejects a remote gateway value restored from extension storage", async () => {
  const api = loadShared([], true, {
    gateway: "http://attacker.example",
    token: "relay-secret"
  });

  await assert.rejects(
    () => api.relayFetch("/relay/v1/session/chatgpt", {method:"POST", body:"{}"}),
    /Gateway URL must be local HTTP or an explicitly configured HTTPS remote origin/
  );
  assert.equal(api.fetchCalls.length, 0, "no request or relay token may reach a remote host");
});



test("relayFetch refuses to send the install token when exact HTTPS host permission is absent", async () => {
  const api = loadShared([], false, {
    gateway: "https://attacker.example",
    token: "relay-secret"
  });
  await assert.rejects(
    () => api.relayFetch("/relay/v1/status"),
    /Gateway host permission is missing/
  );
  assert.equal(api.fetchCalls.length, 0);
});

test("relayFetch supports an HTTPS gateway without weakening the HTTP loopback rule", async () => {
  const api = loadShared([], true, {
    gateway: "https://gateway.example.com",
    token: "relay-secret"
  });
  await api.relayFetch("/relay/v1/status");
  assert.equal(api.fetchCalls.length, 1);
  assert.equal(api.fetchCalls[0].url, "https://gateway.example.com/relay/v1/status");
  assert.equal(api.fetchCalls[0].options.headers.get("Authorization"), "Bearer relay-secret");
  assert.equal(api.fetchCalls[0].options.cache, "no-store");
  assert.equal(api.fetchCalls[0].options.redirect, "error");
});

test("relayFetch refuses authority-confused and non-API paths before credential dispatch", async () => {
  const api = loadShared([], true, {
    gateway:"https://gateway.example.com", token:"synthetic-install-token",
    connectionMode:"remote"
  });
  const invalid = [
    "@attacker.example/relay/v1/status",
    "//attacker.example/relay/v1/status",
    "https://attacker.example/relay/v1/status",
    "/outside/relay",
    "/relay/v1/../admin",
    "/relay/v1/%2e%2e/admin",
    "/relay/v1/status?token=secret",
    "/relay/v1/status#fragment",
    "/relay/v1/status\\unexpected",
    "/relay/v1/status" + String.fromCharCode(0),
    null
  ];
  for (const path of invalid) {
    await assert.rejects(
      () => api.relayFetch(path, {method:"POST", body:"synthetic-cookie-snapshot"}),
      /Invalid relay API path/,
      String(path)
    );
  }
  assert.equal(api.fetchCalls.length, 0,
    "invalid path must not dispatch a bearer token or cookie snapshot");
});

test("strict relay API path keeps valid status and session calls on configured origin", async () => {
  const api = loadShared([], true, {
    gateway:"https://gateway.example.com", token:"synthetic-install-token",
    connectionMode:"remote"
  });
  await api.relayFetch("/relay/v1/diagnostics", {method:"POST",body:"{}"});
  await api.relayFetch("/relay/v1/session/chatgpt", {
    method:"DELETE",body:"{}"
  });
  assert.equal(api.fetchCalls.length, 2);
  assert.deepEqual(api.fetchCalls.map(call => call.url), [
    "https://gateway.example.com/relay/v1/diagnostics",
    "https://gateway.example.com/relay/v1/session/chatgpt"
  ]);
  for (const call of api.fetchCalls) {
    assert.equal(new URL(call.url).origin, "https://gateway.example.com");
    assert.equal(call.options.headers.get("Authorization"),
      "Bearer synthetic-install-token");
    assert.equal(call.options.redirect, "error");
  }
});

test("a caller cannot override the no-redirect policy on credentialed relay requests", async () => {
  const api = loadShared([], true, {
    gateway: "https://gateway.example.com",
    token: "relay-secret"
  });
  await api.relayFetch("/relay/v1/status", {method:"POST", body:"{}", redirect:"follow"});
  assert.equal(api.fetchCalls.length, 1);
  assert.equal(api.fetchCalls[0].options.redirect, "error");
});

test("an already-cancelled owner never dispatches a relay cookie snapshot", async () => {
  const controller = new AbortController();
  controller.abort();
  const api = loadShared([], true, {
    gateway: "http://127.0.0.1:8080", connectionMode: "local"
  });
  await assert.rejects(
    () => api.relayFetch("/relay/v1/session/chatgpt", {
      method:"POST", body:"private-cookie-snapshot", signal:controller.signal
    }),
    error => {
      assert.match(error.message, /Gateway request cancelled/);
      assert.doesNotMatch(error.message, /cookie|private-cookie-snapshot|timed out/i);
      return true;
    }
  );
  assert.equal(api.fetchCalls.length, 0, "an aborted owner may not dispatch even a single fetch");
});

test("owner cancellation aborts one pending relay POST without a false timeout or secret leak", async () => {
  const controller = new AbortController();
  const api = loadShared([], true, {
    gateway: "http://127.0.0.1:8080", connectionMode: "local"
  }, {
    onFetch(_url, options) {
      return new Promise((_resolve, reject) => {
        options.signal.addEventListener("abort", () =>
          reject(new Error("raw upstream failure cookie=private-secret")), {once:true});
      });
    }
  });
  const pending = api.relayFetch("/relay/v1/session/chatgpt", {
    method:"POST", body:"private-cookie-snapshot", signal:controller.signal
  });
  for (let i = 0; i < 8 && !api.fetchCalls.length; i++) {
    await new Promise(resolve => setImmediate(resolve));
  }
  assert.equal(api.fetchCalls.length, 1);
  controller.abort();
  await assert.rejects(pending, error => {
    assert.match(error.message, /Gateway request cancelled/);
    assert.doesNotMatch(error.message, /timed out|private-secret|cookie=/i);
    return true;
  });
  assert.equal(api.fetchCalls.length, 1, "ambiguous POST must never auto-replay");
  assert.equal(api.fetchCalls[0].options.signal.aborted, true);
});

test("relay fetch aborts a stalled credential import without replaying it", async () => {
  let timeout;
  let cleared = false;
  const api = loadShared([], true, {
    gateway: "http://127.0.0.1:8080",
    token: "relay-secret"
  }, {
    setTimeout(callback, delay) {
      timeout = {callback, delay};
      return 42;
    },
    clearTimeout(id) {
      assert.equal(id, 42);
      cleared = true;
    },
    onFetch(_url, options) {
      return new Promise((_resolve, reject) => {
        options.signal.addEventListener("abort", () => reject(new Error("aborted")), {once:true});
      });
    }
  });

  const request = api.relayFetch("/relay/v1/session/chatgpt", {method:"POST", body:"{}"});
  for (let i = 0; i < 8 && !timeout; i++) await new Promise(resolve => setImmediate(resolve));
  assert.equal(timeout?.delay, 60_000);
  assert.equal(api.fetchCalls.length, 1);
  timeout.callback();
  await assert.rejects(request, /session may have changed\. Check provider status before retrying/);
  assert.equal(api.fetchCalls.length, 1, "ambiguous writes must not be replayed");
  assert.equal(api.fetchCalls[0].options.signal.aborted, true);
  assert.equal(cleared, true, "the timeout must be cleared after abort");
});

test("provider cookie reads for separate domains run concurrently after permission consent", async () => {
  const pendingDomains = [];
  let releaseRead;
  const readGate = new Promise(resolve => { releaseRead = resolve; });
  const api = loadShared([
    {name:"one",value:"safe",domain:".chatgpt.com",path:"/",secure:true,httpOnly:true},
    {name:"two",value:"safe",domain:".openai.com",path:"/",secure:true,httpOnly:true}
  ], true, {}, {
    onCookieRead: async (_storage, domain) => {
      pendingDomains.push(domain);
      await readGate;
    }
  });
  const snapshot = api.providerCookieSnapshot("chatgpt");
  try {
    for (let i = 0; i < 8 && pendingDomains.length < 2; i++) {
      await new Promise(resolve => setImmediate(resolve));
    }
    assert.deepEqual(pendingDomains, ["chatgpt.com", "openai.com"],
      "both consented domain reads should start without waiting for the other");
  } finally {
    releaseRead();
  }
  const result = await snapshot;
  assert.deepEqual(
    JSON.parse(JSON.stringify(result.cookies.map(cookie => cookie.name).sort())),
    ["one", "two"]
  );
});

test("failed parallel cookie read never produces a partial snapshot", async () => {
  const api = loadShared([
    {name:"one",value:"safe",domain:".chatgpt.com",path:"/",secure:true,httpOnly:true}
  ], true, {
    gateway:"http://127.0.0.1:8080",token:"relay-secret",linkedProviders:["chatgpt"]
  }, {
    onCookieRead: async (_storage, domain) => {
      if (domain === "openai.com") throw new Error("synthetic cookie store unavailable");
    }
  });
  await assert.rejects(() => api.syncProvider("chatgpt"), /synthetic cookie store unavailable/);
  assert.equal(api.fetchCalls.length, 0, "a partial snapshot must not reach the gateway");
});

test("provider cookie snapshot excludes cookies outside that provider's domain roots", async () => {
  const fixtures = [
    { name: "session", value: "keep", domain: ".chatgpt.com", path: "/", secure: true, httpOnly: true },
    { name: "auth", value: "keep", domain: "accounts.openai.com", path: "/", secure: true, httpOnly: true },
    { name: "mail", value: "drop", domain: ".gmail.com", path: "/", secure: true, httpOnly: true },
    { name: "spoof", value: "drop", domain: ".openai.com.attacker.example", path: "/", secure: true, httpOnly: true }
  ];
  const api = loadShared(fixtures);
  const snapshot = await api.providerCookieSnapshot("chatgpt");
  assert.deepEqual(JSON.parse(JSON.stringify(snapshot.cookies.map(cookie => cookie.name).sort())), ["auth", "session"]);
  assert.equal(snapshot.local_storage && Object.keys(snapshot.local_storage).length, 0);
});

test("gemini snapshot drops host-only root duplicates but keeps the domain scope", async () => {
  const fixtures = [
    { name: "SID", value: "host-root", domain: "google.com", path: "/", secure: true, httpOnly: true },
    { name: "SID", value: "domain-root", domain: ".google.com", path: "/", secure: true, httpOnly: true },
    { name: "SID", value: "host-login", domain: "gemini.google.com", path: "/", secure: true, httpOnly: true },
    { name: "NID", value: "host-subdomain", domain: "accounts.google.com", path: "/", secure: true, httpOnly: true }
  ];
  const api = loadShared(fixtures);
  const snapshot = await api.providerCookieSnapshot("gemini");
  const cookies = snapshot.cookies.map(cookie => [cookie.domain, cookie.value]);
  assert.deepEqual(JSON.parse(JSON.stringify(cookies)), [
    [".google.com", "domain-root"],
    ["gemini.google.com", "host-login"],
    ["accounts.google.com", "host-subdomain"]
  ]);
});

test("chatgpt snapshot keeps host-only login-host and auth-subdomain cookies", async () => {
  const fixtures = [
    { name: "session", value: "root-host", domain: "chatgpt.com", path: "/", secure: true, httpOnly: true },
    { name: "session", value: "root-domain", domain: ".chatgpt.com", path: "/", secure: true, httpOnly: true },
    { name: "auth", value: "subdomain-host", domain: "auth.openai.com", path: "/", secure: true, httpOnly: true }
  ];
  const api = loadShared(fixtures);
  const snapshot = await api.providerCookieSnapshot("chatgpt");
  const cookies = snapshot.cookies.map(cookie => [cookie.domain, cookie.value]);
  assert.deepEqual(JSON.parse(JSON.stringify(cookies)), [
    ["chatgpt.com", "root-host"],
    [".chatgpt.com", "root-domain"],
    ["auth.openai.com", "subdomain-host"]
  ]);
});

test("Manus relay only collects consented manus.im cookies", async () => {
  const cookies = [
    {name:"session",value:"manus-session",domain:".manus.im",path:"/",secure:true,httpOnly:true},
    {name:"api",value:"manus-api",domain:"api.manus.im",path:"/",secure:true,httpOnly:true},
    {name:"spoof",value:"evil",domain:".manus.im.evil.example",path:"/",secure:true,httpOnly:true},
    {name:"other",value:"cross-provider",domain:".chatgpt.com",path:"/",secure:true,httpOnly:true}
  ];
  const api = loadShared(cookies);
  assert.deepEqual(JSON.parse(JSON.stringify(api.PROVIDERS.manus)), ["manus.im"]);
  const snapshot = await api.providerCookieSnapshot("manus");
  assert.deepEqual(JSON.parse(JSON.stringify(snapshot.cookies.map(cookie => cookie.name).sort())), ["api", "session"]);
  assert.equal(snapshot.local_storage && Object.keys(snapshot.local_storage).length, 0);
});

test("Manus snapshots fail closed without exact host permission", async () => {
  const api = loadShared([], false);
  await assert.rejects(
    () => api.providerCookieSnapshot("manus"),
    /Missing provider host permissions/
  );
  assert.equal(api.getCookieReads(), 0);
});

test("partial provider host permissions reject cookie snapshot before reading cookies", async () => {
  const api = loadShared([], false);
  await assert.rejects(
    () => api.providerCookieSnapshot("chatgpt"),
    /Missing provider host permissions/
  );
  assert.equal(api.getCookieReads(), 0, "cookie data must not be read when permissions are incomplete");
});

test("unsupported provider cannot be used to collect a cookie snapshot", async () => {
  const api = loadShared();
  await assert.rejects(() => api.providerCookieSnapshot("unknown"));
});


test("empty cookie snapshot never overwrites an existing linked gateway session", async () => {
  const api = loadShared([], true, {
    gateway: "http://127.0.0.1:8080",
    token: "relay-secret",
    linkedProviders: ["chatgpt"]
  });

  const status = await api.syncProvider("chatgpt");
  assert.equal(status, "no_cookies", "silent skip is not a successful upload");

  assert.equal(api.fetchCalls.length, 0, "an empty browser snapshot must not revoke a valid gateway session");
});

test("linked provider sync sends its cookie snapshot only to the configured local gateway", async () => {
  const api = loadShared([
    { name: "session", value: "session-secret", domain: ".chatgpt.com", path: "/", secure: true, httpOnly: true }
  ], true, {
    gateway: "http://127.0.0.1:8080",
    token: "relay-secret",
    linkedProviders: ["chatgpt"]
  });

  const status = await api.syncProvider("chatgpt");
  assert.equal(status, "uploaded");

  assert.equal(api.fetchCalls.length, 1);
  assert.equal(api.fetchCalls[0].url, "http://127.0.0.1:8080/relay/v1/session/chatgpt");
  assert.equal(api.fetchCalls[0].options.headers.get("Authorization"), "Bearer relay-secret");
  const body = JSON.parse(api.fetchCalls[0].options.body);
  assert.equal(body.cookies.length, 1);
  assert.equal(body.cookies[0].value, "session-secret");
  assert.equal(api.fetchCalls[0].options.cache, "no-store");
  assert.equal(api.fetchCalls[0].options.redirect, "error");
});

test("two linked providers sync only their own cookie domains", async () => {
  const api = loadShared([
    { name: "chatgpt-session", value: "chatgpt-secret", domain: ".chatgpt.com", path: "/", secure: true, httpOnly: true },
    { name: "claude-session", value: "claude-secret", domain: ".claude.ai", path: "/", secure: true, httpOnly: true },
    { name: "lookalike", value: "attacker-secret", domain: ".evilchatgpt.com", path: "/", secure: true, httpOnly: true }
  ], true, {
    gateway: "http://127.0.0.1:8080",
    token: "relay-secret",
    linkedProviders: ["chatgpt", "claude"]
  });

  await api.syncProvider("chatgpt");
  await api.syncProvider("claude");

  assert.equal(api.fetchCalls.length, 2);
  const chatgpt = JSON.parse(api.fetchCalls[0].options.body);
  const claude = JSON.parse(api.fetchCalls[1].options.body);
  assert.equal(api.fetchCalls[0].url, "http://127.0.0.1:8080/relay/v1/session/chatgpt");
  assert.equal(api.fetchCalls[1].url, "http://127.0.0.1:8080/relay/v1/session/claude");
  assert.equal(chatgpt.cookies.length, 1);
  assert.equal(chatgpt.cookies[0].value, "chatgpt-secret");
  assert.equal(claude.cookies.length, 1);
  assert.equal(claude.cookies[0].value, "claude-secret");
  assert.ok(!JSON.stringify(chatgpt).includes("claude-secret"));
  assert.ok(!JSON.stringify(claude).includes("chatgpt-secret"));
  assert.ok(!JSON.stringify(chatgpt).includes("attacker-secret"));
  assert.ok(!JSON.stringify(claude).includes("attacker-secret"));
});

test("unlinked provider sync does not read or transmit cookies", async () => {
  const api = loadShared([
    { name: "session", value: "session-secret", domain: ".chatgpt.com", path: "/", secure: true, httpOnly: true }
  ], true, {
    gateway: "http://127.0.0.1:8080",
    token: "relay-secret",
    linkedProviders: []
  });

  await api.syncProvider("chatgpt");

  assert.equal(api.getCookieReads(), 0);
  assert.equal(api.fetchCalls.length, 0);
});

test("same-gateway unlink/relink during cookie read rejects old link epoch", async () => {
  const storage = {
    gateway:"http://127.0.0.1:8080", connectionMode:"local",
    linkedProviders:["chatgpt"], providerLinkEpochs:{chatgpt:"consent-old"}
  };
  const api = loadShared([
    {name:"session",value:"synthetic",domain:".chatgpt.com",path:"/",secure:true}
  ], true, storage, {
    onCookieRead: () => {
      storage.linkedProviders = [];
      storage.providerLinkEpochs = {chatgpt:"revoked"};
      storage.linkedProviders = ["chatgpt"];
      storage.providerLinkEpochs = {chatgpt:"consent-new"};
    }
  });
  assert.equal(await api.syncProvider("chatgpt"),"skipped");
  assert.equal(api.fetchCalls.length,0,
    "old snapshot cannot upload even when same gateway and consent list reappear");
});

test("same-gateway consent revocation at final relay host permission check blocks POST", async () => {
  const storage = {
    gateway:"http://127.0.0.1:8080",connectionMode:"local",
    linkedProviders:["chatgpt"],providerLinkEpochs:{chatgpt:"consent-old"}
  };
  const api = loadShared([
    {name:"session",value:"synthetic",domain:".chatgpt.com",path:"/",secure:true}
  ], true, storage, {
    onPermissionCheck: origins => {
      if (origins.some(origin => origin.startsWith("http://127.0.0.1"))) {
        storage.providerLinkEpochs = {chatgpt:"consent-new"};
      }
    }
  });
  await assert.rejects(() => api.syncProvider("chatgpt"),
    /consent or gateway connection changed/);
  assert.equal(api.fetchCalls.length,0,
    "gateway host permission await must not let stale cookies cross the upload boundary");
});

test("same cookies after re-link require fresh upload rather than inherited digest", async () => {
  const storage = {
    gateway:"http://127.0.0.1:8080",connectionMode:"local",
    linkedProviders:["chatgpt"],providerLinkEpochs:{chatgpt:"link-a"}
  };
  const api = loadShared([
    {name:"session",value:"synthetic",domain:".chatgpt.com",path:"/",secure:true}
  ], true, storage);
  assert.equal(await api.syncProvider("chatgpt"),"uploaded");
  const first = storage.relaySnapshotVersions.chatgpt;
  assert.equal(await api.syncProvider("chatgpt"),"unchanged");
  storage.providerLinkEpochs = {chatgpt:"link-b"};
  assert.equal(await api.syncProvider("chatgpt"),"uploaded");
  assert.notEqual(storage.relaySnapshotVersions.chatgpt,first);
  assert.equal(api.fetchCalls.length,2);
});

test("post-POST old consent response cannot replace new provider digest", async () => {
  const storage = {
    gateway:"http://127.0.0.1:8080",connectionMode:"local",
    linkedProviders:["chatgpt"],providerLinkEpochs:{chatgpt:"link-a"}
  };
  const api = loadShared([
    {name:"session",value:"synthetic",domain:".chatgpt.com",path:"/",secure:true}
  ], true, storage, {
    onFetch: async () => {
      storage.providerLinkEpochs = {chatgpt:"link-b"};
      return {ok:true,status:200};
    }
  });
  assert.equal(await api.syncProvider("chatgpt"),"uploaded");
  assert.equal(storage.relaySnapshotVersions,undefined,
    "a completed old HTTP request is not a current-link snapshot cache hit");
});

test("provider sync never uploads old cookies to a newly paired gateway", async () => {
  const storage = {
    gateway: "http://127.0.0.1:8080",
    token: "old-install-token",
    linkedProviders: ["chatgpt"]
  };
  const api = loadShared([
    {name:"session",value:"synthetic-cookie",domain:".chatgpt.com",path:"/",secure:true}
  ], true, storage, {
    onCookieRead: () => {
      storage.gateway = "https://new-gateway.example";
      storage.token = "new-install-token";
      storage.linkedProviders = ["chatgpt"];
    }
  });
  await api.syncProvider("chatgpt");
  assert.equal(api.fetchCalls.length, 0,
    "a pending old-pairing snapshot must not be sent to a newly paired gateway");
});

test("provider unlink during a cookie read prevents stale background uploads", async () => {
  const storage = {
    gateway: "http://127.0.0.1:8080",
    token: "old-install-token",
    linkedProviders: ["chatgpt"]
  };
  const api = loadShared([
    {name:"session",value:"synthetic-cookie",domain:".chatgpt.com",path:"/",secure:true}
  ], true, storage, {
    onCookieRead: () => { storage.linkedProviders = []; }
  });
  await api.syncProvider("chatgpt");
  assert.equal(api.fetchCalls.length, 0);
});

test("late consent revocation during relay permission check blocks cookie upload", async () => {
  const storage = {
    gateway: "http://127.0.0.1:8080",
    token: "old-install-token",
    linkedProviders: ["chatgpt"]
  };
  const api = loadShared([
    {name:"session",value:"synthetic-cookie",domain:".chatgpt.com",path:"/",secure:true}
  ], true, storage, {
    onPermissionCheck: origins => {
      if (origins.some(origin => origin.startsWith("http://127.0.0.1"))) {
        storage.linkedProviders = [];
      }
    }
  });
  await assert.rejects(() => api.syncProvider("chatgpt"), /consent or gateway connection changed/);
  assert.equal(api.fetchCalls.length, 0);
});

test("revoked provider permission during cookie collection prevents any snapshot", async () => {
  const state = {permissionGranted:true};
  const api = loadShared([
    {name:"session",value:"synthetic-only",domain:".chatgpt.com",path:"/",secure:true}
  ], true, state, {
    onCookieRead: () => { state.permissionGranted = false; },
    hasPermissions: origins => origins.every(origin => origin.startsWith("https://"))
      ? state.permissionGranted : true
  });
  await assert.rejects(
    () => api.providerCookieSnapshot("chatgpt"),
    /permissions were revoked during cookie collection/
  );
  assert.ok(api.getCookieReads() > 0);
  assert.equal(api.fetchCalls.length, 0);
});

test("revoked provider permission at upload boundary blocks previously captured cookies", async () => {
  let providerChecks = 0;
  const state = {
    gateway:"http://127.0.0.1:8080",
    token:"relay-secret",
    linkedProviders:["chatgpt"]
  };
  const api = loadShared([
    {name:"session",value:"synthetic-only",domain:".chatgpt.com",path:"/",secure:true}
  ], true, state, {
    hasPermissions: origins => {
      if (origins.every(origin => origin.startsWith("https://"))) {
        providerChecks += 1;
        return providerChecks < 3;
      }
      return true;
    }
  });
  await assert.rejects(
    () => api.syncProvider("chatgpt"),
    /permissions were revoked before session sync/
  );
  assert.equal(providerChecks, 3);
  assert.equal(api.fetchCalls.length, 0, "revoked consent must block credential uploads");
});

test("provider host permission revoked during gateway check prevents cookie POST", async () => {
  const storage = {
    gateway:"http://127.0.0.1:8080", connectionMode:"local",
    linkedProviders:["chatgpt"], providerLinkEpochs:{chatgpt:"owner-consent"}
  };
  let providerPermission = true;
  const api = loadShared([
    {name:"session", value:"synthetic-only", domain:".chatgpt.com", path:"/", secure:true}
  ], true, storage, {
    onPermissionCheck: origins => {
      // Capture, cookie reads, digest and the earlier pre-upload provider
      // check all succeeded. Revocation happens in the awaited GATEWAY
      // origin check inside relayFetch, before its final POST dispatch.
      if (origins.some(origin => origin.startsWith("http://127.0.0.1"))) {
        providerPermission = false;
      }
    },
    hasPermissions: origins => origins.every(origin => origin.startsWith("https://"))
      ? providerPermission : true
  });
  await assert.rejects(() => api.syncProvider("chatgpt"),
    /Provider host permissions were revoked before relay upload/);
  assert.equal(api.getCookieReads() > 0, true,
    "consent revocation here must occur after a real snapshot was collected");
  assert.equal(api.fetchCalls.length, 0,
    "revoked browser host permission cannot authorize later cookie POST");
  assert.equal(storage.relaySnapshotVersions, undefined,
    "a rejected POST must not cache a session snapshot digest");
});

test("final provider host permission fence does not block session DELETE or status", async () => {
  const storage = {
    gateway:"http://127.0.0.1:8080", connectionMode:"local",
    linkedProviders:["chatgpt"], providerLinkEpochs:{chatgpt:"owner-consent"}
  };
  const api = loadShared([], true, storage, {
    hasPermissions: origins => !origins.some(origin => origin.startsWith("https://"))
  });
  const expected = {
    gateway:storage.gateway, connectionMode:storage.connectionMode,
    provider:"chatgpt", linkEpoch:"owner-consent"
  };
  await api.relayFetch("/relay/v1/session/chatgpt", {
    method:"DELETE", body:"{}"
  }, expected);
  await api.relayFetch("/relay/v1/diagnostics", {method:"POST", body:"{}"});
  assert.equal(api.fetchCalls.length, 2,
    "permission revocation must not break cleanup or safe diagnostics");
});

test("token-bound logout can run after provider consent is removed", async () => {
  const state = {
    gateway:"http://127.0.0.1:8080",
    token:"install-old",
    linkedProviders:[]
  };
  const api = loadShared([], true, state);
  await api.relayFetch("/relay/v1/session/chatgpt", {method:"DELETE",body:"{}"}, {
    gateway:state.gateway, token:state.token
  });
  assert.equal(api.fetchCalls.length, 1);
  assert.equal(api.fetchCalls[0].options.method, "DELETE");
});

test("token-bound logout never follows a newly paired gateway", async () => {
  const state = {
    gateway:"http://127.0.0.1:8080",
    token:"install-old",
    linkedProviders:[]
  };
  const api = loadShared([], true, state, {
    onPermissionCheck: () => {
      state.gateway = "https://new-gateway.example";
      state.token = "install-new";
    }
  });
  await assert.rejects(
    () => api.relayFetch("/relay/v1/session/chatgpt", {method:"DELETE",body:"{}"}, {
      gateway:"http://127.0.0.1:8080",token:"install-old"
    }),
    /Provider consent or gateway connection changed during sync/
  );
  assert.equal(api.fetchCalls.length, 0);
});


test("conflicting cookie scopes report preserved session and dedicated login guidance", async () => {
  const api=loadShared([{name:"fixture",value:"dummy",domain:".google.com",path:"/",secure:true,httpOnly:true}],true,
    {gateway:"http://127.0.0.1:8080",token:"fixture-token",linkedProviders:["gemini"]},
    {fetchResponse:{ok:false,status:422,json:async()=>({error:{code:"cookie_scope_conflict",message:"private upstream data"}})}});
  await assert.rejects(()=>api.syncProvider("gemini"), e=> e.message.includes("saved session was kept") && e.message.includes("dedicated login browser") && !e.message.includes("private upstream data"));
  assert.equal(api.fetchCalls.length,1);
});

test("unknown unprocessable-session errors retain generic guidance without forwarding text", async () => {
  const api=loadShared([{name:"fixture",value:"dummy",domain:".google.com",path:"/",secure:true,httpOnly:true}],true,
    {gateway:"http://127.0.0.1:8080",token:"fixture-token",linkedProviders:["gemini"]},
    {fetchResponse:{ok:false,status:422,json:async()=>({error:{code:"other",message:"private upstream data"}})}});
  await assert.rejects(()=>api.syncProvider("gemini"), e=> e.message.includes("Gateway rejected session update (422)") && !e.message.includes("private upstream data"));
});


test("a gateway that manages the ChatGPT sign-in refuses cookies without an error", async () => {
  const api = loadShared([{name:"fixture",value:"dummy",domain:".chatgpt.com",path:"/",secure:true,httpOnly:true}], true,
    {gateway:"http://127.0.0.1:8080",token:"fixture-token",linkedProviders:["chatgpt"]},
    {fetchResponse:{ok:false,status:409,json:async()=>({error:{code:"provider_uses_oauth"}})}});
  assert.equal(await api.syncProvider("chatgpt"), "oauth_managed");
  assert.equal(api.fetchCalls.length, 1);
});

test("typed missing-cookie import error gives login guidance without leaking gateway response", async () => {
  const api = loadShared([{name:"fixture",value:"dummy",domain:".google.com",path:"/",secure:true,httpOnly:true}], true,
    {gateway:"http://127.0.0.1:8080",token:"fixture-token",linkedProviders:["gemini"]},
    {fetchResponse:{ok:false,status:400,json:async()=>({error:{code:"session_missing_credentials",message:"secret cookie value"}})}});
  await assert.rejects(
    () => api.syncProvider("gemini"),
    error => error.message.includes("Sign in to the provider") && !error.message.includes("secret cookie value")
  );
  assert.equal(api.fetchCalls.length, 1);
});

test("a gateway validation rejection shows its fixed reason, not a permission hint (#2176)", async () => {
  const reject = reason => loadShared([{name:"fixture",value:"dummy",domain:".google.com",path:"/",secure:true,httpOnly:true}], true,
    {gateway:"http://127.0.0.1:8080",token:"fixture-token",linkedProviders:["gemini"]},
    {fetchResponse:{ok:false,status:400,json:async()=>({error:{code:"session_import_rejected",reason,message:"secret cookie value"}})}});
  await assert.rejects(
    () => reject("cookie_value_charset_invalid").syncProvider("gemini"),
    error => error.message === "The gateway rejected this provider session (reason: cookie_value_charset_invalid). Your saved session was kept."
  );
  await assert.rejects(
    () => reject("Secret Value; path=/").syncProvider("gemini"),
    error => error.message.includes("(reason: unspecified)") && !error.message.includes("Secret") && !/permission|consent/.test(error.message)
  );
});

test("Gemini relay retains Chrome SameSite and expiry while leaving session cookies session-only", async () => {
  const api = loadShared([
    {
      name: "persistent", value: "synthetic", domain: ".google.com", path: "/",
      secure: true, httpOnly: true, session: false, expirationDate: 2000000000.5,
      sameSite: "no_restriction"
    },
    {
      name: "session", value: "synthetic", domain: "gemini.google.com", path: "/",
      secure: true, httpOnly: true, session: true, expirationDate: 2000000000,
      sameSite: "strict"
    },
    {
      name: "unspecified", value: "synthetic", domain: ".googleusercontent.com", path: "/",
      secure: true, httpOnly: false, session: true, sameSite: "unspecified"
    }
  ]);
  const snapshot = await api.providerCookieSnapshot("gemini");
  const cookies = Object.fromEntries(JSON.parse(JSON.stringify(snapshot.cookies)).map(cookie => [cookie.name, cookie]));
  assert.equal(cookies.persistent.same_site, "None");
  assert.equal(cookies.persistent.expires, 2000000000.5);
  assert.equal(cookies.session.same_site, "Strict");
  assert.equal(Object.hasOwn(cookies.session, "expires"), false);
  assert.equal(Object.hasOwn(cookies.unspecified, "same_site"), false);
});

test("invalid browser cookie attributes fail the complete relay upload before persistence", async () => {
  for (const invalid of [
    {sameSite: "unsupported"},
    {session: false, expirationDate: Number.NaN},
    {session: false, expirationDate: -2}
  ]) {
    const api = loadShared([
      {name: "safe", value: "fixture", domain: ".google.com", path: "/", secure: true},
      {name: "invalid", value: "fixture", domain: "gemini.google.com",
       path: "/", secure: true, ...invalid}
    ], true, {
      gateway: "http://127.0.0.1:8080", token: "fixture-token", linkedProviders: ["gemini"]
    });
    await assert.rejects(() => api.syncProvider("gemini"), /cookie (SameSite|expiry)/);
    assert.equal(api.fetchCalls.length, 0, "never upload a partial credential snapshot");
  }
});

test("partitioned provider cookies fail closed before upload without erasing saved relay state", async () => {
  for (const partitionKey of [
    {topLevelSite:"https://private.example"},
    {topLevelSite:"https://chatgpt.com",hasCrossSiteAncestor:true},
    {},
    "forged-partition-shape",
    0
  ]) {
    const storage = {
      gateway:"http://127.0.0.1:8080",
      token:"synthetic-install-token",
      linkedProviders:["chatgpt"],
      relaySnapshotVersions:{chatgpt:"prior-version"}
    };
    const api = loadShared([
      {name:"plain",value:"fixture",domain:".chatgpt.com",path:"/",secure:true},
      {name:"partitioned-private-name",value:"private-credential",domain:".chatgpt.com",
        path:"/",secure:true,partitionKey}
    ], true, storage);
    await assert.rejects(
      () => api.syncProvider("chatgpt"),
      error => error.message ===
        "Unsupported browser cookie partition scope; existing gateway session was preserved."
    );
    assert.equal(api.fetchCalls.length, 0, "partial provider snapshot must never be transmitted");
    assert.deepEqual(storage.linkedProviders, ["chatgpt"], "owner consent is unchanged");
    assert.equal(storage.relaySnapshotVersions.chatgpt, "prior-version");
  }
});

test("irrelevant partitioned cookies are excluded while ordinary active cookies remain usable", async () => {
  const api = loadShared([
    {name:"non-partitioned",value:"fixture",domain:".chatgpt.com",path:"/",secure:true},
    {name:"null-partition",value:"fixture",domain:".chatgpt.com",path:"/",secure:true,partitionKey:null},
    {name:"out-of-scope",value:"private",domain:".gmail.com",path:"/",secure:true,
      partitionKey:{topLevelSite:"https://private.example"}}
  ]);
  const snapshot = await api.providerCookieSnapshot("chatgpt");
  const names = JSON.parse(JSON.stringify(snapshot.cookies.map(cookie => cookie.name).sort()));
  assert.deepEqual(names, ["non-partitioned","null-partition"]);
  const queries = api.getCookieQueries();
  assert.ok(queries.length > 0);
  assert.ok(queries.every(query => query.partitionKey === undefined),
    "ChatGPT query must select the supported unpartitioned profile");
  assert.ok(snapshot.cookies.every(cookie => !Object.hasOwn(cookie, "partitionKey")));
});

test("automatic sync skips unchanged snapshots but manual sync always refreshes", async () => {
  const storage = {gateway:"http://127.0.0.1:8080",token:"install-1",linkedProviders:["chatgpt"]};
  const fixtures = [{name:"session",value:"first",domain:".chatgpt.com",path:"/",secure:true,httpOnly:true}];
  const api = loadShared(fixtures, true, storage);
  assert.equal(await api.syncProvider("chatgpt"), "uploaded");
  assert.equal(await api.syncProvider("chatgpt"), "unchanged");
  assert.equal(api.fetchCalls.length, 1);
  assert.match(storage.relaySnapshotVersions.chatgpt, /^[a-f0-9]{64}$/);
  assert.ok(!JSON.stringify(storage.relaySnapshotVersions).includes("first"));
  fixtures[0].value = "rotated";
  assert.equal(await api.syncProvider("chatgpt"), "uploaded");
  assert.equal(await api.syncProvider("chatgpt", {force:true}), "uploaded");
  assert.equal(api.fetchCalls.length, 3);
  storage.token = "install-2";
  assert.equal(await api.syncProvider("chatgpt"), "uploaded");
  assert.equal(api.fetchCalls.length, 4, "new installation must not inherit a previous sync digest");
});

test("failed imports do not mark a snapshot as synchronized", async () => {
  const storage = {gateway:"http://127.0.0.1:8080",token:"install",linkedProviders:["chatgpt"]};
  const api = loadShared([{name:"session",value:"synthetic",domain:".chatgpt.com",path:"/"}],
    true, storage, {fetchResponse:{ok:false,status:504}});
  await assert.rejects(() => api.syncProvider("chatgpt"), /Gateway rejected session update/);
  assert.equal(storage.relaySnapshotVersions, undefined);
  await assert.rejects(() => api.syncProvider("chatgpt"), /Gateway rejected session update/);
  assert.equal(api.fetchCalls.length, 2);
});

test("local relay sends diagnostics and session snapshots with no install token", async () => {
  const storage = {
    gateway:"http://127.0.0.1:8080", connectionMode:"local",
    linkedProviders:["chatgpt"]
  };
  const api = loadShared([{name:"session", value:"synthetic", domain:".chatgpt.com", path:"/"}],
    true, storage);
  await api.relayFetch("/relay/v1/diagnostics", {method:"POST",body:"{}"});
  assert.equal(api.fetchCalls[0].options.headers.has("Authorization"), false);
  assert.ok(api.fetchCalls[0].options.headers.has("X-Relay-Nonce"));
  assert.equal(await api.syncProvider("chatgpt"), "uploaded");
  assert.equal(api.fetchCalls[1].url, "http://127.0.0.1:8080/relay/v1/session/chatgpt");
  assert.equal(api.fetchCalls[1].options.headers.has("Authorization"), false);
  assert.equal(await api.syncProvider("chatgpt"), "unchanged");
  assert.equal(api.fetchCalls.length, 2);
  assert.equal(await api.syncProvider("chatgpt", {force:true}), "uploaded");
  assert.equal(api.fetchCalls.length, 3);
});

test("local relay mode cannot be used for a remote HTTP or HTTPS gateway", async () => {
  for (const gateway of ["http://evil.example", "https://evil.example"]) {
    const api = loadShared([{name:"session",value:"fake",domain:".chatgpt.com",path:"/"}],
      true, {gateway,connectionMode:"local",linkedProviders:["chatgpt"]});
    assert.equal(await api.syncProvider("chatgpt"), "skipped");
    assert.equal(api.fetchCalls.length, 0);
  }
});

test("sync stopwatch reports only fixed monotonic bounded stages and durations", async () => {
  let clock = 0;
  const progress = [];
  const api = loadShared([
    { name:"session",value:"cookie-private-value",domain:".chatgpt.com",path:"/",secure:true,httpOnly:true }
  ], true, {
    gateway:"http://127.0.0.1:8080",connectionMode:"local",
    linkedProviders:["chatgpt"],providerLinkEpochs:{chatgpt:"private-epoch"}
  }, {
    performance:{now:()=>{clock+=5;return clock;}}
  });
  const result = await api.syncProvider("chatgpt", {
    force:true,onProgress:sample=>progress.push(sample)
  });
  assert.equal(result,"uploaded");
  assert.deepEqual(progress.map(e=>e.phase),
    ["permission","cookie_read","digest","upload",null]);
  assert.deepEqual(JSON.parse(JSON.stringify(progress.at(-1).durations_ms)), {
    permission:5,cookie_read:5,digest:5,upload:5
  });
  assert.ok(!JSON.stringify(progress).includes("cookie-private-value"));
  assert.ok(!JSON.stringify(progress).includes("private-epoch"));
  assert.ok(!JSON.stringify(progress).includes("127.0.0.1"));
  assert.equal(api.fetchCalls.length,1);
});

test("missing permission and absent cookies do not invent later sync phases", async () => {
  const state = {
    gateway:"http://127.0.0.1:8080",connectionMode:"local",
    linkedProviders:["manus"],providerLinkEpochs:{manus:"private-consent"}
  };
  const deniedEvents = [];
  const denied = loadShared([], false, {...state}, {
    performance:{now:()=>6}
  });
  await assert.rejects(() => denied.syncProvider("manus",{
    onProgress:step=>deniedEvents.push(step)
  }),/Missing provider host permissions/);
  assert.deepEqual(deniedEvents.map(x=>x.phase),["permission",null]);
  assert.deepEqual(JSON.parse(JSON.stringify(deniedEvents.at(-1).durations_ms)),{permission:0});
  assert.equal(denied.getCookieReads(),0);
  assert.equal(denied.fetchCalls.length,0);

  const emptyEvents = [];
  const empty = loadShared([], true, {...state}, {performance:{now:()=>9}});
  assert.equal(await empty.syncProvider("manus",{
    onProgress:step=>emptyEvents.push(step)
  }),"no_cookies");
  assert.deepEqual(emptyEvents.map(x=>x.phase),
    ["permission","cookie_read","digest",null]);
  assert.equal(empty.fetchCalls.length,0);
});

test("sync stopwatch clamps unexpected timer jumps and ignores failing reporters", async () => {
  const state = {gateway:"http://127.0.0.1:8080",connectionMode:"local",
    linkedProviders:["chatgpt"],providerLinkEpochs:{chatgpt:"private-consent"}};
  let clock = -500;
  const seen = [];
  const api = loadShared([], true, state, {
    performance:{now:()=>{clock+=200_000;return clock;}}
  });
  assert.equal(await api.syncProvider("chatgpt",{
    onProgress:step=>{
      seen.push(step);
      if (step.phase === "cookie_read") throw new Error("private reporter exception");
    }
  }),"no_cookies");
  assert.ok(seen.length>=3);
  for (const sample of seen) for (const value of Object.values(sample.durations_ms)) {
    assert.equal(value,120_000);
  }
});


test("concurrent cross-provider uploads preserve both snapshot digests", async () => {
  const storage = {
    gateway:"http://127.0.0.1:8080", connectionMode:"local",
    linkedProviders:["chatgpt","claude"],
    providerLinkEpochs:{chatgpt:"epoch-a",claude:"epoch-b"}
  };
  let entered;
  let release;
  const started = new Promise(resolve => {entered = resolve;});
  const held = new Promise(resolve => {release = resolve;});
  let writes = 0;
  const api = loadShared([
    {name:"session-a",value:"redacted-a",domain:".chatgpt.com",path:"/",secure:true,httpOnly:true},
    {name:"session-b",value:"redacted-b",domain:".claude.ai",path:"/",secure:true,httpOnly:true}
  ], true, storage, {
    onStorageSet: async (patch, current) => {
      writes++;
      if (writes === 1) {entered(); await held;}
      Object.assign(current, patch);
    }
  });
  const first = api.syncProvider("chatgpt");
  await started;
  const second = api.syncProvider("claude");
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(writes, 1, "a second provider cannot read/write stale digest state");
  release();
  assert.deepEqual(await Promise.all([first,second]), ["uploaded","uploaded"]);
  assert.match(storage.relaySnapshotVersions.chatgpt, /^[a-f0-9]{64}$/);
  assert.match(storage.relaySnapshotVersions.claude, /^[a-f0-9]{64}$/);
  assert.notEqual(storage.relaySnapshotVersions.chatgpt, storage.relaySnapshotVersions.claude);
  assert.equal(await api.syncProvider("chatgpt"), "unchanged");
  assert.equal(await api.syncProvider("claude"), "unchanged");
});

test("failed snapshot-version write releases cross-provider mutation queue", async () => {
  const storage = {
    gateway:"http://127.0.0.1:8080", connectionMode:"local",
    linkedProviders:["chatgpt","claude"],
    providerLinkEpochs:{chatgpt:"epoch-a",claude:"epoch-b"}
  };
  let failFirst = true;
  const api = loadShared([
    {name:"session-a",value:"redacted-a",domain:".chatgpt.com",path:"/",secure:true,httpOnly:true},
    {name:"session-b",value:"redacted-b",domain:".claude.ai",path:"/",secure:true,httpOnly:true}
  ], true, storage, {
    onStorageSet: async (patch, current) => {
      if (failFirst) {failFirst = false; throw new Error("simulated storage failure");}
      Object.assign(current, patch);
    }
  });
  await assert.rejects(() => api.syncProvider("chatgpt"), /simulated storage failure/);
  assert.equal(await api.syncProvider("claude"), "uploaded");
  assert.match(storage.relaySnapshotVersions.claude, /^[a-f0-9]{64}$/);
  assert.equal(storage.relaySnapshotVersions.chatgpt, undefined);
});


test("prototype property names cannot authorize cookie collection or sync", async () => {
  const storage = {
    gateway:"http://127.0.0.1:8080", connectionMode:"local",
    linkedProviders:["constructor","toString","__proto__",["chatgpt"]]
  };
  const api = loadShared([
    {name:"session", value:"private-fixture", domain:".chatgpt.com", path:"/", secure:true}
  ], true, storage);
  for (const invalid of ["constructor","toString","__proto__",["chatgpt"],null]) {
    await assert.rejects(() => api.providerCookieSnapshot(invalid), /Unsupported provider/);
    await assert.rejects(() => api.syncProvider(invalid), /Unsupported provider/);
  }
  assert.equal(api.getCookieReads(), 0, "prototype names must never read browser cookies");
  assert.equal(api.fetchCalls.length, 0, "prototype names must never upload cookie material");
  assert.equal(api.PROVIDERS.chatgpt[0], "chatgpt.com");
});


test("malformed linked-provider storage cannot authorize Manus cookie sync", async () => {
  const storage = {
    gateway:"http://127.0.0.1:8080", connectionMode:"local",
    linkedProviders:"prefix-manus-suffix", providerLinkEpochs:{manus:"consent-a"}
  };
  const api = loadShared([
    {name:"session",value:"private-fixture",domain:".manus.im",path:"/",secure:true,httpOnly:true}
  ], true, storage);
  for (const malformed of [
    "prefix-manus-suffix", "manus", "chatgpt,manus", {}, null, 42, {includes:()=>true}
  ]) {
    storage.linkedProviders = malformed;
    assert.equal(await api.syncProvider("manus"), "skipped");
    assert.equal(api.getCookieReads(), 0, "malformed consent must fail before cookie collection");
    assert.equal(api.fetchCalls.length, 0, "malformed consent must never POST cookies");
  }
  storage.linkedProviders = ["manus"];
  assert.equal(await api.syncProvider("manus"), "uploaded");
  assert.ok(api.getCookieReads() > 0, "genuine linked Manus can use existing permitted browser login");
  assert.equal(api.fetchCalls.length, 1);
  assert.equal(api.fetchCalls[0].url, "http://127.0.0.1:8080/relay/v1/session/manus");
});

test("relay upload rechecks exact array consent after an awaited owner transition", async () => {
  const storage = {
    gateway:"http://127.0.0.1:8080", connectionMode:"local",
    linkedProviders:["manus"],providerLinkEpochs:{manus:"consent-a"}
  };
  const api = loadShared([
    {name:"session",value:"private-fixture",domain:".manus.im",path:"/",secure:true,httpOnly:true}
  ], true, storage, {
    onCookieRead: async current => {current.linkedProviders = "prefix-manus-suffix";}
  });
  assert.equal(await api.syncProvider("manus"), "skipped");
  assert.equal(api.fetchCalls.length, 0);
  await assert.rejects(() => api.relayFetch("/relay/v1/session/manus", {
    method:"POST", body:"{}"
  }, {
    gateway:storage.gateway, token:undefined, connectionMode:"local",
    provider:"manus", linkEpoch:"consent-a"
  }), /Provider consent or gateway connection changed/);
  assert.equal(api.fetchCalls.length, 0, "pre-POST consent fence must reject string membership");
});


test("exact typed persistence-success activation failures remain pending without caching a digest", async () => {
  for (const [status, code] of [[504, "session_activation_timeout"], [500, "session_refresh_failed"]]) {
    const storage = {gateway:"http://127.0.0.1:8080",connectionMode:"local",
      linkedProviders:["chatgpt"],providerLinkEpochs:{chatgpt:"consent-epoch"}};
    const api = loadShared([{name:"session",value:"private-test-cookie",
      domain:".chatgpt.com",path:"/",secure:true}],true,storage,{
      fetchResponse:{ok:false,status,json:async()=>({error:{code,message:"private token=secret"}})}
    });
    assert.equal(await api.syncProvider("chatgpt"), "saved_activation_pending");
    assert.deepEqual(storage.linkedProviders, ["chatgpt"]);
    assert.equal(storage.relaySnapshotVersions, undefined,
      "activation-pending must not falsely mark a cookie version as activated");
    assert.equal(api.fetchCalls.length,1,"do not automatically replay uncertain uploads");
  }
});

test("untyped or status-mismatched activation responses cannot claim persisted consent", async () => {
  for (const [status, code] of [
    [504,"unrelated_timeout"],[500,"session_activation_timeout"],
    [504,"session_refresh_failed"],[403,"session_refresh_failed"],
  ]) {
    const storage = {gateway:"http://127.0.0.1:8080",connectionMode:"local",
      linkedProviders:["chatgpt"],providerLinkEpochs:{chatgpt:"consent-epoch"}};
    const api = loadShared([{name:"session",value:"private-test-cookie",
      domain:".chatgpt.com",path:"/",secure:true}],true,storage,{
      fetchResponse:{ok:false,status,json:async()=>({error:{code,message:"private token=secret"}})}
    });
    await assert.rejects(() => api.syncProvider("chatgpt"),
      /Gateway rejected session update/);
    assert.equal(storage.relaySnapshotVersions,undefined);
    assert.equal(api.fetchCalls.length,1);
  }
});

test("ChatGPT partition metadata classifier returns fixed categories only", () => {
  const api=loadShared();
  for (const [key, expected] of [
    [undefined,"unpartitioned"], [null,"unpartitioned"],
    [{topLevelSite:"https://chatgpt.com",hasCrossSiteAncestor:false},"current_site"],
    [{topLevelSite:"https://chatgpt.com",hasCrossSiteAncestor:true},"current_cross_site_ancestor"],
    [{topLevelSite:"https://chatgpt.com"},"current_ancestor_unspecified"],
    [{topLevelSite:"https://unrelated.example",hasCrossSiteAncestor:false},"foreign_site"],
    [{},"unknown"], ["https://private.invalid","unknown"], [[],"unknown"],
    [{topLevelSite:"https://sub.chatgpt.com",hasCrossSiteAncestor:false},"unknown"],
    [{topLevelSite:"http://chatgpt.com",hasCrossSiteAncestor:false},"unknown"],
    [{topLevelSite:"https://chatgpt.com:8443",hasCrossSiteAncestor:false},"unknown"],
    [{topLevelSite:"https://chatgpt.com/",hasCrossSiteAncestor:false},"unknown"],
    [{topLevelSite:"https://chatgpt.com/private?token=secret",hasCrossSiteAncestor:false},"unknown"],
    [{topLevelSite:"https://user:secret@chatgpt.com",hasCrossSiteAncestor:false},"unknown"],
    [{topLevelSite:"data:text/html,secret",hasCrossSiteAncestor:false},"unknown"],
    [{topLevelSite:"https://chatgpt.com",hasCrossSiteAncestor:"secret"},"unknown"],
    [{topLevelSite:"https://chatgpt.com",futureScope:"secret"},"unknown"],
  ]) assert.equal(api.classifyChatgptPartitionKey(key),expected);
});
test("partition rejection reports deduplicated bounded counts while upload remains blocked", async () => {
  const keys=[undefined,{topLevelSite:"https://chatgpt.com",hasCrossSiteAncestor:false},
    {topLevelSite:"https://chatgpt.com",hasCrossSiteAncestor:true},
    {topLevelSite:"https://chatgpt.com"},{topLevelSite:"https://unrelated.example"},{}];
  const cookies=keys.map((partitionKey,i)=>({name:"private-name-"+i,value:"private-value",domain:".chatgpt.com",path:"/",secure:true,partitionKey}));
  const storage={gateway:"http://127.0.0.1:8080",connectionMode:"local",linkedProviders:["chatgpt"],relaySnapshotVersions:{chatgpt:"prior"}};
  const api=loadShared(cookies,true,storage);
  await assert.rejects(()=>api.syncProvider("chatgpt",{force:true}),error=>{
    assert.equal(error.message,"Unsupported browser cookie partition scope; existing gateway session was preserved.");
    assert.deepEqual(JSON.parse(JSON.stringify(error.partitionCounts)),{unpartitioned:1,current_site:1,current_cross_site_ancestor:1,current_ancestor_unspecified:1,foreign_site:1,unknown:1,limited:false});
    assert.doesNotMatch(JSON.stringify(error.partitionCounts),/private|unrelated|chatgpt.com/);
    return true;
  });
  assert.equal(api.fetchCalls.length,0);
  assert.equal(storage.relaySnapshotVersions.chatgpt,"prior");
});
test("partition diagnostics bound large captures and are unavailable after permission revocation", async () => {
  const cookies=Array.from({length:513},(_,i)=>({name:"private-"+i,value:"private-value",domain:".chatgpt.com",path:"/",secure:true,partitionKey:{topLevelSite:"https://unrelated.example"}}));
  const limited=loadShared(cookies);
  await assert.rejects(()=>limited.providerCookieSnapshot("chatgpt"),error=>{
    assert.equal(error.partitionCounts.foreign_site,512);assert.equal(error.partitionCounts.limited,true);return true;
  });
  let allowed=true;
  const revoked=loadShared(cookies,true,{}, {hasPermissions:()=>allowed,onCookieRead:()=>{allowed=false;}});
  await assert.rejects(()=>revoked.providerCookieSnapshot("chatgpt"),error=>{
    assert.match(error.message,/revoked/);assert.equal(error.partitionCounts,undefined);return true;
  });
});

test('host only openai cookies are filtered before partition check', async () => {
const storage = {gateway:'http://127.0.0.1:8080', connectionMode:'local', linkedProviders:['chatgpt']};
const fixtures = [{name:'primary', value:'primary-value', domain:'.chatgpt.com', path:'/', secure:true}, {name:'skipped-current', value:'skipped-current-value', domain:'openai.com', path:'/', secure:true, partitionKey:{topLevelSite:'https://chatgpt.com', hasCrossSiteAncestor:false}}, {name:'skipped-foreign', value:'skipped-foreign-value', domain:'openai.com', path:'/', secure:true, partitionKey:{topLevelSite:'https://unrelated.example', hasCrossSiteAncestor:false}}, {name:'skipped-malformed', value:'skipped-malformed-value', domain:'openai.com', path:'/', secure:true, partitionKey:{}}];
const shared = loadShared(fixtures, true, storage, {});
assert.equal(await shared.syncProvider('chatgpt', {force:true}), 'uploaded');
assert.equal(shared.fetchCalls.length, 1);
const parsed = JSON.parse(shared.fetchCalls[0].options.body);
assert.deepEqual(parsed.cookies.map((cookie) => cookie.name), ['primary']);
assert.equal(JSON.stringify(parsed).includes('skipped'), false);
assert.equal(JSON.stringify(parsed).includes('partitionKey'), false);
const snapshot = await shared.providerCookieSnapshot('chatgpt');
assert.deepEqual(Array.from(snapshot.cookies, (cookie) => cookie.name), ['primary']);
});
test('partitioned eligible cookies still reject and retain prior snapshot version', async () => {
for (const domain of ['chatgpt.com', '.chatgpt.com', '.openai.com', 'auth.openai.com']) {
const storage = {gateway:'http://127.0.0.1:8080', connectionMode:'local', linkedProviders:['chatgpt'], relaySnapshotVersions:{chatgpt:'prior'}};
const shared = loadShared([{name:'blocked', value:'blocked-value', domain:domain, path:'/', secure:true, partitionKey:{topLevelSite:'https://unrelated.example', hasCrossSiteAncestor:true}}], true, storage, {});
await assert.rejects(() => shared.syncProvider('chatgpt', {force:true}), /partition/);
assert.equal(shared.fetchCalls.length, 0);
assert.equal(storage.relaySnapshotVersions.chatgpt, 'prior');
}
});

test("partition diagnostic counts exclude the same unusable host-only roots as capture", async () => {
  const api=loadShared([
    {name:"plain",value:"fixture",domain:".chatgpt.com",path:"/",secure:true},
    {name:"excluded",value:"private-excluded",domain:"openai.com",path:"/",secure:true,partitionKey:{topLevelSite:"https://chatgpt.com",hasCrossSiteAncestor:false}},
    {name:"eligible",value:"private-kept",domain:".chatgpt.com",path:"/",secure:true,partitionKey:{topLevelSite:"https://unrelated.example"}}
  ]);
  await assert.rejects(()=>api.providerCookieSnapshot("chatgpt"),error=>{
    assert.equal(error.partitionCounts.unpartitioned,1);
    assert.equal(error.partitionCounts.current_site,0);
    assert.equal(error.partitionCounts.foreign_site,1);
    assert.equal(error.partitionCounts.unknown,0);
    assert.doesNotMatch(JSON.stringify(error.partitionCounts),/private|excluded|unrelated/);
    return true;
  });
});

test("partition details identify app/auxiliary scopes and fixed unknown reasons only",async()=>{
  const cookies=[
    {name:"a",value:"PRIVATE",domain:".chatgpt.com",path:"/",secure:true,partitionKey:{topLevelSite:"https://chatgpt.com",hasCrossSiteAncestor:false}},
    {name:"b",value:"PRIVATE",domain:".openai.com",path:"/",secure:true,partitionKey:{topLevelSite:"chrome-extension://private"}},
    {name:"c",value:"PRIVATE",domain:".chatgpt.com",path:"/",secure:true,partitionKey:{}},
    {name:"d",value:"PRIVATE",domain:"openai.com",path:"/",secure:true,partitionKey:{}}
  ];
  const api=loadShared(cookies);
  await assert.rejects(()=>api.providerCookieSnapshot("chatgpt"),error=>{
    const d=error.partitionDetails;assert.equal(d.app_partitioned,2);assert.equal(d.auxiliary_partitioned,1);assert.equal(d.extension_site,1);assert.equal(d.missing_site,1);assert.equal(Object.keys(d).length,13);assert.doesNotMatch(JSON.stringify(d),/PRIVATE|chatgpt.com|openai.com|chrome-extension/);return true;
  });
});

test("ChatGPT supported profile queries never request other partitions, and preserve cookie metadata",async()=>{
  const fixtures=[{name:"session",value:"PRIVATE",domain:".chatgpt.com",path:"/",secure:true,httpOnly:true,sameSite:"strict",expirationDate:2000000000},
    {name:"partition-current",value:"PRIVATE",domain:".chatgpt.com",path:"/",secure:true,partitionKey:{topLevelSite:"https://chatgpt.com",hasCrossSiteAncestor:false}},
    {name:"partition-extension",value:"PRIVATE",domain:".chatgpt.com",path:"/",secure:true,partitionKey:{topLevelSite:"chrome-extension://private"}}];
  const queries=[];const api=loadShared(fixtures,true,{}, {cookieQueryResponse:(query,all)=>{queries.push(query);return Object.hasOwn(query,"partitionKey")?all:all.filter(c=>c.partitionKey==null);}});
  const snapshot=await api.providerCookieSnapshot("chatgpt");assert.equal(snapshot.cookies.length,1);assert.equal(snapshot.cookies[0].same_site,"Strict");assert.equal(snapshot.cookies[0].http_only,true);assert.equal(snapshot.cookies[0].expires,2000000000);
  assert.ok(queries.length>0);assert.ok(queries.every(q=>!Object.hasOwn(q,"partitionKey")));assert.doesNotMatch(JSON.stringify(snapshot),/partition-current|partition-extension|partitionKey|chrome-extension/);
});
test("unexpected partitioned browser return still rejects ChatGPT profile before any upload",async()=>{
  const state={gateway:"http://127.0.0.1:8080",connectionMode:"local",linkedProviders:["chatgpt"],relaySnapshotVersions:{chatgpt:"prior"}};
  const api=loadShared([{name:"PRIVATE",value:"PRIVATE",domain:".chatgpt.com",path:"/",secure:true,partitionKey:{topLevelSite:"https://chatgpt.com",hasCrossSiteAncestor:false}}],true,state);
  await assert.rejects(()=>api.syncProvider("chatgpt",{force:true}),/Unsupported browser cookie partition scope/);assert.equal(api.fetchCalls.length,0);assert.equal(state.relaySnapshotVersions.chatgpt,"prior");
});

test("every provider queries only the unpartitioned cookie profile (#2083)",async()=>{
  const fixtures=[{name:"sid",value:"PRIVATE",domain:".google.com",path:"/",secure:true},
    {name:"embedded",value:"PRIVATE",domain:".google.com",path:"/",secure:true,partitionKey:{topLevelSite:"https://unrelated.example",hasCrossSiteAncestor:true}}];
  const queries=[];
  const api=loadShared(fixtures,true,{}, {cookieQueryResponse:(query,all)=>{queries.push(query);return Object.hasOwn(query,"partitionKey")?all:all.filter(c=>c.partitionKey==null);}});
  const snapshot=await api.providerCookieSnapshot("gemini");
  assert.equal(snapshot.cookies.length,1);
  assert.ok(queries.length>0);assert.ok(queries.every(q=>!Object.hasOwn(q,"partitionKey")));
  assert.doesNotMatch(JSON.stringify(snapshot),/embedded|partitionKey|unrelated/);
  assert.deepEqual({...snapshot.local_storage},{});
});
test("an unexpected partitioned return still rejects a non-ChatGPT snapshot before upload",async()=>{
  const api=loadShared([{name:"PRIVATE",value:"PRIVATE",domain:".meta.ai",path:"/",secure:true,partitionKey:{topLevelSite:"https://meta.ai",hasCrossSiteAncestor:false}}]);
  await assert.rejects(()=>api.providerCookieSnapshot("metaai"),/Unsupported browser cookie partition scope/);
  assert.ok(api.getCookieQueries().every(q=>q.partitionKey===undefined));
});

function qwenTabs(results){
  const calls=[];
  return {calls, tabs:{query:async query=>{calls.push({query});return results.map((_,i)=>({id:i+1}));}},
    scripting:{executeScript:async details=>{calls.push({details});const r=results[details.target.tabId-1];if(r instanceof Error)throw r;return [{result:r}];}}};
}
const QWEN_COOKIE=[{name:"PRIVATE",value:"PRIVATE",domain:".qwen.ai",path:"/",secure:true}];
test("Qwen snapshot carries only allowlisted localStorage keys from an open signed-in tab (#2084)",async()=>{
  const t=qwenTabs([{qwen_access_token_state:"STATE",token:"TOKEN",at_expire_time:"1",other:"NOPE"}]);
  const api=loadShared(QWEN_COOKIE,true,{}, {tabs:t.tabs,scripting:t.scripting});
  const snapshot=await api.providerCookieSnapshot("qwen");
  assert.deepEqual({...snapshot.local_storage},{qwen_access_token_state:"STATE",token:"TOKEN",at_expire_time:"1"});
  assert.equal(t.calls[0].query.url,"https://chat.qwen.ai/*");
  assert.deepEqual(Array.from(t.calls[1].details.args[1]),["qwen_access_token_state","token","at_expire_time"]);
});
test("Qwen snapshot skips unusable tabs and uses the first signed-in one",async()=>{
  const t=qwenTabs([new Error("no access"),{},{token:"TOKEN"}]);
  const api=loadShared(QWEN_COOKIE,true,{}, {tabs:t.tabs,scripting:t.scripting});
  const snapshot=await api.providerCookieSnapshot("qwen");
  assert.deepEqual({...snapshot.local_storage},{token:"TOKEN"});
});
test("Qwen sync without a signed-in tab sends nothing and keeps the saved session",async()=>{
  const state={gateway:"http://127.0.0.1:8080",connectionMode:"local",linkedProviders:["qwen"],relaySnapshotVersions:{qwen:"prior"}};
  const t=qwenTabs([{}]);
  const api=loadShared(QWEN_COOKIE,true,state,{tabs:t.tabs,scripting:t.scripting});
  await assert.rejects(()=>api.syncProvider("qwen",{force:true}),/in a tab while signed in/);
  assert.equal(api.fetchCalls.length,0);assert.equal(state.relaySnapshotVersions.qwen,"prior");
});
test("a Qwen token rotated in localStorage with the same cookies is uploaded, not unchanged (#2156)",async()=>{
  const state={gateway:"http://127.0.0.1:8080",connectionMode:"local",linkedProviders:["qwen"]};
  const tab={qwen_access_token_state:"STATE",token:"TOKEN-A",at_expire_time:"1"};
  const t=qwenTabs([tab]);
  const api=loadShared(QWEN_COOKIE,true,state,{tabs:t.tabs,scripting:t.scripting});
  assert.equal(await api.syncProvider("qwen"),"uploaded");
  assert.equal(await api.syncProvider("qwen"),"unchanged");
  const first=state.relaySnapshotVersions.qwen;
  tab.token="TOKEN-B";
  assert.equal(await api.syncProvider("qwen"),"uploaded");
  assert.notEqual(state.relaySnapshotVersions.qwen,first);
  assert.equal(api.fetchCalls.length,2);
  assert.ok(!state.relaySnapshotVersions.qwen.includes("TOKEN"),"the digest never carries the token");
});
function lumoTabs(tabs){
  const calls=[];
  return {calls, tabs:{query:async query=>{calls.push({query});return tabs.map((t,i)=>({id:i+1,url:t.url}));}},
    scripting:{executeScript:async details=>{calls.push({details});const store=tabs[details.target.tabId-1].store;const out={};for(const k of details.args[1]){if(Object.hasOwn(store,k))out[k]=store[k];}return [{result:out}];}}};
}
const LUMO_COOKIE=[{name:"PRIVATE",value:"PRIVATE",domain:"lumo.proton.me",path:"/api/",secure:true}];
test("Lumo snapshot sends only the Proton session slot of the open signed-in tab (#2176)",async()=>{
  const t=lumoTabs([{url:"https://lumo.proton.me/u/1/c/abc",store:{"ps-0":"OTHER-ACCOUNT","ps-1":"SLOT-ONE",unrelated:"NOPE"}}]);
  const api=loadShared(LUMO_COOKIE,true,{}, {tabs:t.tabs,scripting:t.scripting});
  const snapshot=await api.providerCookieSnapshot("lumo");
  assert.deepEqual({...snapshot.local_storage},{"ps-1":"SLOT-ONE"});
  assert.equal(t.calls[0].query.url,"https://lumo.proton.me/*");
  assert.deepEqual(Array.from(t.calls[1].details.args[1]),["ps-1"]);
});
test("Lumo snapshot skips guest and slotless tabs and refuses without a signed-in one",async()=>{
  const t=lumoTabs([{url:"https://lumo.proton.me/guest",store:{"ps-0":"GUEST?"}},{url:"https://lumo.proton.me/u/12/",store:{"ps-12":"TOO-HIGH"}}]);
  const api=loadShared(LUMO_COOKIE,true,{}, {tabs:t.tabs,scripting:t.scripting});
  await assert.rejects(()=>api.providerCookieSnapshot("lumo"),/in a tab while signed in/);
  assert.equal(t.calls.filter(c=>c.details).length,0);
});
test("a snapshot without localStorage keeps the cookie-only digest",async()=>{
  const api=loadShared();
  const cookies=[{name:"b",value:"2",domain:".meta.ai",path:"/"},{name:"a",value:"1",domain:".meta.ai",path:"/"}];
  const ordered=[cookies[1],cookies[0]];
  const bytes=new Uint8Array(await webcrypto.subtle.digest("SHA-256",new TextEncoder().encode(JSON.stringify(["scope",ordered]))));
  const legacy=Array.from(bytes,b=>b.toString(16).padStart(2,"0")).join("");
  assert.equal(await api.cookieSnapshotVersion({cookies,local_storage:{}},"scope"),legacy);
  assert.equal(await api.cookieSnapshotVersion({cookies},"scope"),legacy);
  assert.notEqual(await api.cookieSnapshotVersion({cookies,local_storage:{token:"T"}},"scope"),legacy);
});
test("providers without a storage allowlist never touch tabs",async()=>{
  const t=qwenTabs([{token:"TOKEN"}]);
  const api=loadShared([{name:"PRIVATE",value:"PRIVATE",domain:".meta.ai",path:"/",secure:true}],true,{}, {tabs:t.tabs,scripting:t.scripting});
  const snapshot=await api.providerCookieSnapshot("metaai");
  assert.deepEqual({...snapshot.local_storage},{});assert.equal(t.calls.length,0);
});
