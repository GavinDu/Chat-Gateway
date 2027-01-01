# Hermes' half of the self-improvement loop

Hermes Agent reads the gateway's records and improves how it works from them
(#2331). One loop, `scripts/evolve.py`, measures every chat request. What it
finds goes one of two ways:

```text
                     ┌─ the gateway's problem ─ issue ─ pull request ─ gates ─ upgrade.py run
requests ─ rows ─ evolve.py
                     └─ Hermes' way of working ─ one sentence of guidance ─ trial ─ kept or removed
```

## What Hermes can see

Everything the audit holds, for all clients: prompts, answers, tool results,
provider attempts, raw captures, findings, all metrics and the scorecard.
Reading only; secrets are masked ([what is masked and what can be
missed](REQUEST_AUDIT.md#masked-secrets)). Hermes reads it in its terminal with
`gateway_records.py`, which starts from summaries and limits every answer, so a
record does not push the conversation out of the prompt. The skill
`chat-gateway-records` tells Hermes when and how.

What Hermes reads becomes part of its prompt and goes to the provider that
answers it. This includes what other clients sent to a different provider.

## What Hermes can change

One short sentence of guidance at a time, added to its turns by its own
[`pre_llm_call` hook](https://hermes-agent.nousresearch.com/docs/user-guide/features/hooks).
Guidance cannot mention permissions, settings, secrets, sending or publishing,
instructions, or a provider's refusals and limits; the check runs again each
time guidance is used. Nothing here changes Hermes' tools, permissions,
settings or code, and gateway changes still need a pull request.

Built-in guidance (`BUILTIN` in `scripts/hermes_evolve.py`):

| Guidance | Proposed when | Must improve |
|---|---|---|
| `one-complete-call` | 10 % of tool turns had an unusable call or needed a second request | turns with a valid first answer |
| `read-in-parts` | half of the turns sent 32 KB or more | prompt size |
| `one-step-at-a-time` | 20 % of the turns waited 10 s or more | waiting time |

Hermes or a model may write other guidance (`propose`, `ask-model`). That
always waits for you.

## How a change is judged

1. Proposals come from numbers in the content-free rows, never from record
   text, so a prompt or web page stored in the audit cannot propose anything.
2. Each new session gets the guidance or not, by chance. Both halves run at the
   same time: provider speed changes by the hour, and a comparison with last
   week would measure the provider.
3. The decision is made once, when 20 finished sessions per half are there:
   - **kept**: the target improved by at least 10 % (3 points for valid first
     answers), chance explains that in at most 5 of 100 cases, and nothing else
     got worse;
   - **removed**: something got worse. Clear harm ends the trial from 8
     sessions per half on;
   - **not kept**: no improvement beyond chance, or too few sessions in 21 days.
4. At most three sentences are kept. `undo` removes one from the next turn on.

Turns that a provider refused, blocked or capped count neither way, so the loop
cannot learn to get past a provider's decision. The loop's own model request is
labelled `self_improvement`, limited to one a day, and never measured.
Provider diagnose chats (`provider_diagnose`) are also left out. Sessions
in which Hermes studied its records are left out too.

"Better" means what the gateway can measure. It does not know whether the task
was done well.

## Who decides

| Mode | Built-in guidance | Written guidance |
|---|---|---|
| `ask` (default) | waits for your yes | waits for your yes |
| `builtin` | is tried on its own | waits for your yes |

Keeping and removing is automatic in both, because it only follows the numbers.

## Setup

On the machine that runs Hermes and the loop, in an up-to-date checkout of
`main` with that version of the gateway installed:

```sh
python3 scripts/hermes_evolve.py setup
```

copies the hook, the reader and the skill to `~/.hermes` and prints the lines
for `~/.hermes/config.yaml`. It does not change that file. Then:

1. Add the printed lines. `providers.chat-gateway` must have the same address
   and key as `model`; it makes Hermes send its client name and session id.
2. Start `hermes` in a terminal once and approve the two hooks. Hermes pins the
   script, so an edited one does not run until you approve it again.
3. Schedule the messages with the printed `hermes cron create` line. They say
   what waits for you, what was kept and what was removed, without using a
   model.
4. Keep running `scripts/evolve.py --file` on its schedule. It now also runs
   this half. Without `--file` it only shows what would happen.

If the gateway has API keys, give Hermes one with `scopes: [chat, audit]`, use it
in both places of the Hermes configuration, and save it for the reader:

```sh
(umask 077; cat > ~/.hermes/chat-gateway/read.key)   # paste the key, then Ctrl-D
```

Check it: `~/.hermes/chat-gateway/gateway_records.py requests --client hermes`
lists Hermes' requests after one Hermes turn.

Daily use, in `~/.hermes/chat-gateway/`:

```sh
hermes_evolve.py status
hermes_evolve.py approve read-in-parts     # or decline
hermes_evolve.py undo read-in-parts
hermes_evolve.py mode builtin              # or ask
```

To switch everything off, remove the two hooks from the configuration.

## Safeguards and their limits

- **Records are data.** The reader marks them as such and the skill says what
  that means. A model can still be misled by text it reads. That is why skill
  and memory writes wait for your approval in the printed settings, and why
  guidance never comes from record text.
- **Hermes does not approve itself.** A second hook has Hermes ask you before it
  runs `approve`, `decline`, `undo`, `mode` or `setup`, or writes to the loop's
  files. It recognises commands by their text. It is no barrier against a
  program that hides what it does, and Hermes' YOLO mode skips such questions.
- **Nothing private in public.** After a session has read records, `git commit`,
  `git push` and GitHub commands wait for you. `evolve.py` files numbers only.
- **No API keys, no separation.** Without keys any program on the machine can
  read the records. Masking still applies.

## Rehearsal

```sh
python3 scripts/hermes_evolution_rehearsal.py target/debug/chat-gateway-rs
```

runs the loop against a real gateway process with made-up sessions: a helpful
sentence is kept, a harmful one removed, a hostile record changes nothing, and
Hermes' key can read but not change anything. CI runs it on every pull request.
Hermes itself is not part of it.
