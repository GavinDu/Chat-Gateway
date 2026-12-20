# Gateway conversation IR: wire and transcript invariants

Status: the canonical model in `src/conversation_ir.rs` is the request path of every chat completion, JSON and SSE (#1992). Finished turns use the normalized outcome in `src/turn_outcome.rs` (#1995).

## Ownership boundaries

- The HTTP boundary owns validation and conversion from OpenAI-compatible JSON into gateway-owned conversation semantics.
- `ChatMessage` and the existing conversation store remain the durable transcript contract. This change does not add a second history or memory store.
- Browser-backed provider adapters remain text-only. Unsupported modalities and message metadata are rejected rather than silently discarded.
- Client tools remain client-executed. The gateway validates, translates, and associates tool calls/results; it never executes a tool.
- Provider-specific browser/DOM state is outside the conversation model.

## Message semantics

The accepted roles are system, developer, user, assistant, and tool. Message ordering is significant. The current boundary accepts text content and arrays containing only text parts; non-text parts fail with a position-specific validation error.

An assistant message may contain zero or more OpenAI function `tool_calls`. Each call has an opaque, nonempty ASCII ID (maximum 128 bytes), a validated tool name, and function arguments. IDs must be unique within the submitted transcript. Call order is preserved.

A tool result may identify its originating call with `tool_call_id`. When supplied, that ID must refer to an earlier assistant call, may be resolved only once, and an optional result `name` must agree with the originating function name. This prevents unknown, duplicate, or cross-associated tool results from being accepted. Legacy tool messages without `tool_call_id` retain their existing name/text behavior.

## Authority and trust

- Current user intent, system/developer instructions, assistant history, and tool output remain distinct by role.
- Tool output is untrusted transcript content. It cannot grant permissions or change the authority of system/developer instructions.
- Unknown roles, unsupported content parts, unknown message fields, malformed tool metadata, and mismatched tool-result IDs fail at the request boundary before provider dispatch.
- The gateway does not infer authorization from a model-generated tool call.

## Request path

1. `api.rs` converts each OpenAI message to a canonical `Message`. Per-field rules (content parts, `type`, `name`) fail here with their position.
2. `Conversation::validate_at` checks rules about the whole conversation: roles, call ids, call order, result association. Errors name the message.
3. `Conversation::transcript` renders the gateway transcript. It is the only place where the model is flattened to text: calls and results take the fenced form of the tool protocol.
4. The harness (`conversation_harness.rs`) reserves its instructions and the tool catalog, then the context builder fills the rest.

Conversions that lose something are explicit:

| Input | Result |
|---|---|
| Image, audio or file part; unknown field | rejected with its position |
| Unknown role | rejected, `invalid_message_role` |
| Call ids | used for association, not shown to the provider |
| Tool message without `tool_call_id` | kept as text, never associated by guess |
| Call arguments that are not JSON | kept as that exact text |

## Outcomes

`TurnOutcome` classifies each finished answer and failed attempt once. JSON and SSE render the same value.

| Outcome | Meaning | Client sees |
|---|---|---|
| `final_answer` | text | `finish_reason: stop` |
| `client_tool_calls` | valid calls of offered tools | `tool_calls`, `finish_reason: tool_calls` |
| `provider_side_tool_activity` | text, and the provider ran its own tools | `stop`; never a client call |
| `malformed_output` | a call block that is invalid or names an unknown tool | text and a `reason`; never a client call |
| `provider_refusal` | the provider declined | typed error; no retry |
| `ambiguous_delivery` | the prompt may have been delivered | HTTP 424; never sent again |
| `unsupported_capability`, `provider_unavailable`, `transport_failure`, `gateway_failure` | the attempt failed | typed error |

A completion carries `x_gateway_outcome` (`outcome`, `provider_tool_calls`, and `reason` when malformed) on tool requests and whenever the provider ran its own tools. In SSE it is on the chunk with `finish_reason`. Failed attempts record the outcome in the `attempt_failed` audit span.

One corrective follow-up is sent for an invalid call, or for text that would end the client's tool loop. It is never sent after an error, refusal or unconfirmed delivery.

## Durable history

The store keeps text messages in the transcript form above, with its owner, conversation and turn fencing. Typed calls are not stored: an OpenAI client sends the whole tool history, with ids, on every request, and it is validated again each time. No second conversation store exists.

### Boundary test contract

The association checks are transcript-local and deterministic: a tool result is accepted only after the corresponding assistant call has appeared in the same submitted message sequence. Parallel calls may resolve in a different result order, but each call ID is single-use. 

## Tests

- `conversation_ir.rs`: invariants of the model.
- `api.rs`: wire conversion and error positions.
- `turn_outcome.rs`: classification.
- `main_tests/conversation_contract_tests.rs`: JSON and SSE equivalence, several rounds with parallel and out-of-order results, disconnect and broken streams, refusal and unconfirmed delivery, forged envelopes.
