# Meta AI fixture handoff

## Start here

Both fresh live completions passed on `fda0d32f1aa921c5db8b53104da0f7adcce0f69e`. JSON was verified against the durable assistant reply and system/user/assistant roles. SSE delivered its single content delta at 5.519 seconds and completed with stop and [DONE] by 21.963 seconds. Both produced one complete canonical turn. The fixture key's initial HTTP 403 on conversation export was expected for a chat-only key. The corrected disposable scope allowed readback after restart without an additional provider request. No Meta AI defect was demonstrated. See [baseline evidence](README.md) and [the release acceptance update](https://github.com/GavinDu/Chat-Gateway/issues/1294#issuecomment-7411028880).

## Fixture work for the implementation session

- Reuse the real-router scripted backend in `src/main_tests/real_chat_router_scripted_backend_tests.rs`. Pin a synthetic provider model and verify JSON envelopes and exact committed content.
- Gate more than one SSE content delta before the terminal stop event. Reject an error or truncated stream even if it emits [DONE]. A short one-delta live reply establishes delivery before terminal completion for that request.
- Exercise a system instruction, one current-user message, and one assistant reply, followed by a distinct canonical replay and an isolated second conversation. Assert roles, history, and ownership at the store boundary. Keep provider-thread continuation separate from canonical replay.
- For cancellation, disconnect after first content and before terminal completion. Verify no durable turn or certified thread mapping, then verify permit, page, and stream release and a distinct successful request.
- Cover authorization separately with a chat-only key returning 403 on conversation export and a disposable scoped key with both chat and admin permissions successfully reading its own conversation. Use the same stored turn throughout that fixture.

Recall, isolation, cancellation, recovery, and persistent OpenCode were skipped in the live run. These fixture results cannot establish real provider memory, live account readiness, or sustained availability.
