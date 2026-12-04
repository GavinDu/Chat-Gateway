# ChatGPT fixture handoff

## Start here

The live baseline used merged release `fda0d32f1aa921c5db8b53104da0f7adcce0f69e`. Submission returned, but 348 gateway DOM polls found no current assistant content and the client hit its 150-second deadline. The new conversation had zero canonical messages. A page-local conversation-submit observation and one native wreq SSE resource were visible without a verified join to the attempt. The frontend parser and rendering boundary remain unobserved. See [request and attempt evidence](README.md) and [the live issue checkpoint](https://github.com/GavinDu/Chat-Gateway/issues/1621#issuecomment-7411026108).

[PR #1778](https://github.com/GavinDu/Chat-Gateway/pull/1778) is open at `d7456eaf469c3be9888edd0ae2218f9a4a8ddd16`. Its fixed labels distinguish `no_attempt_scope`, `callback_unclaimed`, and `claimed`. Six local tests passed on this head, including both real Reqwest and wreq gated SSE fixtures. All three [CI jobs](https://github.com/GavinDu/Chat-Gateway/actions/runs/47330992941) passed. Credential-free MCP HTTP acceptance for the PR head is still pending. The fix provides more diagnostic detail for a future live run.

## Fixture work for the implementation session

| Boundary | Source and fixtures | Regression contract |
|---|---|---|
| Fetch capture and callback claim | `vendor/obscura-native/obscura-js/src/ops.rs`, `NativeReceiptDispatch::capture`, `claim_native_receipt_dispatch`, and the gated SSE fixtures in `src/browser/pool/browser_factory.rs` | Exercise native fetch under the attempt scope, in a separately scheduled local task, and with the original callback absent. Assert that the receipt label reflects each case and that only the original page and current document can claim the token. |
| Resource lifecycle | Reqwest and wreq gated SSE, truncated-body, reader-cancel, and page-drop tests in `browser_factory.rs` | See valid first bytes before EOF, make fragmentation and coalescing explicit, reject truncated terminal state, and verify that cancellation releases the resource. Preserve the `Response.body` identity, clone, and consumed-body contracts. |
| WebSocket receipts | `src/browser/chatgpt_websocket.rs`, `src/browser/chatgpt_websocket.js`, and `native_browser_dispatches_each_received_message_once` | For any attempt correlation change, bind identity at packet admission. Test a queued packet from a prior attempt, late acknowledgment, stale page generation, duplicate token, foreign socket, and a diagnostics-disabled Meta AI socket. Missing proof must remain `not_joined`. |
| Assistant extraction and durable response | `src/providers/common.rs`, `src/chat_handler`, and `src/main_tests/real_chat_router_scripted_backend_tests.rs` | Distinguish no DOM content from a selector mismatch and from a forwarding failure. Reject stale and partial output. Verify one canonical turn for complete output and no durable turn or certified thread mapping after pre-terminal cancellation. |

Use a gated loopback SSE fixture and synthetic inputs. Keep the existing document, page, origin, and execution-epoch fences. The original live data does not support a browser-selector change, a provider error classification, or retry changes by itself. Actual ChatGPT rendering and any new live request require their own owner-approved run.

[Native receipt tracking](https://github.com/GavinDu/Chat-Gateway/issues/1756#issuecomment-7411029314) · [WebSocket tracking](https://github.com/GavinDu/Chat-Gateway/issues/1049) · [Conversation correctness](https://github.com/GavinDu/Chat-Gateway/issues/1735)
