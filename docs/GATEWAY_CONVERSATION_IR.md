# Gateway conversation IR: wire and transcript invariants

Status: incremental contract for #1992. This note records the semantics currently enforced at the OpenAI-compatible boundary; it is not a claim that the complete provider-neutral IR or durable tool-call event model has shipped.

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

## Conversion and lifecycle

The current browser-provider bridge renders accepted tool calls/results into the existing fenced text protocol. The OpenAI JSON and SSE response renderers share the same parsed tool-call outcome. The gateway persists the existing canonical transcript representation and the client executes the returned calls.

The durable store currently uses text messages rather than first-class typed tool-call/result rows. A future storage migration must be additive and must preserve owner isolation, conversation/turn fencing, call IDs, parallel-call order, and exactly-once completed-turn publication. It must not create a competing conversation store.

## Explicit gaps tracked by #1992 and dependent issues

1. Introduce a first-class typed IR used by request validation, orchestration, provider translation, and response rendering rather than relying on transcript text as the only shared representation.
2. Preserve call IDs and parallel-call grouping through the normalized IR and durable lifecycle, not only validate result association at ingress.
3. Define explicit conversion-loss reporting for modality references and unsupported OpenAI fields.
4. Connect JSON and SSE to one canonical semantic outcome model and test cancellation/recovery against the existing persistence transaction boundary.


### Boundary test contract

The association checks are transcript-local and deterministic: a tool result is accepted only after the corresponding assistant call has appeared in the same submitted message sequence. Parallel calls may resolve in a different result order, but each call ID is single-use. These checks do not by themselves prove durable pending-call state across separate HTTP requests; that belongs to the canonical turn/lifecycle implementation and its conversation/owner fencing tests.

## Regression coverage added in this slice

Unit tests cover out-of-order results for parallel calls, unknown call IDs, duplicate call IDs, duplicate results, conflicting result names, and invalid call-ID boundaries. Existing JSON/SSE and tool-call tests remain the regression baseline.

## Typed IR module (version 1)

The additive Rust model is exposed as `conversation_ir` so orchestration and adapter modules can consume the same contract without duplicating types. It currently models explicit roles, ordered assistant tool calls, tool-result references, text and opaque modality references, and indexed turn boundaries. `Conversation::validate` rejects unsupported versions, invalid boundaries, invalid or duplicate call IDs, invalid tool names, non-contiguous per-message call ordinals (which must start at zero), orphan or duplicate results, and result-name mismatches. It also rejects tool calls on non-assistant messages and result references on non-tool messages. Serde models deny unknown fields so provider/browser-specific fields cannot silently enter the canonical shape. `Conversation::from_legacy` is an explicit text-only conversion from the existing `ChatMessage` store and rejects unknown roles; it does not fabricate tool metadata or modality references.

The module is intentionally additive in this slice: API JSON and SSE integration, durable event storage, authority provenance for quoted/untrusted segments, and explicit lossy-conversion diagnostics remain follow-up acceptance work. The module's public visibility is deliberate because it is the shared cross-module contract, not an internal test-only helper.
