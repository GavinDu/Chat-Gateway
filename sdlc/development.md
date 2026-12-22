# Development Loop

Rules that survived the stabilization arc. Violating any of them cost a
revert or a wasted CI cycle.

## 1. One scoped change per branch, each independently landable

The arc shipped as five PRs, not one: selectors (#1787), pool wait (#1788),
`auto` routing (#1789), stall cutoff (#1790), race margin (#1791). When the
stall cutoff raced the worker fallback, the fix was a clean follow-up
instead of surgery inside a mega-branch. Scope rule: **if the revert plan
mentions more than one behavior, split the branch.**

## 2. Minimal diffs; re-indentation is not a change

Wrapping the chat routing loop in a pool loop re-indented ~400 lines. Review
with `git diff -w`: the real change was +69/−8. Keep logic diffs small and
let `cargo fmt` own whitespace. If `git diff --stat -w` surprises you, stop
and re-check before pushing.

## 3. Reuse a config knob before adding one

- Stall detection reused `completion_idle_ms` instead of a new timeout.
- The pool needed genuinely new semantics (hold time after total failure),
  so it got `server.availability_wait_seconds` (default 30, range 0–600,
  `0` = legacy fast-fail). New knobs require: default, validation range,
  example-config comment, and a test for each bound.

## 4. Additive fallbacks keep old behavior reachable

Response selector expansions kept the original selectors first so fallback
order is preserved; `auto` in model selection no-ops while pinned unknown
models still fail closed. Prefer changes where the old path remains the
first thing tried.

## 5. Never commit to `main`; tree must be clean at build time

The Docker build stamps `source_sha` only from a clean tree — an dirty tree
builds as `unknown` and silently voids E2E attribution. Commit, push the
feature branch, open the PR. The `/health` build SHA is the ground truth
that the running image contains your fix; check it before concluding
anything live (an old installed image will happily "reproduce" a bug you
already fixed).

## 6. Record decisions and reversals on the PR

Two reversals happened mid-arc and both were load-bearing information:

- The same-origin session-readiness loosening was reverted because three
  extension security tests encode the exact-URL binding as a deliberate
  contract. Failing security tests means reconsider the change, not the
  test.
- The first stall cutoff (idle == `completion_idle_ms`) was replaced with
  idle + 30s margin after live probes showed it racing the worker's own
  stable-text fallback and killing healthy ~22s responses at ttft+15s.

A revert is a finding, not a failure. Write it down with the evidence.

## 7. Clean up merged branches

Delete local and remote feature branches once their PR is merged; E2E evidence
lives on in `chat-gateway-rs:e2e-<sha>` image tags and PR comments, not in
stale branches. `gh pr merge --delete-branch` also removes a local worktree
that has the merged branch checked out; switch such a worktree to another
branch first.
