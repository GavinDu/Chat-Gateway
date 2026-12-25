(() => {
  // Content-free diagnostic for #2084/#2095/#2144: a signed-in Qwen page navigated
  // itself until Obscura's 10-document client navigation limit. Record which
  // script-initiated navigation API ran and the public bundle positions on
  // its call stack. Never record target URLs or page content: only the API,
  // whether the target is the current document address, and frame positions
  // (file name + line:column). sessionStorage survives the reloads.
  // Lumo (#2176): its signed-in client stalls after Send without an AI call.
  if (location.origin !== 'https://chat.qwen.ai' && location.origin !== 'https://lumo.proton.me') return;
  const KEY = '__cg_nav_probe';
  const frames = () => String(new Error().stack || '').split('\n').slice(2, 10)
    .map(line => {
      const match = line.match(/([\w.-]+\.js|<anonymous>):(\d+):(\d+)\)?\s*$/);
      return match ? match[1] + ':' + match[2] + ':' + match[3] : '?';
    });
  const record = (api, target) => {
    try {
      let same = null;
      try { same = new URL(String(target), location.href).pathname === location.pathname; } catch (_) {}
      const entry = { api, same, doc: Math.round(performance.timeOrigin), at: Math.round(performance.now()), frames: frames() };
      let list;
      try {
        list = JSON.parse(sessionStorage.getItem(KEY) || '[]');
        if (list.length < 24) list.push(entry);
        sessionStorage.setItem(KEY, JSON.stringify(list));
      } catch (_) {
        // Opaque origins (test fixtures) have no sessionStorage.
        const memory = globalThis[KEY] || [];
        if (memory.length < 12) memory.push(entry);
        Object.defineProperty(globalThis, KEY, { value: memory, configurable: true, writable: true, enumerable: false });
      }
    } catch (_) {}
  };
  const loc = globalThis.location;
  for (const api of ['reload', 'assign', 'replace']) {
    const original = loc[api];
    if (typeof original !== 'function') continue;
    try { loc[api] = function (...args) { record(api, api === 'reload' ? loc.href : args[0]); return original.apply(this, args); }; } catch (_) {}
  }
  try {
    const href = Object.getOwnPropertyDescriptor(loc, 'href');
    if (href && href.set && href.configurable) {
      Object.defineProperty(loc, 'href', { get: href.get, set(value) { record('href', value); href.set.call(this, value); }, configurable: true, enumerable: href.enumerable });
    }
  } catch (_) {}
  try {
    const proto = Object.getPrototypeOf(document);
    const owner = [proto, Object.getPrototypeOf(proto)].find(p => p && Object.getOwnPropertyDescriptor(p, 'location'));
    const desc = owner && Object.getOwnPropertyDescriptor(owner, 'location');
    if (desc && desc.set && desc.configurable) {
      Object.defineProperty(owner, 'location', { get: desc.get, set(value) { record('document.location', value); desc.set.call(this, value); }, configurable: true });
    }
  } catch (_) {}
  // Page errors and unhandled rejections (#2144): only the error type, an
  // identifier quoted in the message (a property or code name) and the
  // public bundle positions; never message text, URLs or page content.
  const errorEntry = (kind, error) => {
    try {
      const name = (error && typeof error.name === 'string') ? error.name : typeof error;
      const quoted = String((error && error.message) || '').match(/'([A-Za-z_$][\w$]{0,40})'/);
      const stack = String((error && error.stack) || '').split('\n').slice(1, 9)
        .map(line => {
          const match = line.match(/([\w.-]+\.js|<anonymous>):(\d+):(\d+)\)?\s*$/);
          return match ? match[1] + ':' + match[2] + ':' + match[3] : '?';
        });
      const entry = { api: kind + ':' + name + (quoted ? ':' + quoted[1] : ''), same: null, doc: Math.round(performance.timeOrigin), at: Math.round(performance.now()), frames: stack };
      let list;
      try {
        list = JSON.parse(sessionStorage.getItem(KEY) || '[]');
        if (list.length < 24) list.push(entry);
        sessionStorage.setItem(KEY, JSON.stringify(list));
      } catch (_) {
        const memory = globalThis[KEY] || [];
        if (memory.length < 12) memory.push(entry);
        Object.defineProperty(globalThis, KEY, { value: memory, configurable: true, writable: true, enumerable: false });
      }
    } catch (_) {}
  };
  try {
    addEventListener('error', event => errorEntry('error', event && event.error), true);
    addEventListener('unhandledrejection', event => errorEntry('rejection', event && event.reason));
  } catch (_) {}
  // Apps often catch a failure and log it instead of leaving it unhandled.
  // Only an Error argument is recorded, through the same content-free entry.
  try {
    const consoleError = console.error;
    console.error = function (...args) {
      const error = args.find(arg => arg instanceof Error);
      if (error) errorEntry('console', error);
      return consoleError.apply(this, args);
    };
  } catch (_) {}
  try {
    const submit = HTMLFormElement.prototype.submit;
    HTMLFormElement.prototype.submit = function (...args) { record('form.submit', this.action || location.href); return submit.apply(this, args); };
  } catch (_) {}
})()
