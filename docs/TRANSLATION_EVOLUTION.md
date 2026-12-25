# Translation wordings and their evolution (#2164)

Before a tool-using request reaches a provider, the gateway puts a short
notice (the harness contract) in front of the tool protocol. The wording
of that notice is a policy the gateway learns, per provider.

## Registry

- Every wording is a file in `src/translation_variants/<id>.txt`, registered
  in `VARIANTS` (`src/translation_policy.rs`) with a unique id
  `harness-v<version>-<name>`. A published text is never edited: its SHA-256
  is in the audit (`harness_contract_sha256`). A new wording gets a new id.
- `ROSTER` lists, per provider, the champion first and then at most two
  challengers; `*` covers every other provider. Retired wordings stay in
  `VARIANTS` so old audit records keep their meaning.
- CI (`registry_tests`) requires every wording to name the gateway, to say
  tool results are never invented ("never claim"), to stay within
  200..2,000 bytes, and to contain none of the `FORBIDDEN` phrases.

## Online comparison

Only requests inside an OpenCode episode (`x-chat-gateway-episode-id`) may
get a challenger; each episode gets one wording per provider by Thompson
sampling. A usable answer counts for the wording; a refusal, unusable or
empty reply, timeout or rejected input counts against it; failures a
wording cannot cause (sign-in, bot check, block, transport) are not
counted. Each counted result is a `translation_outcome` audit span, and
the gateway reloads the last 30 days of them at startup, each weighted
0.5 per week of age. `/health` shows the counts per provider.

## Offline evolution

`scripts/translation_evolve.py`, run with a report from
`scripts/translation_rewards.py --out`:

- `decide`: for each challenger, P(better than the champion) from the
  `/health` counts. `promote` needs at least 30 counted results on both
  sides, P >= 0.95, and no drop of more than 0.1 in the offline mean step
  reward (otherwise `hold`); `retire` needs 30 results and P <= 0.05.
- `reflect --provider P [--send]`: builds a reflection prompt from the
  current wordings and aggregate outcome counts only (never prompts,
  replies or other content) and, with `--send`, asks a model through the
  gateway for one new challenger. The proposal is linted with the same
  rules as CI.
- `lint FILE`: checks a wording.

A proposal or a roster change reaches traffic only as a reviewed pull
request (new file, one `VARIANTS` row, one `ROSTER` edit) that passes the
normal gates. A challenger is judged only on traffic after it was written,
which is the held-out set.

## Hard rules

Wordings may change layout, order and explanation only. Every sentence
must be true about the setup. None may ask a provider to set aside its own
judgement, claim permission, or use role-play or fiction; none may be
written or chosen to get past a refusal (#1873).
