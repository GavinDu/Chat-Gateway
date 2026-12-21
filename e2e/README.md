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
- Raw user/provider conversations, page markup, attachments and images
  must remain outside Git in a private, access-controlled store. The
  repository's `/e2e/private/` path is gitignored as a last-line guard;
  it is not a substitute for encryption or access control.

## Reconstruction framework

See [evidence/README.md](evidence/README.md) for the content-part capture
contract, privacy boundary and reconstruction procedure;
[evidence/provider-matrix.md](evidence/provider-matrix.md) for the nine
adapter IDs and current investigation disposition; and
[evidence/templates/run-record.md](evidence/templates/run-record.md) for
the per-run record. [PROVIDER_EVIDENCE.md](PROVIDER_EVIDENCE.md) defines evidence tiers and the
content-free per-attempt event contract. Adapter existence does not prove runtime enablement.
The active investigation scope is ChatGPT and Meta AI; refresh actual
runtime state from `/health` before each capture.

## Layout

```
e2e/
  README.md
  INDEX.md                 # every case, its artifacts and its finding
  collect.sh               # health + all gateway metrics + correlated safe log lines
  PROVIDER_EVIDENCE.md     # evidence tiers, attempt-event contract, coverage limits
  provider-*.schema.json   # content-free attempt/summary schemas
  evidence/                # provider matrix, reconstruction contract, templates, private-capture guide
  private/                 # gitignored; owner-only raw exports
  cases/<date>-<slug>/
    observations.md
    health.json
    metrics.txt
    requests.log
    manifest.json
    comparisons/
      reconstruction.md
```

## Capturing operational metadata

```sh
bash e2e/collect.sh <case-dir> [minutes-back]
```

`collect.sh` intentionally does not capture request/response bodies or
reconstruct conversations. For private, content-bearing evidence use the
request audit (`docs/REQUEST_AUDIT.md`) and
`scripts/collect_e2e_evidence.py`, which writes to the gitignored
`e2e/private/` tree (see `evidence/private-capture.md`). Never write
bodies to shared logs or diagnostics. Commit only sanitized observations and synthetic fixtures
on a `docs/e2e-...` branch through the normal PR workflow.

## Index

[INDEX.md](INDEX.md) lists every case, what it holds and what it showed.
Older run evidence from 2026-11 and early 2026-12 is under
[docs/verification/evidence](../docs/verification/evidence/README.md).
