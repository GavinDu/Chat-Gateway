# OpenCode fixture handoff

## Start here

The actual installed host CLI, OpenCode v2.1.1, completed three ACP turns against the included credential-free loopback stub in one process. The stub observed system/developer instructions and prior synthetic context on follow-up and recall. All three turns returned the expected content and ended normally. The run consumed zero provider completions. See [fixture and results](README.md) and [the OpenCode issue update](https://github.com/GavinDu/Chat-Gateway/issues/1736#issuecomment-7411029806).

## Fixture work for the implementation session

1. Extend `fixture.py` or adapt its ACP driver for a real localhost Chat-Gateway router with a scripted provider. Keep one client process and one logical client session across all turns. Give the harness an explicit local model configuration and an isolated home, with tools and real providers denied.
2. Make the proxy or stub admit only the expected primary request for the active turn. Record each outbound completion and reject unapproved retries and auxiliary requests. Assert the current user message, the system/developer role, and the recall context independently.
3. Exercise valid multi-delta SSE, a transport close before the stop event, an empty terminal response, and a synthetic provider error. Record whether ACP reports failure, whether any partial result persisted at the gateway, and whether a new distinct task completes without restarting either process.
4. Exercise cancellation after first content as a fixture. Verify forwarding and worker release, then test one distinct recovery task. Treat a too-late cancellation after terminal completion separately.

Persist phase names, bounded counters, error categories, and an opaque process label. Exclude prompts, replies, raw ACP transcripts, session identifiers, auth headers, and private paths. The historical live retry loop was not exercised by the offline fixture.
