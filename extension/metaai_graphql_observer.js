/* Registered only for the duration of a native metaai_graphql_headers
 * diagnostic (#1903), in the page's MAIN world at document_start. It records
 * header NAMES and response statuses of the page's own POSTs to
 * /api/graphql. Never header values, bodies, URLs beyond the fixed path,
 * cookies or tokens. The page's requests are passed through unchanged. */
(() => {
  const KEY = Symbol.for("chatGatewayMetaaiGraphqlObservations");
  if (globalThis[KEY] || location.protocol !== "https:" || location.hostname !== "www.meta.ai") return;
  const records = [];
  Object.defineProperty(globalThis, KEY, {value: records, enumerable: false});
  const MAX = 50;
  const NAME = /^[a-z0-9-]{1,64}$/;
  const graphql = url => {
    try { const u = new URL(url, location.href); return u.origin === location.origin && u.pathname === "/api/graphql"; }
    catch (_) { return false; }
  };
  const names = headers => {
    const out = new Set();
    try {
      if (headers instanceof Headers) headers.forEach((_, name) => out.add(String(name).toLowerCase()));
      else if (Array.isArray(headers)) headers.forEach(pair => out.add(String(pair?.[0]).toLowerCase()));
      else if (headers && typeof headers === "object") Object.keys(headers).forEach(name => out.add(name.toLowerCase()));
    } catch (_) { /* Unreadable headers are recorded as none. */ }
    return [...out].filter(name => NAME.test(name)).sort();
  };
  const record = (transport, headerNames) => {
    if (records.length >= MAX) return null;
    const entry = {transport, headers: headerNames, status: null};
    records.push(entry);
    return entry;
  };
  const originalFetch = globalThis.fetch;
  if (typeof originalFetch === "function") {
    globalThis.fetch = function (input, init) {
      let entry = null;
      try {
        const url = input instanceof Request ? input.url : String(input);
        const method = String(init?.method || (input instanceof Request ? input.method : "GET")).toUpperCase();
        if (method === "POST" && graphql(url)) {
          const merged = new Set([...(input instanceof Request ? names(input.headers) : []), ...names(init?.headers)]);
          entry = record("fetch", [...merged].sort());
        }
      } catch (_) { entry = null; }
      const result = originalFetch.apply(this, arguments);
      if (entry) result.then(response => { entry.status = response.status; }, () => { entry.status = 0; });
      return result;
    };
  }
  const xhr = globalThis.XMLHttpRequest?.prototype;
  if (xhr) {
    const open = xhr.open, setHeader = xhr.setRequestHeader, send = xhr.send;
    const state = new WeakMap();
    xhr.open = function (method, url) {
      try { state.set(this, String(method).toUpperCase() === "POST" && graphql(url) ? {headers: new Set()} : null); }
      catch (_) { state.delete(this); }
      return open.apply(this, arguments);
    };
    xhr.setRequestHeader = function (name) {
      const s = state.get(this);
      if (s) { const n = String(name).toLowerCase(); if (NAME.test(n)) s.headers.add(n); }
      return setHeader.apply(this, arguments);
    };
    xhr.send = function () {
      const s = state.get(this);
      if (s) {
        const entry = record("xhr", [...s.headers].sort());
        if (entry) this.addEventListener("loadend", () => { entry.status = this.status; }, {once: true});
      }
      return send.apply(this, arguments);
    };
  }
})();
