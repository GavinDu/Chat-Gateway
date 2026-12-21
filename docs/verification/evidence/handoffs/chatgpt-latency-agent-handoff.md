# ChatGPT latency implementation handoff

- Source checkout: 6317e49bad9fc48ca107ba53bafd7b9b4062fb4e.
- Installed gateway image revision: 9813e9006820b2cb89081d88575b26791d5be7a7.
- Client: OpenCode v2.4.0, standalone archived session, model chat-gateway/metaai.
- The gateway returned HTTP 502, all configured providers failed. OpenCode began automatic retries and the orchestrator terminated the dedicated process. Retry notifications do not establish upstream dispatch counts.
- Installed gateway health then reported Meta AI degraded and unroutable. The implementation worktree contained no changes. No ChatGPT request was sent during this handoff.

Implementation target: verify fresh JSON semantic completion within 60 seconds and fresh SSE first content within 60 seconds, reporting SSE completion separately. Use content-free phase timings and local fixtures to isolate and reproduce gateway-controlled delay. Preserve provider timeout and existing provider behavior. Repeat authorized live acceptance against an attested candidate before making a release decision.
