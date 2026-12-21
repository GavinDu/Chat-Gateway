# Run record: <date>-<provider>-<scenario>

- Status: not_run
- Provider / model:
- Build SHA:
- Runtime enabled / session state / routable:
- Capture timestamp (UTC):
- Synthetic or user-authorized source:
- Gateway request ID (8-char prefix only):
- Transport: JSON / SSE
- Prompt/message count and input bytes:
- Response status / elapsed:
- Provider attempts / retry / failover:
- Queue wait / TTFT / provider work / completion tail / total:
- SSE event counts / terminal event:
- Output bytes / content-part counts:
- Source evidence reference (private-store ID only; never raw path or URL):
- Gateway output evidence reference:
- Attachments/images: type, count, media type, byte length, safe hash only
- Result: passed / failed / blocked / deferred

## Timeline

| UTC time | Stage | Provider | Duration ms | Outcome | Request ID prefix |
|---|---|---|---:|---|---|

## Ordered content-part comparison

| Index | Source part type | Gateway part type | Source bytes | Gateway bytes | Finding |
|---:|---|---|---:|---:|---|

## Reconstruction findings

- Missing:
- Truncated:
- Duplicated:
- Reordered:
- Formatting lost:
- Attachment/image handling:
- Terminal/completion correctness:
- Confidence and limitations:

## Artifacts

- health-before.json:
- health-after.json:
- metrics.txt:
- requests.log:
- manifest.json:
- comparisons/reconstruction.md:

## Sanitization review

- [ ] No prompt or response text from user traffic.
- [ ] No cookies, tokens, authorization headers, API keys or pairing codes.
- [ ] No account identifiers, full request IDs, conversation/thread IDs or sensitive URLs.
- [ ] No raw attachment/image bytes or private page markup.
