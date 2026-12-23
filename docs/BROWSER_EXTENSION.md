# Chrome browser-relay extension

This is the Chrome Manifest V3 client for ADR 0001. It transfers only cookies for the provider selected by the user. It does **not** capture passwords, MFA values, form contents, browser history, or page contents. localStorage transfer is deliberately disabled until provider-specific key allowlists are reviewed.

## Prerequisites

1. Run the gateway on loopback. The Docker helper (`scripts/docker-run.sh start`) also turns on the encrypted vault; a native run needs `CHAT_GATEWAY_SESSION_STORE=vault` and a 32-byte key as `CHAT_GATEWAY_VAULT_KEY` (64 hex characters) or `CHAT_GATEWAY_VAULT_KEY_FILE` (a private, non-symlink file). Keep the key out of the repository, configs, logs and images; losing it makes the vault unreadable.
2. Load the unpacked `extension/` directory from `chrome://extensions` with Developer mode on.

## Local connection (Docker helper default)

The official `scripts/docker-run.sh start` helper now sets
`CHAT_GATEWAY_LOCAL_RELAY_NO_PAIRING=1`, while publishing the gateway **only
on host 127.0.0.1**. The extension preauthorizes local host origins and
automatically detects `GET /relay/v1/mode` on startup. No pairing code,
approval tab, install token, API key, or password is required for **extension ↔
local gateway** communication. Previously paired local extensions are migrated
automatically; they must be reloaded after updating the extension and gateway.

The local API exposes:

- `GET /relay/v1/mode` → `{"mode":"local","no_pairing":true}`.
- `GET /relay/v1/status` and `GET /relay/v1/diagnostics` → redacted live
  session status, from localhost tools such as `curl`, with no token or
  special headers.
- Extension session POST/DELETE endpoints require a real
  `chrome-extension://<32-character-id>` browser Origin, a fresh
  timestamp and unique request nonce, and remain subject to rate limits.
  Normal websites, remote browser origins and DNS-rebound Host headers are
  refused. These are request-integrity checks, **not a pairing flow**.

If other untrusted Chrome extensions are installed, optionally set
`CHAT_GATEWAY_EXTENSION_ID` before invoking `scripts/docker-run.sh start`.
This pins the local mutation API to exactly that extension. Without pinning,
any installed extension with localhost host permission can potentially invoke
the local relay API. Localhost is not isolation from other processes on the
same machine or containers sharing the gateway's Docker network; only use
tokenless mode in a trusted personal workstation environment. It is forcibly
disabled when `CHAT_GATEWAY_REMOTE_ORIGIN` is configured, retaining the paired
remote pathway. For a standalone native server, opt in explicitly by setting
`CHAT_GATEWAY_LOCAL_RELAY_NO_PAIRING=1`; its default bind stays loopback-only.

This removes **gateway/extension pairing**, not provider website
authentication, Chrome's explicit provider-cookie permission prompts, or
encrypted-at-rest vault requirements. `/v1/*` OpenAI-compatible API-key
authentication is independent of the relay and is unchanged.

The relay is intended for accounts you are authorized to access. Provider
passwords and MFA codes remain on each provider's official website; browser
cookies are sensitive bearer credentials.

## Connect the extension

1. Start the local Docker gateway and reload the unpacked extension in Chrome.
2. Open the extension. It detects `http://127.0.0.1:8080` and displays provider status automatically.
3. If your gateway uses another **loopback** port, enter that URL and click **Connect to gateway**. No approval tab, pairing code, or install token is used.

`CHAT_GATEWAY_EXTENSION_ID` can optionally pin one Chrome extension's access.
Private remote HTTPS deployments still use the legacy paired connection flow.

## Connect or reauthenticate a provider

1. Once the gateway is connected, the extension displays a card for each provider with its gateway and authentication status.
2. For an unlinked provider choose **Log in / Connect** and grant its browser host permissions. If browser cookies exist, the gateway imports them immediately. Otherwise the extension opens the official provider website (or provides an **Open provider website** link), where you can sign in and complete MFA.
3. Future cookie changes sync automatically for that consented provider. Use **Sync session** for a manual refresh, **Open website** to sign in again, or **Re-login / Sync** when runtime status indicates that login is needed.
   - Every provider reads only Chrome's unpartitioned (first-party) cookies; partitioned cookies cannot be replayed by the gateway and are not requested.
   - **Qwen** keeps its web sign-in in localStorage, not cookies. Keep a signed-in `https://chat.qwen.ai/` tab open when you link or sync Qwen: the extension reads only the reviewed keys `qwen_access_token_state`, `token` and `at_expire_time` from that tab (the gateway refuses any other key). Without such a tab the sync stops and the saved gateway session is kept.
4. After linking, a small **Log out** button revokes that provider's saved gateway session and disables automatic cookie resync. The next **Log in / Connect** explicitly re-enables it. Logging out from Chat Gateway does **not** sign out your Chrome profile on the provider's website.

Use **Disconnect gateway** to stop this extension's local sync without deleting provider vault records. In legacy paired mode it also revokes the install token. Disconnecting and provider logout remain separate actions.

The gateway must already have the relevant provider adapter **enabled in
`config.yaml`**, and your use must comply with that provider's applicable
terms. The extension cannot install arbitrary new provider adapters or enable
disabled ones. A provider not in the supported list requires an audited adapter
and a separately reviewed allowlist update.

## Reading status

- **Enabled in gateway** indicates configuration, not successful authentication.
- **Session saved** means an encrypted session snapshot exists.
- **Browser cookies present** does not prove an active login.
- **Login needed** also uses the gateway's runtime session state, so an expired or missing session can be shown without opening the old login dashboard.
- **Login verified** requires an observed authenticated login. A saved session, cookies or a routable provider alone do not prove login; **Login unverified** is shown when there is no such observation.
- **Meta AI: Chat ready** describes the currently available chat runtime. Its account-verification capability is unsupported, shown as **Account verification unavailable**, rather than a persistent login warning. This does not claim an authenticated account. Login expiry, challenges, activation failures and degraded chat remain visible. A ready startup restore does not display an absent relay-import activation record as a failure.
- **Gateway check unavailable; retry** indicates a degraded runtime check, rather than claiming the account is signed out.

The relay does not scrape passwords, bypass provider security controls, or
promise that a saved web session will keep working indefinitely.


## Live diagnostics APIs

The local-only gateway exposes `GET /relay/v1/diagnostics` and
`GET /relay/v1/status` without a token, for read-only loopback clients.
The response includes per-provider `issue` codes and a top-level `issues`
array. Privileged extension session mutations still require a Chrome-extension
Origin, valid timestamp and unique nonce. Paired remote mode retains its
original install token checks. `linked` means a saved encrypted
snapshot exists; `authentication: verified` requires observed login evidence.
`unknown` and `authentication_unverified` do **not** mean the account is logged
out. Meta AI adds `account_verification: "unsupported"`; an unknown account verdict is not a provider issue for Meta AI, while actual chat/login blockers still take precedence. No cookies, browser storage, upstream URLs, prompt text, or raw errors are
returned.

Inside the extension, `chrome.runtime.sendMessage({type:"relay-diagnostics"})`
returns `{ok, extension, gateway}` on success, or `{ok:false, extension,
gateway_issue}` when not connected or the gateway cannot be checked. The
`extension.provider_sync` map contains only fixed issue categories, result
states and timestamps; it never contains session contents or install tokens.
This message is **internal to the extension**; there is no unauthenticated
external-messaging endpoint.

To reduce periodic work, a connected popup refreshes its status every 10
seconds (and on focus or manual refresh). Pending pairing retains a
five-second check; the service worker's linked-provider repair interval is
15 minutes and cookie changes are debounced for 10 seconds per provider.
Successful cookie snapshots are fingerprinted locally using SHA-256 bound to the gateway and connection identity; only the digest is stored, never the session contents. Automatic refreshes skip identical snapshots even after service-worker suspension. Explicit **Sync session** bypasses this optimization for immediate operator recovery.
Browser activation timeout, a provider's 403 JavaScript asset failures, and
incompatible site JavaScript require separate diagnosis; reducing log volume
does not imply those errors are fixed.

## Link and revoke

1. Sign into the provider normally in Chrome.
2. Open the extension popup and connect to the gateway (local: automatic; remote: one-time pairing code).
3. On the provider's card choose **Log in / Connect**. Chrome asks for that provider's optional host permissions; granting them is an explicit consent step.
4. The extension imports the provider-scoped cookie set into the encrypted vault and debounces later cookie-rotation updates. The gateway refreshes the embedded Obscura page after a successful import, so the new session takes effect without a process restart. Cookie updates are debounced and imported through the same authenticated relay.
5. **Log out** on a provider card clears provider-scoped cookies and origin localStorage from the embedded browser, replaces the warm page, removes active login pages, and then deletes encrypted and legacy on-disk records. If in-memory cleanup fails, the gateway returns an error and retains the saved records so it does not report false revocation.
6. **Disconnect gateway** (in paired mode, **Unpair**) revokes the installation token. It does not delete provider records; unlink providers first if you want their vault entries removed.

In loopback mode, relay requests are restricted to loopback. In remote mode, they additionally require the exact configured gateway Host and the allowlisted immediate TCP peer, independent edge credential and trusted proxy's HTTPS signal. Both modes check the exact `chrome-extension://<id>` Origin. Paired requests require a bearer install token, timestamp, and one-use nonce. The token is returned once and stored in Chrome extension-local storage; the gateway persists only its SHA-256 hash in the owner-only `sessions/relay-install-token.sha256` file so pairing survives restart. Unpair deletes the server-side hash and revokes the token. Protect the browser profile.

## Optional private HTTPS gateway (remote mode)
Remote deployments use the paired connection: a pinned extension ID and a one-time code. Obtain the short-lived remote pairing code from the private gateway startup log; restart the remote gateway to issue a new code if it expires. Local gateways use the tokenless connection and print no code.

Remote mode is opt-in and is intended only for a private deployment behind a trusted TLS-terminating edge. It is not enabled by setting a public bind address alone.

Set these Replit/deployment environment values:

- `CHAT_GATEWAY_REMOTE_ORIGIN`: exact public origin, for example `https://your-private-app.example` (origin only; no path).
- `CHAT_GATEWAY_TRUSTED_PROXY=1`: explicitly opt into the trusted edge configuration.
- `CHAT_GATEWAY_TRUSTED_PROXY_IPS`: comma-separated exact IP addresses of the immediate TCP peers, for example `127.0.0.1,::1` for a same-host proxy. Hostnames, CIDR ranges, wildcard and multicast addresses are rejected. Use the address the gateway actually observes; forwarded client addresses never establish proxy identity.
- `CHAT_GATEWAY_PROXY_KEY`: an independently generated high-entropy edge secret with at least 32 printable non-whitespace ASCII characters, distinct from the gateway API key. Store it in the edge/backend deployment secret managers. The edge must strip any incoming `X-Chat-Gateway-Proxy-Key` and forwarded headers, then inject its own `X-Chat-Gateway-Proxy-Key` and `X-Forwarded-Proto: https` after TLS termination. Never expose this key to browsers or the extension.
- `CHAT_GATEWAY_API_KEY`: high-entropy gateway API credential, at least 32 non-whitespace characters. Keep it in the deployment secret store; never commit or paste it into source.
- `CHAT_GATEWAY_EXTENSION_ID`: exact 32-character Chrome extension ID.

The gateway fails startup if any remote-mode setting is missing or malformed. It binds to the container interface only in this explicit mode, checks the exact configured Host, requires an allowlisted TCP peer plus the independent edge credential and trusted proxy HTTPS signal, and rejects other browser Origins. Remote `/login` and `/login/api/*` interactive controls remain disabled. Non-relay API requests require a Bearer credential matching `CHAT_GATEWAY_API_KEY`; the extension relay uses its own one-time pairing code and revocable install token. Pairing is accepted only from the configured extension origin. The extension asks Chrome for optional access to the exact HTTPS gateway origin during the user-initiated pairing action.

Do not expose the gateway process directly to the internet or trust arbitrary forwarded headers. If the hosting platform cannot guarantee proxy header sanitization and private backend routing, keep remote mode disabled. Local loopback behavior remains the default. A previous `CHAT_GATEWAY_TRUSTED_PROXY=1` setting alone is insufficient: existing remote deployments must add both identity settings before restarting. Requests missing TCP connection identity, carrying an incorrect edge secret, or repeating edge/Host/Origin/TLS headers fail closed. The gateway consumes the edge credential before dispatch and never includes it in errors. Rotate/revoke the edge secret by updating both secret stores and restarting the gateway; the old secret immediately stops authenticating after restart. Restrict backend reachability to the edge as defense in depth. If your host cannot inject an independent secret and provide stable immediate-peer addresses, keep remote mode disabled and use the local flow.

## Current limitations
- Chrome only; Firefox and Safari are out of scope.
- Cookies only. localStorage is rejected until each provider has a reviewed key allowlist.
- The vault uses `ring` AES-256-GCM. Key inventory, deletion, rotation, and backup restore commands are available; production key retrieval is delegated to the deployment secret manager or a protected key file rather than a built-in OS-keychain integration.
- Provider unlink includes embedded-browser in-memory cookie/storage cleanup. Real-account restart restoration and live unlink/revocation still require validation against linked provider sessions.
- Provider automation must be permitted by the provider's terms and account policy. The extension must not be used to evade access restrictions. Keep unsupported providers disabled.
- No live provider test is implied by CI. Use recorded fixtures and CI for routine verification; perform any live-provider check only with an account you control and where the provider permits it.
