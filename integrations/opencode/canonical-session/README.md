# OpenCode 2 canonical text sessions

This opt-in plugin targets OpenCode 2.4 and Chat Gateway builds that accept `"conversation_mode": "canonical"`. It lets Chat Gateway reconstruct each turn from its own successful transcript. OpenCode sends the current user message and current instructions. An interrupted reply retained by OpenCode stays outside subsequent provider prompts and durable turns.

This profile supports text chat. Tools, attachments, manual OpenCode compaction and auxiliary generation through this provider are unsupported. Use a separate provider for those capabilities. The plugin omits generated OpenAI token limits, tool definitions and streaming-usage options because browser-backed providers cannot enforce them. The gateway reports its own estimated usage. Avoid setting token limits, tools or usage requirements for this provider. Titles are generated locally as “Chat Gateway”.

## Configuration

Register the local package in the OpenCode project configuration. Replace the path and loopback address with your own. Use the same gateway base URL and provider ID in both entries. For a remote gateway use HTTPS. This package binds itself to the exact chat completions endpoint and refuses redirects.

```json
{
  "model": "chat-gateway/chatgpt",
  "plugins": [
    {
      "package": "/absolute/path/to/Chat-Gateway/integrations/opencode/canonical-session",
      "options": { "endpoint": "http://127.0.0.1:8099/v1/chat/completions" }
    }
  ],
  "compaction": { "auto": false, "background": false },
  "providers": {
    "chat-gateway": {
      "name": "Chat Gateway text",
      "package": "@opencode/ai/providers/openai-compatible",
      "env": ["CHAT_GATEWAY_API_KEY"],
      "settings": { "baseURL": "http://127.0.0.1:8099/v1" },
      "compatibility": { "streamUsage": false },
      "models": {
        "chatgpt": { "modelID": "chatgpt", "name": "ChatGPT" },
        "metaai": { "modelID": "metaai", "name": "Meta AI" }
      }
    }
  }
}
```

Use model IDs configured by your gateway. Keep its API key in the OpenCode process environment. Use one Chat Gateway ownership identity for a given OpenCode session. A separate OpenCode session gets a distinct opaque conversation ID. An existing OpenCode session starts a new gateway-managed transcript when switching to this profile for the first time. To keep a transcript across restarts, retain the same OpenCode session, endpoint and gateway database. Provider changes at the same endpoint can use that session’s canonical history.

## Gateway HTTP contract

Set `conversation_mode` to `"canonical"`, provide one `X-Conversation-Id`, and send optional plain-text system or developer messages followed by exactly one nonempty text user message. The gateway uses those instructions for the current turn, reads completed history for the authenticated owner, and persists just the new user and the successful assistant response. It does a bounded replay for these requests, without certifying an upstream thread that could keep old instructions. User-supplied assistant history, multiple user turns and ambiguous conversation IDs are rejected before provider dispatch. Clients that omit the conversation mode retain the existing transcript-import behavior.

Run the local JavaScript fixtures with `node --test integrations/opencode/canonical-session/index.test.js`.
