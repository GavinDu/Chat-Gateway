# Case: code-block truncation verdict (2026-12-10)

Deterministic repro of truncation-before-code-block on merged main
(`bc38ad4b`, installed build) plus the control that passes. Synthetic
probes only. Full bodies stored — synthetic only.

## Experiment

- Canary (×3 runs, identical): *"Reply with a short python code block
  that prints the exact token FROBNICATE-123..."* → every run returns
  exactly `Python` (6B) + clean `[DONE]`, no error. Canary absent.
- Control (×1): *"Reply with one plain sentence ... token
  FROBNICATE-123"* → 73B delivered, canary present, clean `[DONE]`.

The failure is specific to code-block content, not the pipeline.

## Forensics (`requests.log`, IDs truncated)

```
generation complete ... stable_ticks=43 ... saw_streaming=false
emitted_bytes=0 flushed_bytes=6 rejected_polls=0
max_code_nodes=2 max_code_text_len=48
lifecycle completed ... outcome=success ... total_ms≈20s
```

Reading, in order:

1. `stable_ticks=43` = the FULL 15s idle grace ran. The 1s explicit
   path did not fire. Nothing was cut short by completion logic.
2. `rejected_polls=0` — the holdback never rejected a snapshot; the
   extracted text was statically `Python` the whole time.
3. `max_code_nodes=2` (nested pre+code) with `max_code_text_len=48`:
   the canary line sat in the DOM (`print("FROBNICATE-123")` is 23
   chars × 2 nested nodes + 2 = 48) while `innerText` extraction saw
   only `Python`. **Present but unrendered: extraction blindness.**
4. `saw_streaming=false` for the whole turn: no Stop indicator was
   ever observed, so the turn could only complete via the idle path.

## What this refutes and confirms

- Refuted: premature explicit completion (43 ticks prove the full
  grace ran), capture-rewrite stall (zero rejections), `<p>`-only
  selector (whole-container `innerText`), 300–500ms idle (15s/1s with
  final-probe equality), action-bar gating as a fix (already exists and
  the affordance was correctly present here).
- Confirmed: markdown SYNTAX (fences, `**`) never reaches responses —
  inherent to reading rendered text, unrelated to this truncation.
- Confirmed: HTML→markdown per-poll serialization would not fix this
  (the text was static; serializing static HTML changes nothing) and
  reintroduces prefix-duplication on rewrites.
- Open: WHY the code textContent is unrendered (display:none tab,
  virtualized-until-scrolled, canvas). Counts cannot see visibility.
  The visibility-scoped `textContent` fix is deliberately NOT applied:
  opacity:0 ghost clones are observationally identical to lazy code,
  and the hidden-code fixture (`hidden_code_is_counted_but_not_...`)
  guards against exactly that leak. Applying it blind risks persisting
  fabricated turns — worse than prose-only turns.

## Files

- `responses/canary-code-block.{sse,txt}` — 6B `Python` + `[DONE]`.
- `responses/control-plain-sentence.sse` — 73B with canary.
- `health.json`, `metrics.txt`, `requests.log` (lifecycle +
  generation-complete forensics), `capture.txt`.

## Next options (needs a decision, not more guessing)

1. Visible-browser DOM inspection of a code turn (shows whether the
   code is display:none, virtualized, or canvas) — needs an environment
   with a visible browser; I cannot do it from here.
2. MetaAI network-stream capture (ground truth incl. markdown source,
   bypasses all rendering questions) — the principled fix, project-sized.
3. Leave as-is: turns complete with prose; code content missing when
   MetaAI doesn't render it as text. Strictly better than the pre-#1809
   hang (61s stall → error → retry loop → pool exhaustion).
