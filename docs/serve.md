# Serve

`tokscale serve` shares the local graph report with a device you pair, such as a phone. Usage goes directly from your computer to that device. Nothing is uploaded, and no Tokscale account is needed.

```bash
# Only this computer can connect
tokscale serve

# Pair a phone: find this computer's Tailscale and private network addresses, and show a QR code
tokscale serve --qr

# Do the same in the background, and start again after every sign-in
tokscale serve enable --qr
```

| Option | Default | Purpose |
| --- | --- | --- |
| `--bind <IP:PORT>` | `127.0.0.1:17425`, or found automatically with `--qr` or `enable` | Address to listen on. Repeat it to add another. |
| `--url <HTTPS_URL>` | none | Address of your own HTTPS reverse proxy, shown for pairing. See [HTTPS](#https). |
| `--interval <SECONDS>` | `10` | Time between usage checks while a device is connected, from 5 to 3600. |
| `--client <CLIENTS>` | your default clients | Share only these clients, including their [limits](#routes). |
| `--qr` | off | Show the addresses and access token as text and a QR code. |
| `--titles` | off | Include session titles. They can quote your prompts. |
| `--reset-token` | off | Replace the access token. Existing devices must pair again. While background sharing is on, pass it to `enable`. It is refused while `tokscale serve` runs in another terminal, which would keep accepting the old token. |

`tokscale serve enable` takes the same options.

## Background

```bash
tokscale serve enable --qr   # turn it on and pair a device
tokscale serve status --qr   # check it, or pair another device
tokscale serve disable       # stop it and remove it from sign-in
```

Background sharing is off until you enable it. It then starts at once, starts again when you sign in, and needs no administrator rights.

| System | Starts with | After a crash |
| --- | --- | --- |
| macOS | a LaunchAgent, `ai.tokscale.serve` | restarts |
| Linux | a systemd user service, `tokscale-serve.service` | restarts |
| Windows | the current user's startup apps, as `TokscaleServe` | starts at the next sign-in |

- Run `enable` again to change options. It replaces the earlier ones, and paired devices stay paired unless you pass `--reset-token`.
- It runs its own copy of tokscale, so an upgrade does not interrupt it. After upgrading, run `enable` again to update that copy. `status` says when the copy is a different version.
- It can start before the computer has a network. It looks for an address every 15 seconds.
- Without `--bind`, it also shares on private networks you join later, such as public Wi-Fi. To share only through Tailscale, pass `--bind` with this computer's Tailscale address and port 17425.
- Folders set only in a shell profile, such as `CODEX_HOME`, are not visible to a program started at sign-in. The configuration directory is kept from when you ran `enable`.
- On Linux, a user service stops when you sign out. `loginctl enable-linger` keeps it running. Without a systemd user session, use `tokscale serve --qr`.
- The log, `serve.log`, is in the `serve` folder of the [configuration directory](../README.md#configuration). It never contains the token.
- Run `tokscale serve disable` before you uninstall tokscale.

## Access

- Every usage route needs the access token. It is created on first use and saved as `serve-token.json` in the [configuration directory](../README.md#configuration). It cannot sign in to Tokscale, submit usage, or delete it.
- Every route is read-only.
- The server accepts loopback, private network, and Tailscale addresses. It refuses public addresses and `0.0.0.0`.
- `--qr` or `enable` without `--bind` listens on this computer's Tailscale address and private network address, whichever it finds. If the computer joins another network later, it adds that address too, as long as it is private. Pass `--bind` to choose only one.
- Tailscale shares its address range, `100.64.0.0/10`, with some mobile and satellite internet providers. If this computer is connected directly to one of them, without a router of its own, pass `--bind` so that network is not used.
- A firewall can still block other devices. Windows asks separately about private and public networks, and marks many home Wi-Fi networks as public.
- Traffic is plain HTTP. Tailscale encrypts it between devices. On a local network, use it only where you trust the other devices.

### HTTPS

You don't need this for Tailscale or a home network you trust. If you already run a reverse proxy on this computer, devices can connect through it:

```bash
tokscale serve enable --url https://usage.example.com --qr
```

- Tokscale then listens on `127.0.0.1:17425` only. The QR code and text show the HTTPS address.
- The proxy needs a certificate that the device trusts. It must forward every path to that port, keep the `Authorization` header, and allow `/v1/events` to stay open.
- Tokscale doesn't create a certificate or configure the proxy, and it doesn't check that the address works.
- An address on the public internet is reachable by anyone, so the access token is all that protects your usage. Keep it private.

## Routes

| Route | Token | Response |
| --- | --- | --- |
| `GET /v1/health` | No | `name`, `schemaVersion`, `version`, and `routes`. It never includes usage. |
| `GET /v1/graph` | Yes | The same JSON as `tokscale graph`. |
| `GET /v1/events` | Yes | Server-sent events that report each usage check. |
| `GET /v1/usage` | Yes | Subscription limits, as in `tokscale usage --json`, without emails or account IDs. |
| `GET /v1/sessions` | Yes | The newest 500 sessions and all project totals. |
| `GET /v1/hourly` | Yes | Usage for each hour of the last 31 days. |

Send the token as `Authorization: Bearer <token>`.

`/v1/graph` returns an `ETag`. Send it back in `If-None-Match` to get `304 Not Modified` while usage is unchanged. If the first scan fails, the route returns `503` instead of an empty report. If a later one fails, the last report is sent with a `tokscale-stale: true` header.

`/v1/events` sends the current status when it opens and after every check:

```
event: status
data: {"revision":"9de7f0ab…","checkedAt":"2026-12-21T19:00:00+00:00","stale":false,"checking":false}
```

Request `/v1/graph` again when `revision` changes. `stale` means the last check failed and the revision is from an earlier one. Usage is checked once at startup, then on the interval while a device is connected here. A check first compares the session files' sizes and times, and reads them only when something changed or 5 minutes have passed. While no device is connected, usage is checked every 5 minutes instead, or on the interval when that is longer, so the next device to open finds recent usage. Unchanged files are then read once an hour. After a slow read, the next one waits at least as long as that read took, or four times as long while no device is connected.

The server keeps its own copy of the parsed sessions, in the `cache/serve` folder of the [configuration directory](../README.md#configuration). An app that bundles a different Tokscale version can then use the shared cache without either one discarding what the other saved. The first start copies what this version can read from the shared cache, including Claude Code turns that are [no longer in a transcript](../README.md#cache-directory-layout).

`/v1/graph` and `/v1/events` answer at once with the last report when it is under 10 minutes old, and check for newer usage in the background. `checkedAt` says when that report was read, and a new `revision` follows if usage changed.

When the last check is older than that, such as after the computer slept, `/v1/graph` waits for a new scan, which can take many seconds with a large history. A device that would rather show the last report meanwhile sends `Cache-Control: max-stale`, or `max-stale=<seconds>` for a limit. An older report then comes at once with `tokscale-checking: true` and its age in seconds in `Age`. `/v1/events` always answers at once: `checking` is `true` in the first status, and another status follows when the scan ends.

`/v1/usage`, `/v1/sessions`, and `/v1/hourly` are read only when a device asks for them. Limits are asked from each provider at most every 15 minutes, sessions are scanned at most once a minute, and hours at most every 5 minutes. They use `ETag` like `/v1/graph`. If a refresh fails, the last result is sent with a `tokscale-stale: true` header. A failure counts as a read, so the next request waits for the same interval. Limits are not available with `--offline` or `--home`. With `--client` or default clients set, only the providers of those clients are asked. A provider that several clients can use, such as Z.ai, MiniMax, OpenCode Go or OpenRouter, is then left out.

`routes` in `/v1/health` lists what this version can share.

A provider that is set up but could not be read, for example because its sign-in expired, is sent as `{"provider": "Claude", "metrics": [], "unavailable": true}`. The reason is not sent; `tokscale usage` shows it on the computer.

Session rows match `tokscale sessions --json`, except that `workspacePath` is always `null` and `title` is `null` unless you pass `--titles`. A project whose name would show a full path, for example because its folder was deleted, is sent with only the last part of it.

Hours are totals from `tokscale hourly`, plus `reasoning`, without client or model names. `hour` is this computer's local time, such as `2026-12-23 14:00`, and hours without usage are left out. As in `tokscale hourly`, usage without a time of day counts at `00:00`.

`schemaVersion` changes only when an existing field or route changes meaning. Ignore fields and events you don't recognize.

## Pairing code

The QR code holds this JSON. The same addresses and token are printed below it, for a device without a camera. Try the URLs in order.

```json
{"type":"tokscale-serve","schemaVersion":1,"urls":["http://100.64.0.1:17425"],"token":"…"}
```
