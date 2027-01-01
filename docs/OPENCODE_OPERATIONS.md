# Using the gateway from OpenCode

Practical rules for running OpenCode against the local Chat Gateway with
ChatGPT and Meta AI (the two active providers). Each rule comes from a live
incident; the linked issue has the evidence.

## Quick start: unmodified OpenCode

No fork, patch or plugin is needed. Point a standard OpenAI-compatible
provider at the gateway:

```jsonc
{
  "providers": {
    "chat-gateway": {
      "name": "Chat Gateway",
      "package": "@ai-sdk/openai-compatible",
      "settings": { "baseURL": "http://127.0.0.1:8080/v1", "apiKey": "local" },
      "models": {
        // Both providers, with failover: the recommended model for agents.
        "auto": {
          "modelID": "auto",
          "capabilities": { "tools": true, "input": ["text"], "output": ["text"] },
          "limit": { "context": 24000, "output": 4096 }
        },
        "chatgpt": {
          "modelID": "chatgpt/gpt-4o",
          "capabilities": { "tools": true, "input": ["text"], "output": ["text"] },
          "limit": { "context": 24000, "output": 4096 }
        },
        "metaai": {
          "modelID": "metaai/meta-ai",
          "capabilities": { "tools": true, "input": ["text"], "output": ["text"] },
          "limit": { "context": 24000, "output": 4096 }
        }
      }
    }
  }
}
```

`apiKey` can be any text while `auth.keys` is empty. Who does what:

| Part | Role |
|---|---|
| OpenCode | user interface; runs every tool, under its own permissions |
| Gateway | keeps the conversation, adds its own short instructions and the tool list, translates calls and results; never runs a tool |
| Provider | reasoning and text |

The gateway's instructions (`src/conversation_harness.rs`, version 2,
hashed in the audit) open every agent prompt with an `ABOUT THIS MESSAGE`
block that says plainly who wrote the message and that the listed tools run
in the user's app (#2034). OpenCode's system prompt is passed on as ordinary
conversation after the tool list.

Standard request fields: `stream_options.include_usage` works.
`max_tokens`, `max_completion_tokens` and `reasoning_effort` are accepted but
**not applied**: a browser provider has no such control. The answer lists them
in `x_gateway_ignored_parameters`. `temperature`, `top_p` and other unknown
fields are rejected with `unsupported_parameter`.

An optional plugin can label requests (`x-chat-gateway-request-kind`) and
make titles locally, which saves ChatGPT's single slot. Without labels, a
request that replays its own history gets the larger 24,000-token window, so
summaries work.

## What each provider can do

`GET /v1/models` reports this per model in `x_gateway_capabilities`.

| Provider | Chat | Client tools | Evidence |
|---|---|---|---|
| ChatGPT | yes | supported | live OpenCode agent runs since 2026-12-18, account default model (#1984). It sometimes tries its own sandbox first and needs the gateway's follow-up. Prompts above 32,000 bytes, tool catalog included, are slow to enter and go to Meta AI first (#2031, #2324) |
| Meta AI | yes | supported | live OpenCode agent runs through `auto` since 2026-12-20 with harness version 2 (#2034, #1980). It refuses some long prompts (seen at 50–80 KB, #1873); the refusal is final and the turn fails over |
| Qwen, Claude, Gemini, Grok, Manus, Mistral, Perplexity | not verified here | unknown | none |

`unknown` means do not rely on it. The gateway still passes tools on, and a
refusal is returned as it is. Every configured ChatGPT model name is an alias
of the account's default model; the gateway does not select a model (#1984).

## The tool-less `gateway` agent

For chat without tools, configure a primary agent that denies all tools and
make it the default (`default_agent`). For agents that run tools, see "Tool calls" below.

```jsonc
"agents": {
  "gateway": {
    "mode": "primary",
    "model": "chat-gateway/auto",
    "permissions": [{ "action": "*", "resource": "*", "effect": "deny" }],
    "system": "You are a concise software engineering assistant ... You cannot run tools ..."
  }
}
```

OpenCode's default `build` agent sends a ~13 KB agent system prompt with a
tool catalog. Both providers take it inside the gateway's harness. When a
provider refuses ("Your request was blocked by our security system." on Meta
AI, a typed refusal frame or a withdrawn reply, #2046), the refusal is final
for that provider: with `chat-gateway/auto` the same prompt goes to the other
provider, and only when no other provider can take it does the gateway return
HTTP 400 `provider_refused` (#1873, #1854/#1855). The gateway never rewords a
prompt to get past a provider's security filter, and never follows up a
refusal.

After a refusal the gateway remembers it, keyed only by content-free hashes,
for `refusal_memory_seconds` (default 30 min): later turns of the same
session, or with the same system prompt, try the other provider first. A
refused turn waits up to `refusal_wait_seconds` (default 120 s) for a cooling
alternative, and while the other provider is only busy the refused one is not
used early (#1951, #2044). A ChatGPT page whose login was rejected is retired
so the next attempt restores the newest synced session (#1948).

Sessions keep the agent they were created with. Resuming an old `build`
session keeps using `build`; start a new session or switch with shift+tab.

## Tool calls: running OpenCode agents through the gateway

The gateway accepts OpenAI function tools (#1980): `tools`, `tool_choice`
(`auto`, `required`, `none` or a named function), `parallel_tool_calls`,
assistant `tool_calls` and `role: tool` results. The provider never runs a
tool; OpenCode does.

- **Request:** the gateway puts a compact tool protocol in front of the
  provider prompt: each tool's complete signature (every enum value, nested
  field and constraint; the full JSON schema when a signature cannot express
  it), the first paragraph of its description, and short parameter notes
  (dropped above 16 KB). `tool_search` and `execute_code` keep their whole
  description, up to 4,000 characters, because it lists what they can reach
  (#2325). It asks the
  model to answer with fenced `tool_call` blocks and not to use its own
  tools or connectors.
- **Response:** a block naming an offered tool becomes an OpenAI `tool_calls`
  entry with `finish_reason: "tool_calls"`, in JSON and SSE. On a tool
  request the SSE answer is held until complete, so a call is never streamed
  as text. A `tool_call` block for an unknown tool, or one with invalid
  JSON, gets one corrective follow-up; if that fails too it is delivered as
  text, never as a call. A call followed only by extra closing brackets
  (`}` or `]`) is accepted and marked `repaired: trailing_brackets` in the
  audit (#2048).
- **Which tools:** `auth.keys[].tool_allowlist` limits the tools a key may
  offer; others are left out, and requiring one fails with 403
  `tool_not_allowed`. Without it the client's own list applies, and the
  client enforces its permissions when it runs a call. If the list would
  exceed 16,000 tokens, whole tools are left out (last ones first; the
  required tool and tools already used stay). A `tool_selection` audit span
  records the counts.
- **Size:** the current request, the user's task, and the instructions are
  never cut. Together they may take 64,000 tokens; beyond that the request
  fails with `context_budget_exceeded`.
- **History:** earlier calls and their results go back to the provider as
  transcript text in the same fenced form. When the last messages are tool
  results, they are the active request.
- **Nudge:** a provider sometimes answers a coding task with a plan in text
  instead of a call. On a large task ChatGPT first runs its own sandbox
  (`functions.exec`, `container.exec`), which cannot see the user's
  machine. A text answer ends OpenCode's agent loop, so when a tool request
  gets text and either the provider ran its own tools in that turn or the
  request returned tool results, the gateway sends one follow-up
  in a new chat: the turn's context with the protocol, the answer so far,
  and "reply with the tool_call block for your next step, or DONE". The
  follow-up's answer is appended only if it calls a tool. Otherwise the
  original answer stands, so a real final answer still ends the task (a
  `tool_nudge` audit span, #1984). When the provider ran no tools of its
  own, the text is probably final: the follow-up then offers DONE first,
  and a call that exactly repeats one already made for the task is ignored
  (#2022). The first turn of a task is not nudged, and an answer that
  says it will not use the tool format is never followed up (#2034).
- **Known gaps:** a text answer that announces more work right after an
  OpenCode compaction (`<conversation-checkpoint>`) is not nudged and ends
  the agent loop (#2054); ChatGPT's `input_too_large` error is not yet
  recognized, so its own message can come back as the answer (#2057).
- **Queueing:** OpenCode sends a compaction while its long turn holds
  ChatGPT's only slot. A request whose candidates are only busy now queues
  for the slot up to `server.busy_wait_seconds` (default 300) instead of
  failing with 429 after `availability_wait_seconds` and being retried
  every 30 s.
- **Audit:** every tool request records a content-free `tool_reply` span
  (`outcome` is `calls`, `text` or `invalid`, plus the call count and a
  reason).

To let an OpenCode agent use tools, declare tool support on the gateway
model and give the agent permissions (or use the default `build` agent):

```jsonc
"chatgpt": {
  "modelID": "chatgpt/gpt-4o",
  "capabilities": { "tools": true, "input": ["text"], "output": ["text"] },
  ...
}
```

ChatGPT's own connectors still see the prompt. Use tools only on an account
with connectors and agent tools turned off (see below, #1872).

## Answers that stop partway get a follow-up

When a provider stalls, times out or ends its stream after part of an answer,
the gateway sends the conversation context, the partial answer and the
configured follow-up text (`server.follow_up.prompt`, default `continue`) to
the same provider in a new chat. It streams the continuation after the text
already sent and stores the whole answer. This works for every provider, or
only for those listed in `server.follow_up.providers`. `max_attempts`
(1–3, default 1) bounds it, and `enabled: false` turns it off. The audit
shows each one as a `follow_up` span (#1951). The follow-up repeats the
turn's context to the provider, so leave it off for providers whose
connectors can act on that context, such as ChatGPT with the GitHub
connector enabled.

## Declare a context limit so compaction fits the gateway

The provider sees only a recent window of the conversation: 8,000 tokens for
an ordinary turn, 24,000 tokens for an agent turn (one that offers tools,
labelled or not, #2031, #2323), and 24,000 tokens for a compaction (the OpenCode plugin
labels it with `x-chat-gateway-request-kind: compaction`). Requests are also
capped at 512 KiB of message text and 128 KiB in the newest message.
In an agent turn the client's leading system prompt stays in front of that
window, and older steps make room for it, as long as it takes at most 12,000
tokens (#2323).

Without a model `limit`, OpenCode compacts only when its own window is full.
A session at ~374K tokens failed compaction with HTTP 400 (#1928); with a
larger limit the compaction is accepted but the history is cut before the
provider sees it, and the summary comes back empty (#1932). Declare the
compaction window as the model's context:

```jsonc
"auto": {
  "name": "cg-auto",
  "limit": { "context": 24000, "output": 4096 },
  ...
}
```

A session that already exceeds the window cannot be summarized faithfully
through the gateway: start a new session.

## Turn off provider-side connectors and agent tools

ChatGPT runs its own tools for prompts it receives through the gateway. With
the GitHub connector enabled, agentic prompts created a branch and opened pull
requests on a real repository (#1872). The gateway detects such activity on
ChatGPT but cannot stop it: `x_gateway_outcome.provider_tool_calls` in the
answer is above 0, the outcome is `provider_side_tool_activity` for a text
answer, `gateway_provider_tool_use_total` counts it by tool, and telemetry
raises a finding. **Disable connectors and agent tools on any account used by the
gateway.** A send the gateway cannot confirm is no longer failed over or
retried (#1870, HTTP 424 `provider_delivery_unknown`), so one prompt is not
delivered twice. The same applies to a timeout once a provider has accepted
the request (#1880): it ends with the same 424 rather than a retryable 429,
because the prompt may already be in the conversation. Resend deliberately if
you still need the answer.

## Stop retries of failed sessions

OpenCode's background service (`opencode serve --service`) keeps re-sending a
failed turn, every ~30 s, even after the CLI exits. With one browser slot per
provider, that starves every other request (`429 all eligible providers are
busy`) (#1871). Failures after a provider accepted a turn now end with a
non-retryable 424 (#1870, #1880), which OpenCode does not retry, so this loop
should no longer start from them. A session still stuck retrying can be
stopped with:

```sh
opencode session list                # find the failing session
opencode session delete <session-id> # stops its retries
```

## Client timeouts

For `stream: true`, the gateway sends response headers only once the first
content is ready, so a failure before any output still returns a real HTTP
status and can fail over (#1831). Until then the client receives no bytes.
That window is about as long as the provider takes to produce its first
complete block, which is often the whole short answer (live: 25–40 s on
ChatGPT). A client's request or first-byte timeout must therefore be at least
the provider `timeout_seconds` (default 120 s) plus queueing.
OpenCode's default (300 s) meets this; don't lower it below that.

The gateway caps its own wait for that first event with
`server.first_event_timeout_seconds` (default 240 s, #2080), deliberately
below the 300 s client default. A provider that accepts a prompt and then
never answers is therefore recorded as a `timeout` and the pool fails over,
instead of the client disconnecting first and the stuck provider staying
first in line. Keep the setting below your client's timeout.

## Provider blocks

When a provider reports a temporary block for the account (for example
ChatGPT's "unusual activity ... try again later" stream error), the attempt
ends at once with reason `provider_blocked` (HTTP 503 `provider_blocked` if
no other provider answers). The provider is then skipped for 30 minutes, then
2 h, 6 h and 24 h as blocks repeat; after each cooldown one request probes it,
and only a success resets the ladder (#2081, #2082). The gateway never works
around a block (#1873). Ease off sustained traffic on that provider.

## Don't build in the gateway's VM during live use

The gateway's embedded browser runs on the same Colima VM CPUs as local
Docker builds. A cargo release build in the VM starved ChatGPT's page tasks
and failed three turns in a row; the same requests passed on an idle machine
(#1874). Build with `python3 scripts/upgrade.py build --ref <commit>`, which
gives the gateway the CPU first ([UPGRADES.md](UPGRADES.md)), or build and run
E2E while the gateway is idle.

## Where to look when something fails

| What you see | Meaning | What to do |
|---|---|---|
| 400 `provider_refused` | the provider declined; final | use another provider, or chat without tools |
| 400 `context_budget_exceeded` | the current request is too large | send less in one turn, or start a new session |
| 403 `tool_not_allowed` | the key's `tool_allowlist` excludes a required tool | change the key or the request |
| 424 `provider_delivery_unknown` | the prompt may have been delivered | check, then resend deliberately |
| 502 after a ~30 s wait, trail `candidate_skipped` for every provider | all providers cooling down or at their `daily_request_cap` (#2058) | check `/v1/audit/requests` and `/health`; a cap clears at UTC midnight |
| `x_gateway_outcome.outcome: malformed_output` | the model's call was invalid (`reason`) | retry the turn |
| `x_gateway_outcome.outcome: provider_side_tool_activity` | the provider ran its own tools | check the account's connectors |

- Every answer ends with a reference such as `chatgpt-s6761c3a2-r53889bc0`
  (provider, provider conversation, gateway request); errors end with
  `[ref …]`. `GET /v1/audit/requests/<reference>` opens that request's audit
  record. An answer without a reference did not come through the gateway.
- `docker logs chat-gateway`: each request ends with `chat request lifecycle
  completed … outcome=… trail=tried: provider[reason@stage]`.
- `V8 watchdog overrun inside a native op op=…` and `V8 watchdog overrun
  stack frames=…` name the engine operation or page script that hung (#1866,
  #1867).
- Opt-in raw capture (`CHAT_GATEWAY_PROVIDER_RAW_CAPTURE=1`) records provider
  traffic (HTTP bodies, Meta AI websocket frames) and, for a ChatGPT turn that ended without a reply, a DOM snapshot
  for offline replay (#1881–#1883). These files contain private content: keep
  them local and never commit them. The directory is a ring: pages write
  64 MiB segments, and the oldest are deleted once it holds more than
  `CHAT_GATEWAY_PROVIDER_RAW_CAPTURE_MAX_BYTES` (default 1 GiB, #1967;
  `scripts/docker-run.sh` forwards it).
