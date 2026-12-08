# E2E Evidence

Field records for provider investigations. Each case is a directory with
sanitized observations plus the exact capture method, so a later session
can re-derive the conclusion without re-running the workload.

## Sanitization policy (binding)

- **User traffic**: metadata only — timestamps, request IDs (truncated),
  model/provider names, timings (queue/TTFT/work/total), content
  **byte counts and event counts only**, terminal/observed states,
  error kinds/messages/codes. **Never** prompt text, response text,
  cookies, tokens, URLs with thread IDs, or full request IDs.
- **Synthetic probes** (authored for the investigation, e.g. "Reply with
  only: X"): full request/response bodies MAY be stored, as they contain
  no user or account data. Mark the file header accordingly.
- Metrics and /health snapshots are safe: counts, durations, labels.

## Layout

```
e2e/
  README.md                # this file
  collect.sh               # snapshot helper: health + metrics + correlated log lines
  cases/<date>-<slug>/
    observations.md        # per-attempt table + analysis + cross-refs
    health.json            # /health at capture time (redacted to build + provider states)
    metrics.txt            # filtered /metrics snapshot (provider + gateway series only)
```

## Capturing a case

```sh
bash e2e/collect.sh <case-dir> [minutes-back]
```

Then write `observations.md` from the snapshot: per-attempt timeline
table, the failure signature, and links to issues/PRs. Commit the case
directory on a `docs/e2e-...` branch through the normal PR workflow
(docs/data only still runs CI + sandbox E2E).

## Index

- `cases/2026-12-08-metaai-stall-long-task/` — MetaAI emits a stub then
  goes silent on long review prompts; stall cutoff (not the client link)
  terminates the attempts. See #1648, #1649, PRs #1790/#1791.
