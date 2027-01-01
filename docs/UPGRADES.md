# Upgrading without interrupting requests

A new version is built and checked while the running one keeps serving. Then
new requests go to the new version, and the old one finishes what it has
(#2316).

```text
client ─ 127.0.0.1:8080 ─ front door ─┬─ version N     finishes its requests
                                      └─ version N+1   gets every new request
```

The front door (`chat-gateway-rs --edge`, container `chat-gateway-edge`) is
the only container with a published port, on host loopback. It routes each
request, not each connection, so a client that keeps its connection open
reaches the new version with its next request. It has no access to sessions,
conversations or keys.

## Commands

```sh
python3 scripts/upgrade.py adopt                # once: put the front door in place
python3 scripts/upgrade.py run --ref <commit>   # build, check, switch, watch
python3 scripts/upgrade.py deploy --image <tag> # the same with a finished image
python3 scripts/upgrade.py rollback             # back to the previous version
python3 scripts/upgrade.py status
```

`run` is the one call for a repair or improvement job. It prints a JSON result
as its last line and exits with:

| Exit | Meaning | Who serves |
|---|---|---|
| 0 | installed | the new version |
| 2 | could not start, nothing changed | the old version |
| 3 | the candidate failed a check and never got a request | the old version |
| 4 | the new version turned bad and was replaced | the old version |
| 5 | unexpected error; see `reason` and `status` | see `status` |

An image that ended with 3 or 4 is not installed again unless you pass
`--retry`, so a repair loop cannot keep installing the same broken build. The
reasons are kept in `~/.chat-gateway-upgrade/failed/` without request content.

Once the front door is in place, `scripts/docker-run.sh restart` does the same
as `deploy` with `CHAT_GATEWAY_IMAGE`, and `start`, `stop`, `status`, `logs`
and `pairing-code` act on the active version.

## What happens in an upgrade

1. **Build.** The commit is checked out into its own worktree. The builder has
   a low CPU weight and a CPU and memory ceiling; the gateway has a high
   weight, so it gets the CPU first when both want it (#2321).
2. **Check.** The candidate starts on a network without a way out, on a copy
   of the conversation database and empty volumes for sessions and keys. It
   must become healthy, come from the expected commit, and answer the API.
   Then the version it would replace must still open the migrated copy.
3. **Start beside.** The candidate starts on the real volumes. It uses no
   provider yet.
4. **Switch.** The front door sends every new request to it.
5. **Watch** (`--watch`, default 120 s). New requests go back to the old
   version if the new one stops or restarts, fails three health checks, drops
   a connection, answers HTTP 500 repeatedly, or fails every chat request
   where the old version had succeeded. Provider errors alone do not count:
   they belong to the account, not to the version.
6. **Drain** (`--drain`, default 900 s). The old version stops after its last
   request. Its container stays for `rollback`.

## Two versions, one set of provider accounts

Only one version uses a provider at a time (`src/provider_lease.rs`, #2319).
It holds a file lock in the data volume. When its requests for the provider
are done, it closes the page and hands the provider over. Until then the other
version treats the provider as busy and queues or uses another provider, as
with any busy provider. The older request goes first.

Daily caps, learned caps, pacing, usage limits and block cooldowns are stored
beside the lock and continue in the next version. They also survive a plain
restart (#2320). In-memory hints such as refusal memory still start empty.

Conversations and the audit are shared SQLite databases. A version closes the
audit records of another one only when that one is gone.

## Changing the database schema

The previous version must be able to run on the data after the new version
migrated it, or there is no way back. So change a schema in two releases:

1. Add the new table or column and raise nothing that the old version refuses.
2. Remove the old one after the version that needed it is gone.

`PRAGMA user_version` in the conversation database is such a refusal: an older
binary does not open a newer number. The check stops an upgrade that raises it
(`previous_version_cannot_open_migrated_data`). Such a release needs a planned
stop: `upgrade.py stop`, back up the data volume, and install again with
`adopt` after removing the front door container.

## The first move

`adopt` replaces the single `chat-gateway` container. The port can belong to
one container only, so this one step has a gap: it waits for running requests
to end (`--idle-wait`, default 600 s), stops the old container and starts the
front door at once. The front door then holds new requests for up to 60 s
while the version starts, so clients wait instead of failing. The result
reports `port_closed_seconds`. If the new version does not start, the old
container is started again. It is kept, stopped, as the way back:

```sh
docker rm -f chat-gateway-edge && docker start chat-gateway
```

Changing the front door itself (`replace-front-door`) closes the port for a
moment too. Versions change without it.

Both versions run during an upgrade, so the Docker VM needs memory for two.

## Rehearsal

```sh
python3 scripts/upgrade_rehearsal.py --gateway-image chat-gateway-rs:ci
```

runs the whole flow with real containers under constant load, including long
streams across a switch, candidates that fail their checks, and versions that
crash or fail after the switch. CI runs it on every pull request.
