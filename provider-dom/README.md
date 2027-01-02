# Provider DOM selectors

Provider pages change their markup often. Every CSS selector the gateway uses
to drive a provider page lives here, one YAML file per provider, instead of
being spread through Rust and page scripts.

```yaml
selectors:          # fallback lists, tried in order
  picker: []        # model picker; may be empty; `text:<tag>=<text>` allowed here only
  input: []         # the prompt composer
  send: []          # the send control (Enter is the fallback)
  response: []      # assistant reply roots
  new_chat: []      # optional in-page New chat controls; empty skips the warm reset
model_keywords: 'a|b'   # JS regex alternation filtering discovered model labels
model_pairs:            # model menu trigger -> option selectors
  - trigger: '...'
    options: '...'
extras:             # provider-specific selectors used by adapter code/page scripts
  name: '...'       # becomes dom::NAME in src/providers/<provider>.rs
```

## Changing a selector

1. Edit the provider's YAML file.
2. `cargo build`: `build.rs` validates every file and regenerates the
   constants. Unknown keys, empty required roles, control characters,
   `:has-text()` and `text:` outside `picker` fail the build with the file
   and role named.
3. `cargo test`: the provider fixture tests exercise the selectors.
4. Ship as usual (PR, CI, sandbox E2E, `scripts/docker-run.sh build`).

To try a role change on a running install without a rebuild, override it in
`config.yaml` under the provider's `selectors:` (see `config.example.yaml`);
that replaces the whole list for that role. Move it into this directory once
it is verified.

Provider origins (which site a selector may act on) stay in Rust on purpose:
they are a security boundary, not markup. Generic page heuristics shared by
all providers (visibility, Stop and reply-action labels) also stay in code.
