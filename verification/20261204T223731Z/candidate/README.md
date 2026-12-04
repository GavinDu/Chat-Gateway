# Candidate offline evidence

PR #1778's targeted native acceptance passed for Reqwest and wreq. The candidate native executable returned the exact revision in nine MCP HTTP checks. Candidate packaging is attested by CI. The initial shared-target compile failure was reproduced across four invocations before test discovery, then resolved by rebuilding the actual candidate vendored source. Actual OpenCode and the overall browser recovery gate remain outstanding.

The machine-readable results are in [acceptance.json](acceptance.json). The commands and public reproduction context below are shared between the two evidence branches.

## Chat-Gateway offline acceptance, 2026-12-04 UTC

**Overall BLOCKED.** The candidate's native diagnostic acceptance passed. Actual OpenCode was unavailable inside MCP. Main's SSH-backed Chromium reported a post-crash raster repaint timeout before passing an independent execution with the same assertion and timeout. Both observations are retained.

| Scope | Exact source SHA | Evidence |
|---|---|---|
| Merged main | `6317e49bad9fc48ca107ba53bafd7b9b4062fb4e` | Verified clean in actual MCP. All three [exact-head CI jobs](https://github.com/GavinDu/Chat-Gateway/actions/runs/47437886723) passed. |
| Native receipt candidate #1778 | `ab73c4b60e2868b5227367ff73b212c9eb5a773f` | Verified independently in a clean MCP checkout. All three [exact-head CI jobs](https://github.com/GavinDu/Chat-Gateway/actions/runs/47438052906) passed. |
| Main packaged runtime | `sha256:1c6e2d2bee1f9b5d2b12a2b87a0b9ddac74dc12d31a61c713616cbca2a883315` | Linux ARM64. OCI revision and runtime health both matched main. |
| Candidate runtime | Native ARM64 development build | Nine checks issued from actual MCP. Binary digest is in `git-provenance.json`. Candidate Docker CI is green. Candidate packaged runtime was outside this local smoke run. |

The actual MCP client called both isolated runtimes on private loopback. MCP has no OpenCode or Docker binary, restricted Chromium namespace creation, and began at 250 of 256 process slots. Cargo and real loopback fixtures executed in a Linux ARM64 companion with no external networking. Browser runs used a separate nonprivileged Chromium companion with sandboxing enabled. No real provider traffic, paid workflows, deployment, or merges were performed. Published evidence consists of allowlisted summaries. The original private evidence remains in this run.

## Acceptance and counts

| Group | Status | Passed | Failed | Evidence |
|---|---|---:|---:|---|
| A Native HTTP streaming | PASS | 24 | 0 | `streaming-results/main-native.json` |
| B Canonical conversation continuity | PASS | 56 | 0 | `persistence-results/main-router.json` |
| C Ownership and exports | PASS | 3 | 0 | `acceptance-matrix.json` and `http-results/` |
| D WebSocket receipt lifecycle | PASS | 21 | 0 | `websocket-results/main-websocket.json` |
| E OpenCode integration | BLOCKED | 23 scripted/TCP cases | 0 | `opencode-results/offline-recovery.json` |
| F Native receipt binding | PASS | 11 | 0 | `native-receipts/candidate-receipt-tests.json` |
| Runtime and deployment smoke | FAIL | 129 | 1 runtime | `runtime-results/` and `http-results/` |

Full Rust baselines passed 1,255 on main and 1,256 on the candidate. JavaScript and Python each-build case executions total 525. The recorded executions total 3,815 named assertions, with 3,813 passes and two failures. The failures are the initial SSH repaint timeout and one HTTP harness status expectation. There is one blocked actual-client acceptance target. Four candidate compilation invocations initially stopped before discovering any tests and are tracked separately. Focused commands in the matrix can overlap baselines or other groups. The independent image smoke passed as a command group and is separate from named assertion totals.

### Coverage boundaries

- **A.** Real Reqwest and wreq TLS-capable transports used IPv4 loopback fixtures. Gated tests require first content before EOF and zero native body reads before demand. They verify at most one outstanding native read. Split/coalesced fixture checks exercise exact bytes through the pinned JS reader and clone branches, including independent cancellation. Provider frontend event parsing remains outside this offline assertion. Truncation, page drop, reader cancellation and subsequent requests recovered in the existing real fixtures. The coordinator is separately identified as scripted.
- **B and C.** The real router used scripted ChatGPT and Meta AI backends with SQLite and exact synthetic content. The packaged, provider-disabled gateway used preseeded disposable storage for restart, export, administrative and owner-isolation checks. The Rust storage fault fixture confirmed database corruption surfaces as a storage error. Credentials used by MCP HTTP checks were generated test API keys for the local gateway only.
- **D.** The socket receipt lifecycle passed, including `exhausted_receipt_budget_still_supersedes_old_pending_delivery`. Receipts were established at page scope. The candidate fixtures still mark unproven native/browser or WebSocket ownership as `not_joined` where applicable.
- **E.** The real TCP regression exercises repeated failure and recovery without a gateway restart. It respects the advertised circuit cooldown. The router separately checks client drop, a distinct recovery request, error-first classifications, failover, and terminal semantics. Actual client discovery and persistent OpenCode behavior remain blocked. Install or supply a compatible OpenCode executable inside MCP for a scripted integration run in the implementation session.
- **F.** The scope/claim fixture distinguishes `no_attempt_scope`, `callback_unclaimed` and `claimed`. The Reqwest and wreq fixtures assert claimed native receipts through real pre-EOF delivery. Tests reject conflicting tokens and stale document or execution-epoch ownership. Source review checked the category accessor and existing call sites for extra consumption, request dispatch, page token exposure and raw payload logging. The evidence localizes no live first-content failure.

## Failure analysis and reproduction

### SSH Chromium after worker crash, existing issue #1777

Run the packaged main binary with the repository browser smoke in a Linux ARM64 environment with sandboxed Chromium, its runtime libraries, and SSH. From the pinned main checkout use `bash scripts/main-e2e.sh ./fixture-run-gateway` with the executable wrapper pointing to the binary extracted from the exact image. The SSH-only independent command was `node browser-login/smoke.mjs ./fixture-run-gateway --through-ssh`.

| UTC | Command result | Boundary observed |
|---|---|---|
| 22:44:21–22:45:15 | Exit 1 | HTTP 10 passed, direct Chromium 25 passed, SSH 23 passed. The SSH worker failure was reported, Start was re-enabled, a new frame arrived, and navigation recovered. The raster predicate timed out. |
| 22:46:49–22:47:10 | Exit 0 | SSH 26 passed, including post-crash painting, graceful exit and cleanup. |

Confirmed failure boundary is the existing raster assertion in `browser-login/smoke.mjs:430`. Chromium produced at least one recovery frame and the app observed the recovered destination before the assertion. The evidence cannot identify the particular frame presented or locate a defect in CDP, transport, frame decoding, or canvas drawing. Potential code owners are `LoginEngine.activate` in `browser-login/engine.mjs` and `drawFrame` in `src/login_browser.js`.

Add bounded generation and sequence observations at screencast, bridge delivery, decode completion and raster check. Record monotonic offsets and the boolean for matching expected pixels without collecting image contents. Reproduce with a delayed old-generation decode and an identifiable first image on a replacement generation. Require stale-frame rejection, replacement raster, and teardown with the original timeout and assertions. Correct the first boundary shown to violate that contract. Keep direct and SSH verification in the gate.

### Candidate shared Cargo target, test-environment issue

The first candidate suite and three targeted filters stopped at Rust E0432 before discovery. Main and the candidate shared a relative Cargo target and loaded a stale main vendor crate. The compiler referenced main's vendor line 1401. The native candidate build recompiled that crate from its own source and the clean-content candidate rerun referenced its line 1436. Both full and filtered candidate suites then passed. The logs retain all invocations. Set a distinct `CARGO_TARGET_DIR` per checkout for future two-SHA verification while reusing dependency downloads.

### HTTP delete harness and host smoke wrapper

The first harness expected 200 for a successful owner deletion. The actual router deliberately returns 204 in `delete_conversation`. The separate delete probe verified 204 and a subsequent 404 on the disposable store. The host build wrapper also tried to assign zsh's read-only `status` after the supported script reported success. An independent smoke of the exact image used a corrected outer shell variable and recorded exit zero. The initial policy companion mount also failed before a test ran because a read-only bind mount target was missing. The disposable mountpoint was created and all documented checks passed.

## Review and release decisions

The verifier reviewed source-to-running-artifact identity, overlap in counts, the TMP-only two-owner database, the distinction between local streams and provider acceptance, and direct versus SSH raster status. This is the verification agent's review, without a separate external reviewer. The runtime evidence proves startup, pairing and replay rejection, restart, and bounded cleanup checks. No long-running leak assessment was performed.

Main is suitable for continued controlled local release testing. Overall release acceptance remains blocked on reliable browser recovery and actual OpenCode verification. PR #1778 satisfies focused offline native receipt acceptance. This session does not clear the full merge gate. Separately authorized live provider acceptance remains required for ChatGPT and Meta AI. WebSocket attempt-level correlation remains outstanding.

See `acceptance-matrix.json` for environment, commands, timestamps, exits and results. Use `shasum -a 256 -c SHA256SUMS` in the verification directory.
