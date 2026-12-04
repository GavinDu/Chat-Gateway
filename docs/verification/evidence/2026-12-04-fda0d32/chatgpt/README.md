# ChatGPT fresh JSON failure

Recorded December 4, 2026. The exact release is `fda0d32f1aa921c5db8b53104da0f7adcce0f69e`. The scenario used the approved `chatgpt` alias with a provider-scoped test key. One live ChatGPT request was sent. The stop rule prevented a replay and dependent scenarios.

The browser's submission returned at roughly **9.0 s** after worker admission. The browser then reached **348 polls** without seeing an assistant selector match, populated assistant content, or first content. The MCP client received no completion headers within its **150 s** limit. The worker observed consumer cancellation, ran its cancel hook and returned. The new conversation had zero canonical messages.

A page-level callback reported a conversation-submit category. A separate **unjoined** wreq SSE resource reported HTTP 200, **4,096 first native bytes**, a nonempty JS branch observation, then **18,998 bytes across seven reads** and a delivered abort signal without clean EOF. The resource was dropped. Neither observation is positively correlated to the specific attempt. The attempt's registered token was bound and its execution epoch current. Native transport, JavaScript branch and WebSocket delivery remain unjoined in the attempt report.

The observed defect is first-content failure after submission. Possible downstream explanations include frontend parsing or rendering failure, or capture of a separate native stream. The trace does not prove a provider-side failure, a broken reader, or a selector defect. The next diagnostic should differentiate unavailable task scope at native fetch capture from a captured token that the original callback never claimed. A deterministic transport fixture should exercise both states and preserve the current page and document fences.

## Reproduction

1. Use the exact ARM64 image in environment.json and a disposable local candidate with two unique provider aliases, independent provider-scoped API test keys, and the diagnostics opt-in.
2. From the actual MCP sandbox, verify the candidate build and require a new owner-approved session and request plan. Run one fresh JSON completion pinned to `chatgpt`, with a new logical conversation ID and a single synthetic user request for a randomized exact plain-text marker.
3. Compare the returned provider, completion status and exact marker. Inspect canonical roles only if permitted. Stop on failed or ambiguous dispatch and preserve attempt and page-scoped logs separately.
4. Use request and attempt identifiers in worker-timeline.jsonl to follow the content-free stage metadata. The page and transport file intentionally preserves the unjoined scope.
