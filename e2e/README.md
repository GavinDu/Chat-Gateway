# E2E Evidence

Field records for provider investigations. Each case is a directory with
sanitized observations plus the exact capture method, so a later session
can re-derive the conclusion without re-running the workload. See
[INDEX.md](INDEX.md) for the case inventory and historical findings.

## Sanitization policy (binding)

- **User traffic**: metadata only — UTC timestamps, request IDs (truncated),
  model/provider names, timings (queue/TTFT/work/total), content
  **byte counts and event counts only**, terminal/observed states,
  error kinds/messages/codes. **Never** prompt text, response text,
  cookies, tokens, authorization headers, account identifiers, URLs with
  thread IDs, or full request IDs.
- **Synthetic probes** (authored for the investigation): full request and
  response bodies MAY be stored because they contain no user or account
  data. Mark every such artifact as synthetic in its case notes. Keep
  request fixture, response headers/body, timing and conversation turn
  order together.
- **Metrics and /health snapshots** are safe only after checking that
  labels and fields remain bounded and content-free. The collector keeps
  the complete `gateway_*` metric families; review new metric labels
  before broadening this allowlist.
- Never store HAR files, browser profiles, session snapshots, cookies,
  tokens, API keys, vault material, or raw provider/network debug dumps.

## Layout

```
e2e/
  README.md                 # this policy and collection guide
  INDEX.md                  # inventory and cross-case navigation
  collect.sh                # health + all gateway metrics + correlated logs
  cases/<date>-<slug>/
    capture.txt             # origin, capture window, and collection timestamp
    health.json             # redacted build + provider state snapshot
    metrics.txt             # complete gateway_* Prometheus snapshot
    requests.log            # sanitized, request-correlated lifecycle/attempt lines
    observations.md         # per-attempt timeline, analysis, cross-refs
    responses/              # synthetic probes only: request/response/headers/SSE/timing
    conversations/          # synthetic multi-turn transcripts only, ordered by turn
```

A case may omit files that were not captured. Record the gap in
`observations.md`; do not fabricate or backfill evidence from assumptions.

## Capturing a case

```sh
bash e2e/collect.sh <case-dir> [minutes-back]
```

The collector writes only redacted health state, bounded Prometheus metrics,
and selected request-correlated lifecycle lines. It does not capture request
or response bodies. For a **synthetic-only** probe, save the exact authored
request fixture and the corresponding response headers/body/timing beside
the case. For a synthetic multi-turn scenario, preserve each turn in order
under `conversations/`. Never capture real user conversation content.

Then write `observations.md` from the immutable capture: per-attempt timeline,
failure signature, provider/model, build SHA, scenario, evidence class and
links to issues/PRs. Preserve each retry as a distinct attempt. Commit the
case directory on a feature branch through the normal PR workflow; docs/data
changes still require CI and local MCP sandbox E2E.

## Reconstruction rules

- Use UTC timestamps with millisecond precision and monotonic durations for
  elapsed time.
- Correlate with truncated gateway request-ID prefixes; do not use
  conversation IDs as metric labels.
- Keep raw capture files immutable. Put derived summaries and conclusions
  in `observations.md` or a separate derived report.
- Distinguish `fixture`, `live`, and `code_review` evidence. Historical
  runs prove only the commit/image/account/session and time window recorded.
- Never infer current provider readiness from a historical capture or from
  `config.example.yaml`.

## Index

See [INDEX.md](INDEX.md) for all existing cases and their artifact coverage.
