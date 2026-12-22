# SDLC Playbooks

Distilled from the MetaAI/ChatGPT stabilization arc (PRs #1787–#1791):
provider selector fixes, the availability-wait pool, `auto` model routing,
stall detection, and the worker-fallback race that was caught live.

These files record **what actually worked**, not generic advice. Each rule
below paid for itself at least once in that arc.

## The three loops

All work runs through three loops, in order, every time:

1. **[Development](development.md)** — one small scoped change per branch,
   minimal diffs, reuse config knobs before adding new ones.
2. **[Debugging](debugging.md)** — classify first (health → timing
   attribution → failing stage), collect metrics/debug info on every
   iteration, never conclude from a single probe.
3. **[Verification](verification.md)** — unit + scripted + extension tests
   locally, required CI, MCP sandbox E2E on the exact commit, merge,
   merged-main E2E, install the merged build, verify live with real
   providers in a quiet window.

## Reference

- **[provider-pooling.md](provider-pooling.md)** — the architecture the loops
  operate on: the browser threads and their operation gates, per-provider permits,
  degraded cooldowns with half-open retry, rank order + affinity, and every
  knob with its range and default. Start here when a provider misbehaves.
- **[case-log.md](case-log.md)** — the session arc as a worked example:
  what broke, what each loop caught (including two reverts), and the final
  verified state. Use it to calibrate new investigations.

## How this fits the repo workflow

These playbooks sit on top of `docs/DEVELOPMENT_WORKFLOW.md`, which remains
normative for gates (feature branch → PR → CI → sandbox E2E → merge →
merged-main E2E → build/install; never push to `main`). What that document
does not cover — how to debug provider failures, how to verify pooling
behavior, what the architecture's hard limits are — lives here.
