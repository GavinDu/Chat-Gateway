# Release and pairing testing checklist

Use the [provider verification standard](PROVIDER_VERIFICATION_STANDARD.md) and
complete its [run input checklist](PROVIDER_VERIFICATION_INPUTS.md) for provider
flow acceptance. Keep fixture, live and historical evidence separate.

Run local E2E from a clean, merged `main` checkout. Print `pwd` and the main commit
before every test stage. Use disposable containers, keys and volumes; never print
administrator secrets, install tokens or live provider credentials in test logs.

## Merged main

- [ ] Verify the routine GitHub Actions jobs `test`, `embedded-native`, `docker-build` and `obscura-vendor-tests` on the exact commit.
- [ ] Run the helper contract tests: `python3 -B -m unittest discover -s scripts -p test_docker_run.py`.
- [ ] Run `bash scripts/docker-main-e2e.sh` to build and exercise the actual release image. Its runtime smoke calls the real `docker-run.sh pairing-code` command twice against a disposable container and key volume, and checks that the code is eight digits (leading zeros kept), that unauthenticated rotation is rejected, that the second code invalidates the first, that the current code pairs once and that replay is rejected.
- [ ] Confirm health/request IDs, offline readiness, and graceful shutdown (exit 0).
- [ ] Run `bash scripts/main-e2e.sh <absolute binary path> --http-only` against a release build of the same commit.
- [ ] Run `scripts/verify_obscura_native_vendor.py` against a pristine clone of the pinned Obscura revision, then reset the clone.
- [ ] From the local MCP sandbox, print its workspace and run HTTP acceptance against the same release: models, malformed JSON, Host/Origin guards and anonymous browser-control rejection.
- [ ] **When ARM64 release/build compatibility is applicable**, run `Docker ARM64 Low Memory (Manual)` from the Actions tab on the intended branch and record the exact SHA and outcome. It is not part of default PR CI.
- [ ] Remove disposable containers, key volumes and scratch files; preserve saved gateway state.

Parser fixtures alone cannot establish that Docker key-volume access and HTTP
authentication work together; that is why the pairing checks run against the
real helper and image.

## Local extension connection and automatic refresh

The Docker helper runs the tokenless local relay: the extension connects
without a pairing code, approval tab, or installation token
([BROWSER_EXTENSION.md](BROWSER_EXTENSION.md)).

- [ ] Connect with the local relay URL; confirm `GET /relay/v1/mode` reports local, no-pairing mode and the extension shows provider status.
- [ ] Reject session mutations from a non-extension Origin, a stale timestamp, a reused nonce, and a DNS-rebound Host.
- [ ] Close and reopen the popup; confirm it reconnects after browser and gateway restarts.
- [ ] Show provider statuses inside the extension and refresh them while open; unavailable live observations fall back to saved-session and cached availability without claiming a verified login.
- [ ] Connect an already signed-in provider and sync its existing session; with no session, open the official provider site and sync cookie changes after sign-in.
- [ ] Keep permission denial, logout/expired session, disabled provider, and unavailable gateway visible without claiming cookies prove a verified login.
- [ ] Start through the real Docker helper using an owner-only (`0600`) host config; confirm the nonroot gateway reads its private config volume and the host file remains `0600`.

## Paired remote mode

- [ ] With `CHAT_GATEWAY_REMOTE_ORIGIN` configured, confirm the tokenless mode is off and the extension needs the one-time pairing code; repeat the rotation, single-use and replay checks above.

## Live provider acceptance

Use the request audit ([REQUEST_AUDIT.md](REQUEST_AUDIT.md)) as the record of a
live run: every request, its attempts and its outcome. Do not treat synthetic
fixtures or successful GitHub Actions checks as evidence of a valid live login
or a completed provider reply.
