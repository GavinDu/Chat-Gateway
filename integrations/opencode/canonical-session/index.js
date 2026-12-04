import { createHash } from 'node:crypto';

function configuredEndpoint(value) {
  let endpoint;
  try {
    endpoint = new URL(value);
  } catch {
    throw new Error('Chat Gateway requires an absolute chat completions endpoint.');
  }
  const loopback = ['127.0.0.1', '[::1]', 'localhost'].includes(endpoint.hostname);
  if (!(endpoint.protocol === 'https:' || (endpoint.protocol === 'http:' && loopback)) ||
      endpoint.username || endpoint.password || endpoint.search || endpoint.hash ||
      !endpoint.pathname.endsWith('/v1/chat/completions')) {
    throw new Error('Chat Gateway requires an exact HTTPS or loopback HTTP chat completions endpoint.');
  }
  return endpoint.href;
}

function isInstruction(message) {
  return message?.role === 'system' || message?.role === 'developer';
}

function isPlainText(message) {
  return typeof message?.content === 'string' &&
    Object.keys(message).every(key => key === 'role' || key === 'content');
}

async function canonicalRequest(event, endpoint) {
  if (event.request.method !== 'POST' || event.request.url !== endpoint) {
    throw new Error('OpenCode request did not match the configured Chat Gateway endpoint.');
  }
  if (event.kind !== 'primary') {
    throw new Error('Chat Gateway text mode supports primary session turns only.');
  }
  if (typeof event.sessionID !== 'string' || !event.sessionID.trim()) {
    throw new Error('Chat Gateway requires an OpenCode session identifier.');
  }

  const body = await event.request.clone().json();
  if (!Array.isArray(body?.messages)) {
    throw new Error('Chat Gateway requires text chat messages.');
  }
  const current = body.messages.at(-1);
  if (current?.role !== 'user' || !isPlainText(current) || !current.content.trim()) {
    throw new Error('Chat Gateway requires a current user message containing plain text.');
  }

  // Current request instructions are sent by OpenCode before conversation
  // history. If their placement changes, fail rather than silently drop them.
  const instructions = [];
  let inHistory = false;
  for (const message of body.messages.slice(0, -1)) {
    if (isInstruction(message)) {
      if (inHistory || !isPlainText(message)) {
        throw new Error('Chat Gateway requires system and developer text instructions before conversation history.');
      }
      instructions.push(message);
    } else {
      inHistory = true;
    }
  }

  if (body.tool_choice != null && !['none', 'auto'].includes(body.tool_choice)) {
    throw new Error('Chat Gateway text mode cannot execute a requested tool.');
  }
  if (body.tools != null && !Array.isArray(body.tools)) {
    throw new Error('Chat Gateway text mode received invalid tool definitions.');
  }
  for (const cap of [body.max_completion_tokens, body.max_tokens]) {
    if (cap != null && (!Number.isSafeInteger(cap) || cap < 0)) {
      throw new Error('Chat Gateway text mode received an invalid output limit.');
    }
  }
  if (body.stream_options != null &&
      (typeof body.stream_options.include_usage !== 'boolean' ||
       Object.keys(body.stream_options).some(key => key !== 'include_usage'))) {
    throw new Error('Chat Gateway text mode cannot honor these streaming options.');
  }

  // Opt-in text mode omits the default tool advertisement and API output
  // caps. Keep the gateway validator in charge of every other field.
  const { max_completion_tokens, max_tokens, tools, tool_choice, stream_options, ...forwarded } = body;
  const identity = createHash('sha256')
    .update(JSON.stringify(['chat-gateway/opencode/v1', endpoint, event.sessionID]))
    .digest('hex');
  const headers = new Headers(event.request.headers);
  headers.delete('content-length');
  headers.set('X-Conversation-Id', 'opencode-' + identity);
  headers.set('X-Chat-Gateway-Request-Kind', 'primary');
  event.request = new Request(event.request, {
    headers,
    redirect: 'error',
    body: JSON.stringify({
      ...forwarded,
      conversation_mode: 'canonical',
      messages: [...instructions, current],
    }),
  });
}

export default {
  id: 'local.chat-gateway-canonical-session',
  async setup(ctx) {
    const endpoint = configuredEndpoint(ctx.options?.endpoint);
    const providerID = ctx.options?.providerID ?? 'chat-gateway';
    if (typeof providerID !== 'string' || !providerID.trim()) {
      throw new Error('Chat Gateway requires a dedicated OpenCode provider ID.');
    }
    const wire = await ctx.session.hook('http.request', event => canonicalRequest(event, endpoint), { providerID });
    let title;
    try {
      title = await ctx.session.hook('title', event => {
        event.result ??= 'Chat Gateway';
      }, { providerID });
    } catch (error) {
      await wire.dispose();
      throw error;
    }
    return async () => {
      await Promise.all([wire.dispose(), title.dispose()]);
    };
  },
};
