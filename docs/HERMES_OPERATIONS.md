# Using the gateway from Hermes Agent

Settings for running [Hermes Agent](https://hermes-agent.nousresearch.com/docs/)
(Nous Research) against the local Chat Gateway, as a coding agent or as the
main assistant. How Hermes reads its records and improves from them is in
[HERMES_EVOLUTION.md](HERMES_EVOLUTION.md). General behaviour (providers,
errors, timeouts, blocks) is the same as for OpenCode and is described in
[OPENCODE_OPERATIONS.md](OPENCODE_OPERATIONS.md).

**Evidence:** these settings come from Hermes Agent's public source (commit
`21a9ecf4`) and from replaying requests of that shape through the gateway's
chat route with a scripted provider (`src/main_tests/hermes_agent_tests.rs`).
No live Hermes session has been recorded yet.

## Configuration

In `~/.hermes/config.yaml`:

```yaml
model:
  provider: custom
  base_url: http://127.0.0.1:8080/v1
  api_key: local            # any text while the gateway's auth.keys is empty
  default: auto             # both providers, with failover
  context_length: 64000     # the smallest size Hermes accepts

compression:
  threshold_tokens: 24000   # summarise before the gateway's window cuts

auxiliary:
  title_generation:
    model_upgrade_enabled: false
  background_review:
    enabled: false

delegation:
  max_concurrent_children: 1

cron:
  max_parallel_jobs: 1

approvals:
  mode: manual
```

| Setting | Why |
|---|---|
| `default: auto` | `GET /v1/models` lists `auto` first when a provider is available, so a client that picks from that list can choose it. Prompts above 32,000 bytes go to Meta AI first. Pinned to ChatGPT, a long agent prompt takes minutes to enter (#2031). |
| `context_length: 64000` | Without it Hermes assumes 256,000 tokens. It refuses to start below 64,000. |
| `threshold_tokens: 24000` | The provider sees 24,000 tokens of an agent turn. Without this, Hermes summarises at 54,400 tokens or later, after older steps are already gone. |
| `title_generation` | Hermes' own title is kept. Otherwise it asks the model for one with a 30-second limit, which takes a provider slot and counts toward the daily cap. |
| `background_review` | Otherwise Hermes replays the conversation after some turns to update its memory and skills. Turn it on if you want that more than the speed. |
| `max_concurrent_children`, `max_parallel_jobs` | A provider answers one request at a time. Ten helpers, Hermes' default, only wait for each other and for you. |
| `approvals.mode: manual` | Hermes asks you about a risky command. Its default, `smart`, first asks the model, with a 30-second limit that a provider turn often passes. |

## What the gateway does for Hermes

- `GET /v1/models` lists `auto` (owned by `chat-gateway`) whenever at least
  one enabled provider is available. Chat with `model: auto` routes by the
  priority order in config and fails over to the next eligible provider.
- `reasoning_effort`, which Hermes always sends, is accepted and reported as
  not applied (#2322).
- Hermes' system prompt (working directory, project rules, skills, memory)
  stays in every agent turn while it takes at most 12,000 tokens (#2323).
- Tools that Hermes loads on demand, MCP tools included, reach the model by
  name through `tool_search` (#2325). On Gemini the 31,000-character limit
  leaves no room for that list; file, search and shell tools are kept first.

## Known limits

- `temperature` and `response_format` are still rejected with
  `unsupported_parameter`. Hermes retries without them.
- One provider runs one request at a time, so Hermes subagents
  (`delegate_task`) queue behind each other.
- Pictures, files and voice are not supported; `vision_analyze` fails. Give
  Hermes another provider under `auxiliary.vision` if you need them.
- Each provider takes 100 requests a day by default (`daily_request_cap`), and
  every step of a task is one. What daily use as the main assistant still
  lacks is collected in #2337.

## Measuring

```sh
cargo test --locked --bin chat-gateway-rs hermes_request_profile -- --ignored --nocapture
```

prints, for each request shape, the size sent, the provider chosen and what was
kept. Provider time is not part of it.
