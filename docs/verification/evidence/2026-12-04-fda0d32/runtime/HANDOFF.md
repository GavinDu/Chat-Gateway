# Runtime and fixture handoff

## Verified evidence

| Runtime | Evidence |
|---|---|
| Merged release `fda0d32f` | ARM64 packaged Docker smoke, all three merged-main CI jobs, 1,220 primary Rust tests, and eight HTTP checks from actual MCP. See [the release attestation](release-attestation.json). |
| Local browser/SSH | A clean credential-free companion run passed 10 HTTP, 25 direct Chromium, and 26 SSH-backed groups. Earlier direct and SSH runs timed out at the post-crash repaint assertion. |
| Live browser runtime | Two Meta AI requests and one ChatGPT request used the same attested release image. The disposable candidate was removed, exited zero, and the installed gateway stayed on `9813e900`. |
| Native receipt diagnostic PR | [#1778](https://github.com/GavinDu/Chat-Gateway/pull/1778) remains open. [Exact-head CI](https://github.com/GavinDu/Chat-Gateway/actions/runs/47330992941) passed all three jobs. Six focused Rust tests passed locally and a Linux ARM64 native development binary built. The PR head has no completed MCP HTTP acceptance record. |

## Fixture work for the implementation session

- For [#1777](https://github.com/GavinDu/Chat-Gateway/issues/1777), start with the existing `browser-login/smoke.mjs` worker-crash recovery scenario. It observed a recovery frame and the expected browser status before the raster assertion intermittently timed out. The failure has no confirmed cause.
- Add bounded, synthetic-only correlation for the active worker and page, the first post-navigation screencast frame, the forwarded frame, image decode, and the canvas paint predicate. Record timing and pixel predicates without retaining screenshots or frame bytes.
- Add a deterministic regression at the first demonstrated failing boundary. Repeat the original direct and SSH recovery checks and verify profile cleanup. Keep the original raster assertion and timeout. Run Chromium sandboxed as a non-root user in the disposable companion. Preserve the shared MCP configuration.
- Verify #1778 against its exact head in a clean, isolated local MCP run. Record the source, binary or image identity and the HTTP result separately from the official CI. Continue to distinguish native dev build evidence from packaged Docker evidence.

## Branch map

| Evidence branch | Handoff |
|---|---|
| `evidence/20261204-fda0d32-chatgpt` | Dispatch, stream receipts, WebSocket correlation, extraction, and persistence fixtures |
| `evidence/20261204-fda0d32-metaai` | Canonical history, streaming, auth scope, and cancellation fixtures |
| `evidence/20261204-fda0d32-opencode-host` | Actual host client fixture and persistent-session regression design |
| `evidence/20261204-fda0d32-runtime` | Docker and MCP runtime identity, Chromium/SSH, and CI |

Implementation and fixture execution belong in a separate session and feature branch. Use the evidence branches for reports and reproductions. A future authenticated run needs a new owner-approved budget. Deployment remains blocked by live acceptance.
