import assert from 'node:assert/strict';
import test from 'node:test';
import plugin from './index.js';

const endpoint = 'http://127.0.0.1:18099/v1/chat/completions';
const developer = { role: 'developer', content: 'current instruction' };
const user = { role: 'user', content: 'current request' };

async function setUp() {
  const hooks = new Map();
  const cleanup = await plugin.setup({
    options: { endpoint },
    session: {
      async hook(kind, handler, options) {
        assert.deepEqual(options, { providerID: 'chat-gateway' });
        hooks.set(kind, handler);
        return { dispose() { hooks.delete(kind); } };
      },
    },
  });
  return { hooks, cleanup };
}

function makeEvent({ sessionID = 'session-one', url = endpoint, messages = [developer, user], kind = 'primary', body = {}, signal } = {}) {
  return {
    kind,
    sessionID,
    request: new Request(url, {
      method: 'POST',
      signal,
      headers: { 'Content-Type': 'application/json', 'Authorization': 'fixture', 'X-Conversation-Id': 'input-id' },
      body: JSON.stringify({ model: 'chatgpt/fake-model', stream: true, messages, ...body }),
    }),
  };
}

test('text mode preserves current instructions and the user while excluding failed replay', async () => {
  const { hooks, cleanup } = await setUp();
  const controller = new AbortController();
  const event = makeEvent({
    signal: controller.signal,
    messages: [developer, { role: 'user', content: 'cancelled' }, { role: 'assistant', content: 'partial' }, user],
    body: { max_completion_tokens: 3000, tools: [{ type: 'function' }], stream_options: { include_usage: true } },
  });
  await hooks.get('http.request')(event);
  assert.deepEqual(await event.request.json(), {
    model: 'chatgpt/fake-model',
    stream: true,
    conversation_mode: 'canonical',
    messages: [developer, user],
  });
  assert.equal(event.request.headers.get('Authorization'), 'fixture');
  assert.equal(event.request.redirect, 'error');
  controller.abort();
  assert.equal(event.request.signal.aborted, true);
  const title = {};
  hooks.get('title')(title);
  assert.equal(title.result, 'Chat Gateway');
  await cleanup();
  assert.equal(hooks.size, 0);
});

test('session identity survives plugin restart and separates independent sessions', async () => {
  const header = async (sessionID, model) => {
    const { hooks } = await setUp();
    const event = makeEvent({ sessionID, body: { model } });
    await hooks.get('http.request')(event);
    return event.request.headers.get('X-Conversation-Id');
  };
  const initial = await header('session-one', 'chatgpt/fake-model');
  assert.match(initial, /^opencode-[a-f0-9]{64}$/);
  assert.equal(initial, await header('session-one', 'metaai/fake-model'));
  assert.notEqual(initial, await header('session-two', 'chatgpt/fake-model'));
});

test('unexpected destinations, attachments, auxiliary calls, and requested tools fail closed', async () => {
  const { hooks } = await setUp();
  const hook = hooks.get('http.request');
  await assert.rejects(hook(makeEvent({ url: 'http://127.0.0.1:18099/other/v1/chat/completions' })), /configured/);
  await assert.rejects(hook(makeEvent({ messages: [{ role: 'user', content: [{ type: 'image_url' }] }] })), /plain text/);
  await assert.rejects(hook(makeEvent({ messages: [user, developer, user] })), /before conversation history/);
  await assert.rejects(hook(makeEvent({ kind: 'generate' })), /primary/);
  await assert.rejects(hook(makeEvent({ body: { tool_choice: 'required' } })), /requested tool/);
  await assert.rejects(hook(makeEvent({ body: { tools: {} } })), /tool definitions/);
  await assert.rejects(hook(makeEvent({ body: { max_completion_tokens: '400' } })), /output limit/);
  await assert.rejects(hook(makeEvent({ body: { stream_options: { include_usage: true, extra: true } } })), /streaming options/);
  await assert.rejects(plugin.setup({ options: { endpoint: 'http://example.org/v1/chat/completions' } }), /HTTPS/);
});
