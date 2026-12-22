# Verification Loop

Stability is not claimed; it is demonstrated through these gates, in this
order. Every gate below caught at least one real problem in the arc.

## 1. Local unit + scripted tests

- Pure logic gets unit tests with no sleeps (`ProgressDeadline`
  arming/tightening/overflow; cooldown estimates; config defaults/bounds).
- Time-based behavior gets scripted-backend tests that accept the real
  duration: pool wait-then-recover (~15s degraded cooldown, then 200),
  stalled-stream idle cutoff (~30s, far below the 120s cap it replaces).
- Fast-fail paths get immediacy tests (login-gated pool request → instant
  502, no wait).
- Fixture rule: the shared scripted fixtures keep the legacy zero-wait
  contract so 58 existing router tests pin old behavior; new behavior is
  covered by new tests with explicit budgets. Do not rewrite old tests to
  the new contract unless the contract intentionally changed.

## 2. Extension + formatting + lint

`node --test extension/tests/*.test.cjs` (261 tests), `cargo fmt --check`,
`cargo clippy --release --all-targets`. The extension suite encodes
deliberate security contracts — its failures vetoed a change (see
development.md §6). Clippy must be clean apart from pre-existing
third-party (vendored) warnings.

## 3. Required CI on the head commit

`test`, `embedded-native`, `docker-build`, `obscura-vendor-tests`. Two lessons:

- A CI failure can be pre-existing/upstream. The `cargo-deny` advisory
  failure (RUSTSEC against pinned serde_json) reproduced identically on
  `main`; confirm with `git diff origin/main -- Cargo.lock Cargo.toml`
  before assuming your breakage. Fix it in a separate, clearly labeled
  commit (the serde bump rode along but was flagged as independent).
- A check on an earlier commit does not count after the branch changes.
  Every push restarts the gate.

## 4. MCP sandbox E2E on the exact feature commit

Build the candidate from the exact head (`chat-gateway-rs:e2e-<sha>`,
clean tree so the SHA is stamped), then entrypoint check plus
`scripts/docker-runtime-smoke.sh`: `/health` 200 with request IDs,
`/ready` state, pairing-code rotation single-use + replay rejection,
graceful exit 0. Disposable containers/volumes/network, auto-removed by
the smoke trap. Record the workspace, commit, and results on the PR.
Never install a feature-branch build.

## 5. Merge, then merged-main E2E

Merge (repo convention: merge commit, or fast-forward when main has not
moved), fast-forward local `main`, confirm clean tree at the merge
commit, run `docker-main-e2e.sh` with `CHAT_GATEWAY_E2E_COMMIT` set, the
host suite `scripts/main-e2e.sh <binary> --http-only`, and
`scripts/verify_obscura_native_vendor.py <pristine upstream clone>` (it
patches the clone in place; reset it afterwards).
A green feature E2E does not substitute for merged-main E2E — the merge
itself is untested code.

## 6. Build, install, verify live

`docker-run.sh build` + `restart` (volumes and sessions preserved),
confirm `/health` reports the merge SHA, then verify with real providers
in a **quiet window** (see debugging.md §Step 4):

- Pinned probe per provider (isolates each one): expect 200 with exact
  content — MetaAI ~22s, ChatGPT ~54s on current provider behavior.
- `auto` probe: expect 200 served by the rank head, proving pooling
  engages end-to-end.
- Space probes past the 15s degraded cooldown; overlapping probes contend
  for the single browser slot and prove nothing about correctness.
- Record final health for both providers on the PR. Both `ready` /
  routable / success-observed with no errors is the exit criterion.
