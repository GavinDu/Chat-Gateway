# Offline OpenCode acceptance evidence

Run date: 2026-12-05 UTC  
Purpose: transfer offline acceptance evidence for PR #1786 to the implementation session.  
Tested source: `ef5d49b94e90f45697bd05f9dd373e448fdd5c86`  
Merged-main baseline: `6317e49bad9fc48ca107ba53bafd7b9b4062fb4e`  
PR: https://github.com/GavinDu/Chat-Gateway/pull/1786

## Results

| Check | Result | Evidence |
|---|---:|---|
| Feature-head clean, isolated scripted-router test selection | PASS | 57 passed, 0 failed, 1175 filtered, 72.72 s |
| Canonical conversation and existing router regression coverage | PASS | Same 57-test run |
| Actual OpenCode v2.4.0 Linux ARM64 CLI, configured with candidate integration against scripted backends | PASS | 9 recorded checks |
| OpenCode backend dispatch isolation | PASS | 10 expected scripted dispatches |
| Actual client cancellation, no partial durable turn, immediate recovery | PASS | Both provider paths |
| Same-session provider switch and client-process continuity | PASS | PASS in actual client run |
| Packaged candidate HTTP acceptance from MCP sandbox | PASS | 12 checks |
| Candidate image identity | PASS | ARM64 image `sha256:b9226a12eb8d1b6f051791d687e053cfc94992650c0c7b4b0725507b489e82a7`; revision matches feature SHA |
| Full packaged runtime smoke | BLOCKED | Docker Linux VM filesystem was full (97.9G total, 95.7G used, 0 available); disposable data-store initialization returned SQLite “database or disk is full” |
| Authenticated ChatGPT or Meta AI requests | NOT RUN | 0 requests; scripted backends only |
| Production installation or deployment | NOT RUN | Installed gateway preserved |

## OpenCode scenario details

The official OpenCode v2.4.0 ARM64 client binary was run in the MCP sandbox with the candidate provider-scoped integration. The gateway request path used the actual production router with deterministic scripted ChatGPT and Meta AI backends.

Passing checks: native client attestation; legacy JSON compatibility; ChatGPT SSE and same-session recall; cancellation; ChatGPT recovery; Meta AI SSE, recall and isolation; Meta AI cancellation; Meta AI recovery; provider switching and unchanged OpenCode process.

The cancellation checks observed the client receive a first delta, then cancel and recover through a distinct request. The cancelled attempt did not create durable user/assistant rows. Successful recovery stored exactly one complete turn. Provider switching retained the logical OpenCode session identity while preserving provider separation.

These results establish offline client and router behavior. They do not establish authenticated upstream provider acceptance.

## Runtime-smoke limitation

The isolated candidate image was built for ARM64 from the exact feature head and answered the MCP-sandbox HTTP acceptance probes. A subsequent full runtime smoke could not initialize its disposable SQLite store because the Docker VM had no free blocks. A bounded cache-prune attempt was rejected by BuildKit filter parsing before it removed anything. No production data was involved, and the installed gateway remained running with the same image and start identity recorded before the test.

The sandbox shell tool did not expose a Docker CLI. Docker image operations ran on the configured Docker host; the package HTTP acceptance requests were issued from the MCP sandbox.

## Handoff

Use this evidence with PR #1786. The implementation session should retain the offline regression results, address the separate Docker-VM capacity blocker, rerun the full supported runtime smoke, and decide whether authenticated provider acceptance is required under the repository verification standard. No changes were made to the source checkout in the implementation session.