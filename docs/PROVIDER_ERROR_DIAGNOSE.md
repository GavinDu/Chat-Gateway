# Provider error diagnose and failover

Sometimes a provider answers with its own error text instead of a reply:
a render failure, "something went wrong", a rate-limit bubble, or a short
content-policy notice. That text used to look like a successful answer on
providers whose adapter did not already treat it as a failed turn.

When the whole reply is one of those notices, the gateway now:

1. Treats the turn as a failed attempt. The notice is never committed to
   conversation memory and never delivered as the client's answer.
2. Fails over to the next eligible provider with the existing priority and
   cooldown rules. The original prompt is not sent again to the provider
   that returned the notice.
3. After the client request has finished routing, opens a **separate**
   conversation on the original provider and asks `explain the {error}`,
   with the actual notice filled in. The explanation is stored in the
   request audit. It is not written to the client's conversation, memory,
   or response.

Asking is skipped when it cannot help: the provider is signed out, a
challenge or CAPTCHA page paused it, the composer never accepted a prompt,
the send is unconfirmed, or the failure is a timeout or busy slot.

## Isolation

The diagnose chat uses `has_history: false` and no provider thread URL, so
it starts a new provider conversation. It does not reuse the client's
conversation id. The client's stored transcript holds only the user prompt
and the answer from the provider that actually replied.

## Audit and metrics

The client request gets a `provider_error_notice` span with the notice
text. The diagnose chat is its own audit record:

| Field | Value |
|---|---|
| `path` | `/internal/provider-diagnose` |
| `request_kind` | `provider_diagnose` |
| spans | `attempt_dispatched` (the explain prompt), `provider_diagnose` (error text and explanation) |

`scripts/evolve.py` leaves `provider_diagnose` out of the traffic it
measures, the same way it leaves out `audit_triage` and `self_improvement`.
Diagnose does not go through `/v1/chat/completions`, so it is not counted
in `gateway_chat_input_requests_total`.

Hermes can read the explanation from the audit records. Secrets in that
text are masked for non-admin readers like any other stored content.

## Configuration

```yaml
server:
  provider_diagnose:
    daily_cap: 20
    min_interval_seconds: 30
    prompt: "explain the {error}"
    # enabled: false   # skip the explain session; default is on
```

Diagnose still uses the provider's pacing and daily request cap. The
diagnose daily cap and interval are extra limits so a burst of notices
cannot open unbounded extra chats. Set `enabled: false` to keep failover
on notices and skip the explain session.

The client answer is never delayed for diagnose: the explain chat starts
after routing finishes and runs in the background.
