# Chat-Gateway live provider checkpoint — 2026-12-05

## Result

One ChatGPT fresh JSON request was admitted by the isolated candidate. The MCP sandbox command ended at its 60-second execution limit, before the configured ChatGPT response timeout of 150 seconds. The request may or may not have reached the upstream provider. It was counted as one consumed, ambiguous attempt, and was not retried. No Meta AI request was sent.

The isolated database was inspected after the request settled: zero messages, provider-thread mappings, conversation identities, or active admissions. This confirms no durable turn or lingering admission at inspection time; it does not prove whether an upstream request was dispatched.

## Build and isolation

- Candidate commit: `ef5d49b94e90f45697bd05f9dd373e448fdd5c86` (PR #1786, draft).
- Image: `chat-gateway-rs:e2e-ef5d49b94e90`, image ID `sha256:5147f8c0e6ea5d91bb4af704fbcfb6eb811a85c40c78a3e65b1fe15559fb8db0`, linux/arm64; OCI revision label matched the commit.
- Candidate health and models endpoints returned HTTP 200 from the MCP sandbox; model enumeration included both selected aliases.
- Encrypted session and vault-key copies were in disposable volumes. Those volumes, plus test config and data volumes and the candidate container, were removed. Candidate image retained. Installed gateway and production volumes were untouched.

## Failure localization

Last confirmed stage: gateway admission, with provider-context, slot, and pacing phases present in metrics. No provider request outcome/timeout counter appeared. The first confirmed stop was the MCP command wrapper's 60-second cutoff. Upstream dispatch, response headers/body, native-to-JavaScript delivery, DOM extraction, and client delivery remain unobserved. Classification: `UNKNOWN_FIRST_CONTENT_FAILURE`; root cause is not confirmed.

The MCP command limit prevented observing the approved 150-second provider timeout. The next instrumentation/harness step is a detached client process with bounded status polling, while preserving the same one-attempt/no-retry rule and confirming dispatch state before any subsequent provider request.

## Request budget

- ChatGPT: 1/8 attempted, 1 ambiguous, 0 successful. Seven remain by numerical cap, but no further ChatGPT request is allowed in this run after ambiguous dispatch.
- Meta AI: 0/8 attempted. It was not started because the ChatGPT baseline remained ambiguous and the stop condition was applied conservatively.
- Live OpenCode acceptance: not run.
- Release: BLOCKED. No live JSON/SSE success or persistent-session acceptance.

## Cleanup

Candidate shutdown returned exit code 0 with no OOM. Disposable candidate container and all four test-owned volumes (config, data, copied sessions, copied vault key) were removed. The installed gateway was not restarted or modified.
