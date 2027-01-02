// Armed only for a fresh chat after an in-page reset. Inspect a cloned
// request body so the original send is left intact. A body that still names
// the previous conversation is either rewritten into a new conversation or
// rejected before it leaves the page.
(() => {
  if (globalThis.__cgConversationGate) return;
  const state = {
    armed: false,
    previous: '',
    rewrite: false,
    blocked: false,
    rewritten: false,
    sawSend: false,
    requestNew: false,
    meta: null,
  };
  const sendUrl = (url) => {
    const text = String(url || '');
    return /\/backend-api\/(?:f\/)?conversation(?:$|[/?])/.test(text)
      || /StreamGenerate|BardChatUi|batchexecute/.test(text)
      || /gemini\.google\.com/.test(text) && /f\.req|StreamGenerate|batchexecute|BardChatUi/.test(text)
      || /graphql/i.test(text)
      || /\/api\/.*(?:conversation|chat|completion)/i.test(text);
  };
  const endpointKind = (url) => {
    const text = String(url || '');
    if (/\/backend-api\/(?:f\/)?conversation/.test(text)) return 'chatgpt_conversation';
    if (/StreamGenerate|BardChatUi|batchexecute|gemini\.google\.com/.test(text)) return 'gemini_stream';
    if (/graphql/i.test(text)) return 'graphql';
    return 'conversation_api';
  };
  const responseConversationId = (text) => {
    const match = String(text || '').match(/"(?:conversation_id|conversationId|thread_id|threadId)"\s*:\s*"([^"]+)"/);
    return match ? match[1] : '';
  };
  const chatgptSend = (url) => /\/backend-api\/(?:f\/)?conversation(?:$|[/?])/.test(String(url || ''));
  const freshRoot = () => {
    if (globalThis.crypto && typeof crypto.randomUUID === 'function') return crypto.randomUUID();
    return 'root-' + String(Date.now()) + '-' + String(Math.random()).slice(2);
  };
  const rewriteChatgpt = (text) => {
    let value;
    try { value = JSON.parse(text); } catch (_) { return null; }
    if (!value || typeof value !== 'object' || Array.isArray(value)) return null;
    if (!('messages' in value) && !('parent_message_id' in value) && !('conversation_id' in value)) return null;
    value.conversation_id = null;
    value.parent_message_id = freshRoot();
    try { return JSON.stringify(value); } catch (_) { return null; }
  };
  const decide = (url, bodyText) => {
    if (!state.armed || !sendUrl(url)) return { allow: true, body: bodyText };
    state.sawSend = true;
    const haystack = String(url || '') + '\n' + String(bodyText || '');
    const reused = !!(state.previous && haystack.includes(state.previous));
    state.meta = Object.assign({}, state.meta || {}, {
      endpoint: endpointKind(url),
      previousIdPresent: reused,
      sawFreq: /(?:^|[&?])f\.req=/.test(String(bodyText || '')) || String(bodyText || '').includes('f.req'),
    });
    if (!reused) {
      state.blocked = false;
      state.requestNew = true;
      return { allow: true, body: bodyText };
    }
    if (state.rewrite && chatgptSend(url) && typeof bodyText === 'string') {
      const rewritten = rewriteChatgpt(bodyText);
      if (rewritten && !rewritten.includes(state.previous)) {
        state.rewritten = true;
        state.blocked = false;
        state.requestNew = true;
        return { allow: true, body: rewritten };
      }
    }
    state.blocked = true;
    state.requestNew = false;
    return { allow: false, body: bodyText };
  };
  const noteResponse = async (url, response) => {
    if (!state.armed || !sendUrl(url) || !response) return;
    let bytes = 0;
    let events = [];
    let conversation = 'absent';
    let parent = false;
    try {
      const text = await response.clone().text();
      bytes = text.length;
      for (const line of text.split('\n')) {
        if (events.length >= 6) break;
        if (line.startsWith('event:')) events.push(line.slice(6).trim().slice(0, 40));
        else if (line.startsWith('data:')) {
          const payload = line.slice(5).trim();
          if (payload === '[DONE]') events.push('done');
          else {
            try {
              const value = JSON.parse(payload);
              if (value && typeof value === 'object') events.push(Object.keys(value).slice(0, 4).join(','));
            } catch (_) { events.push('data'); }
          }
        }
      }
      const responseId = responseConversationId(text);
      if (state.previous && (text.includes(state.previous) || responseId === state.previous)) conversation = 'old';
      else if (responseId || /"conversation_id"\s*:\s*"[^"]+"/.test(text)) conversation = 'new';
      parent = /"parent_message_id"\s*:/.test(text) || /parent_message_id/.test(String(url));
      state.responseConversationId = responseId;
    } catch (_) {}
    state.meta = Object.assign({}, state.meta || {}, {
      status: response.status || 0,
      contentType: String((response.headers && response.headers.get && response.headers.get('content-type')) || ''),
      bytes,
      events,
      conversation,
      parent,
      rewritten: !!state.rewritten,
      blocked: !!state.blocked,
      responseConversationId: state.responseConversationId || '',
    });
  };
  const readBody = async (input, init) => {
    if (init && typeof init.body === 'string') return init.body;
    if (init && init.body && typeof init.body.toString === 'function' && typeof URLSearchParams !== 'undefined' && init.body instanceof URLSearchParams) {
      return init.body.toString();
    }
    if (typeof Request !== 'undefined' && input instanceof Request) {
      try { return await input.clone().text(); } catch (_) { return ''; }
    }
    if (init && init.body != null && typeof init.body !== 'string') return '';
    return '';
  };
  const nativeFetch = globalThis.fetch;
  if (typeof nativeFetch === 'function') {
    globalThis.fetch = async function fetch(input, init) {
      const url = typeof input === 'string' ? input : (input && input.url) || '';
      if (!state.armed || !sendUrl(url)) return nativeFetch.apply(this, arguments);
      const bodyText = await readBody(input, init);
      const decision = decide(url, bodyText);
      if (!decision.allow) return Promise.reject(new Error('leak_blocked'));
      let response;
      if (decision.body !== bodyText && init && typeof init.body === 'string') {
        response = await nativeFetch.call(this, input, Object.assign({}, init, { body: decision.body }));
      } else if (decision.body !== bodyText && typeof Request !== 'undefined' && input instanceof Request) {
        response = await nativeFetch.call(this, new Request(input, { body: decision.body }));
      } else {
        response = await nativeFetch.apply(this, arguments);
      }
      await noteResponse(url, response);
      return response;
    };
  }
  const xhrOpen = XMLHttpRequest.prototype.open;
  const xhrSend = XMLHttpRequest.prototype.send;
  XMLHttpRequest.prototype.open = function open(method, url, ...rest) {
    this.__cgUrl = url;
    return xhrOpen.call(this, method, url, ...rest);
  };
  XMLHttpRequest.prototype.send = function send(body) {
    const text = typeof body === 'string' ? body : '';
    const decision = decide(this.__cgUrl, text);
    if (!decision.allow) throw new Error('leak_blocked');
    return xhrSend.call(this, decision.body !== text ? decision.body : body);
  };
  globalThis.__cgConversationGate = state;
})();
