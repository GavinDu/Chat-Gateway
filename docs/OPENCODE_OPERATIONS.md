# Using the gateway from OpenCode

Practical rules for running OpenCode against the local Chat Gateway with
ChatGPT and Meta AI (the two active providers). Each rule comes from a live
incident; the linked issue has the evidence.

## Use the tool-less `gateway` agent

The gateway is text-only: it cannot run OpenCode's tools. Configure a primary
agent that denies all tools and make it the default (`default_agent`):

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

OpenCode's default `build` agent sends a ~13 KB agent-harness system prompt
with a tool catalog:

- **Meta AI** blocks it at once with "Your request was blocked by our
  security system." With `chat-gateway/auto` the gateway fails over to
  ChatGPT; only when no other provider can take it does it return a final
  HTTP 400 `provider_refused` (#1873, #1854/#1855). The gateway does not
  reshape prompts to get past a provider's security filter. ChatGPT must
  therefore be healthy for `build` turns: a ChatGPT page whose login was
  rejected is now retired so the next attempt restores the newest synced
  session instead of failing every turn (#1948).
  After a refusal the gateway remembers it, keyed only by content-free
  hashes, for `refusal_memory_seconds` (default 30 min). Later turns of the
  same session, or with the same system prompt, go to ChatGPT first. A
  refused turn also waits up to `refusal_wait_seconds` (default 120 s) for a
  cooling ChatGPT instead of failing after the 30 s availability budget
  (#1951). Refusals are never followed up or retried on Meta AI.
- **ChatGPT** answers it, but treats it as a task (see the next section).

Sessions keep the agent they were created with. Resuming an old `build`
session keeps using `build`; start a new session or switch with shift+tab.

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
an ordinary turn, and 24,000 tokens for a compaction (the OpenCode plugin
labels it with `x-chat-gateway-request-kind: compaction`). Requests are also
capped at 512 KiB of message text and 128 KiB in the newest message.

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
requests on a real repository (#1872). The gateway cannot see or stop those
actions. **Disable connectors and agent tools on any account used by the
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

## Don't build in the gateway's VM during live use

The gateway's embedded browser runs on the same Colima VM CPUs as local
Docker builds. A cargo release build in the VM starved ChatGPT's page tasks
and failed three turns in a row; the same requests passed on an idle machine
(#1874). Build and run E2E while the gateway is idle, or give Colima enough
CPUs (`colima start --cpu <n>`) that a build cannot starve the gateway.

## Where to look when something fails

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
  traffic and, for a ChatGPT turn that ended without a reply, a DOM snapshot
  for offline replay (#1881–#1883). These files contain private content: keep
  them local and never commit them. The directory is a ring: pages write
  64 MiB segments, and the oldest are deleted once it holds more than
  `CHAT_GATEWAY_PROVIDER_RAW_CAPTURE_MAX_BYTES` (default 1 GiB, #1967;
  `scripts/docker-run.sh` forwards it).
