# Historical verification evidence

Content-free results from provider and OpenCode verification between
2026-11-26 and 2026-12-05. They were kept on 14 separate branches and are
collected here so the branches can go. **They describe old builds**: use them to
see what was measured, not as the state of any provider today.

| Evidence | Build | What it records | Source branch |
| --- | --- | --- | --- |
| [2026-12-04-fda0d32/runtime](2026-12-04-fda0d32/runtime/) | `fda0d32` | Deployed image, resources, request ledger | `evidence/20261204-fda0d32-runtime` |
| [2026-12-04-fda0d32/chatgpt](2026-12-04-fda0d32/chatgpt/) | `fda0d32` | One ChatGPT attempt, stage by stage | `evidence/20261204-fda0d32-chatgpt` |
| [2026-12-04-fda0d32/metaai](2026-12-04-fda0d32/metaai/) | `fda0d32` | Meta AI attempts and durable JSON result | `evidence/20261204-fda0d32-metaai` |
| [2026-12-04-fda0d32/opencode-host](2026-12-04-fda0d32/opencode-host/) | `fda0d32` | OpenCode against a local fixture | `evidence/20261204-fda0d32-opencode-host` |
| [20261204T223731Z/main](20261204T223731Z/main/) | `6317e49b` | Offline acceptance of main | `evidence/20261204-6317e49b-offline-main` |
| [20261204T223731Z/candidate](20261204T223731Z/candidate/) | `ab73c4b6` | Offline acceptance of a candidate | `evidence/20261204-ab73c4b6-offline-candidate` |
| [20261204T230441Z](20261204T230441Z/) | see each README | OpenCode, worker receipt and runtime follow-ups | `evidence/20261204-followup-{opencode,receipts,runtime}` |
| [2026-12-05-live-provider](2026-12-05-live-provider/) | see summary | Live provider checkpoint | `evidence/20261205-live-provider-checkpoint` |
| [handoffs](handoffs/) | see each file | Three short hand-off notes | `evidence/20261205-opencode-offline-acceptance`, `evidence/metaai-chatgpt-e2e-handoff`, `evidence/chatgpt-latency-metaai-handoff` |
| [2026-11-26 measurements](../runs/2026-11-26-metaai-chatgpt/HANDOFF.md) | `52e35250` | 36 Meta AI and 9 ChatGPT attempts, per-stage timing, the tools used | `docs/chatgpt-metaai-measurement-handoff-20261126` (#1627) |

Each `SHA256SUMS` verifies its directory (`shasum -a 256 -c SHA256SUMS`).

## What became of the follow-ups

The code tested on the two 2026-12-05 branches reached main in #1786. The
follow-ups named in the hand-offs are closed: #1777 (fixed by #1778), #1621,
#1756, #1736 and #1294.

## Differences from the branches

- `telemetry-export.zip` (1,692,037 bytes, 181 files, SHA-256
  `992287cfd7501bcc9af7ed36098fc2ce4c6d5c1219f13f520ba647c6681144b1`) is not in
  Git. The owner's private archive holds it; its CRC check passes and it has no
  prompts, answers or credentials. The CSV and JSON files here are its summary.
- In `run_opencode.py` and `export_metrics.py`, paths of one computer were made
  generic, so those two files no longer match the hashes in `manifest.json`.
