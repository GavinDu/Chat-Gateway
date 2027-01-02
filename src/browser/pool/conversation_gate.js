// Armed only for a fresh chat after an in-page reset. A send that still
// carries the previous conversation id is rejected before it leaves the page.
(() => {
  if (globalThis.__cgConversationGate) return;
  const state = {
    armed: false,
    previous: '',
    blocked: false,
    sawSend: false,
    requestNew: false,
  };
  const sendUrl = (url) => {
    const text = String(url || '');
    return /\/backend-api\/(?:f\/)?conversation(?:$|[/?])/.test(text)
      || /StreamGenerate|BardChatUi|batchexecute/.test(text)
      || /graphql/i.test(text)
      || /\/api\/.*(?:conversation|chat|completion)/i.test(text);
  };
  const inspect = (url, body) => {
    if (!state.armed || !sendUrl(url)) return true;
    state.sawSend = true;
    const haystack = String(url || '') + '\n' + String(body || '');
    if (state.previous && haystack.includes(state.previous)) {
      state.blocked = true;
      state.requestNew = false;
      return false;
    }
    state.requestNew = true;
    return true;
  };
  const nativeFetch = globalThis.fetch;
  if (typeof nativeFetch === 'function') {
    globalThis.fetch = function fetch(input, init) {
      const url = typeof input === 'string' ? input : (input && input.url) || '';
      const body = init && init.body != null ? init.body : (input && input.body);
      if (!inspect(url, body)) {
        return Promise.reject(new Error('leak_blocked'));
      }
      return nativeFetch.apply(this, arguments);
    };
  }
  const xhrOpen = XMLHttpRequest.prototype.open;
  const xhrSend = XMLHttpRequest.prototype.send;
  XMLHttpRequest.prototype.open = function open(method, url, ...rest) {
    this.__cgUrl = url;
    return xhrOpen.call(this, method, url, ...rest);
  };
  XMLHttpRequest.prototype.send = function send(body) {
    if (!inspect(this.__cgUrl, body)) {
      throw new Error('leak_blocked');
    }
    return xhrSend.call(this, body);
  };
  globalThis.__cgConversationGate = state;
})();
