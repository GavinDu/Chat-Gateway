# Meta AI fresh provider baseline

Recorded December 4, 2026. Exact candidate `fda0d32f1aa921c5db8b53104da0f7adcce0f69e`, alias `meta-ai`. Both fresh requests reached the intended provider and produced the expected synthetic marker.

- JSON returned HTTP 200 in **25.876 s**. The test key initially lacked the admin scope required for conversation export. A read-only copy of the isolated database verified one exact committed assistant reply and canonical system, user and assistant roles. A disposable configuration correction allowed the same stored turn to be read through the API after restart. The original completion was not resent.
- SSE delivered the content delta at **5.519 s** and terminal stop plus [DONE] by **21.963 s**. The exact marker and committed user/assistant turn were verified through the API. The one short response produced a single content delta. This proves delivery before terminal completion for that response.
- Recall, isolation, explicit cancellation, recovery and live OpenCode were not run after the global stop condition triggered on the independent ChatGPT scenario.

## Reproduction

Use a new approved plan, the pinned release image, disposable sessions and data, and the unique `meta-ai` model alias. From the actual MCP sandbox, request independent JSON and SSE exact-marker turns. Verify provider attribution, expected role sequence, terminal events and canonical persistence. For a scoped test key used to read its own conversation, select both chat and admin scopes on the private candidate.
