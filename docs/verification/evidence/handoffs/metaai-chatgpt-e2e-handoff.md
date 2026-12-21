# Meta AI handoff for ChatGPT E2E

Source: 6317e49bad9fc48ca107ba53bafd7b9b4062fb4e. OpenCode v2.4.0 used chat-gateway/metaai.

The build session emitted one text event and two step-start events. The retry stream then recorded an HTTP 200 provider stream failure with "partial response was not committed", followed by three HTTP 502 provider errors. The orchestrator stopped the process. OpenCode retry events do not establish upstream dispatch counts. No tool events or worktree changes were observed before shutdown. No live ChatGPT request was sent.

Acceptance remains pending for fresh ChatGPT JSON completion and SSE first content within 60 seconds, SSE terminal semantics, continuity, cancellation recovery, and actual OpenCode use. Capture bounded, correlated telemetry at provider dispatch, first content, completion, and persistence before attributing either provider's failure.
