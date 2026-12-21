# Case: Meta AI long-generation timeout headroom (2026-12-09)

## Evidence classification

- Capture class: live gateway capture (historical; not current status).
- Build: `2.0.0-obscura-native`, source SHA `8b628e8c068e44ef3393e8f34bc5bc899cf369dd`.
- Build timestamp: `2026-12-09T00:43:22Z`.
- Gateway origin: loopback `http://127.0.0.1:8080`.
- Log window: last 5 minutes at capture time.
- Provider: Meta AI (`metaai/meta-ai`).
- Request fixture and request headers: not captured.
- Request-correlated gateway log: not captured.
- Prompt provenance: not recorded. The saved SSE contains a content-bearing response, but the evidence does not establish whether its prompt was synthetic or user-authored. Do not treat this body as a reusable synthetic fixture until its provenance is verified.

## Observed response

The saved timing record reports:

| Measurement | Value |
| --- | ---: |
| HTTP status | 200 |
| TTFT | 6.241 s |
| Total elapsed | 72.179 s |

The raw SSE has 46 `data:` frames, including 43 content deltas and a terminal error event. The last event is:

```json
{"error":{"message":"provider stream failed on metaai [timeout]; partial response was not committed","type":"provider_error","code":"stream_failed"}}
```

It is followed by `data: [DONE]`. No non-null `finish_reason` is present in the saved stream. Therefore this is **not a successful completion**: HTTP 200 and `[DONE]` coexist with a provider timeout and an uncommitted partial response.

## Health snapshot

At the time of the capture:

- Gateway health reported `status: ok`.
- Meta AI and ChatGPT were both marked `routable: true` and `successful_chat_observed: true`.
- Both were marked `session_state: degraded`, with a generic last-session error.
- The other six providers shown in this health snapshot were non-routable with unknown session state.

A routable health state is not proof that this particular turn completed. The observed Meta AI timeout is direct counter-evidence for this request.

## Process-lifetime metric snapshot

The metrics file is a scrape of cumulative process counters/histograms, not a five-minute delta and not a per-request trace.

| Metric | Provider | Count | Sum | Mean |
| --- | --- | ---: | ---: | ---: |
| Provider queue duration | ChatGPT | 11 | 5,058 ms | 460 ms |
| Provider queue duration | Meta AI | 25 | 23,115 ms | 925 ms |
| Provider TTFT | ChatGPT | 1 | 28,920 ms | 28.920 s |
| Provider TTFT | Meta AI | 25 | 411,332 ms | 16.453 s |
| Provider work duration | ChatGPT | 11 | 249,503 ms | 22.682 s |
| Provider work duration | Meta AI | 25 | 1,504,687 ms | 60.187 s |
| Chat total duration | ChatGPT | 11 | 312,274 ms | 28.388 s |
| Chat total duration | Meta AI | 25 | 1,604,267 ms | 64.171 s |

These aggregates include earlier requests in the process lifetime. They cannot be assigned to this one response without the missing request ID/log correlation.

## Reconstruction limits and follow-up

Artifacts present: `capture.txt`, `health.json`, `metrics.txt`, `responses/long-gen.sse`, and `responses/long-gen.timing`.

Artifacts missing: request fixture, request headers, request-correlated log, explicit synthetic/live prompt provenance, and a turn/conversation manifest. Consequently, the exact prompt, conversation context, provider attempt trail and per-request metric attribution cannot be reconstructed from this case alone.

For future runs, capture the request fixture and full response only when the prompt is explicitly authored synthetic data. Otherwise retain metadata only. Always preserve the terminal error event and distinguish HTTP transport status, SSE terminal status, and assistant completion status.
