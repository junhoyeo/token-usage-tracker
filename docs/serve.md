# Serve

`tokscale serve` shares the local graph report with a device you pair, such as a phone. Usage goes directly from your computer to that device. Nothing is uploaded, and no Tokscale account is needed.

```bash
# Only this computer can connect
tokscale serve

# Pair a phone: find this computer's Tailscale and private network addresses, and show a QR code
tokscale serve --qr
```

| Option | Default | Purpose |
| --- | --- | --- |
| `--bind <IP:PORT>` | `127.0.0.1:17425`, or found automatically with `--qr` | Address to listen on. Repeat it to add another. |
| `--interval <SECONDS>` | `30` | Time between usage checks, from 5 to 3600. |
| `--client <CLIENTS>` | your default clients | Share only these clients. |
| `--qr` | off | Show the addresses and access token as a QR code. |
| `--titles` | off | Include session titles. They can quote your prompts. |
| `--reset-token` | off | Replace the access token. Existing devices must pair again. |

## Access

- Every usage route needs the access token. It is created on first use and saved as `serve-token.json` in the [configuration directory](../README.md#configuration). It cannot sign in to Tokscale, submit usage, or delete it.
- Every route is read-only.
- The server accepts loopback, private network, and Tailscale addresses. It refuses public addresses and `0.0.0.0`.
- `--qr` without `--bind` listens on this computer's Tailscale address and private network address, whichever it finds. If the computer joins another network later, it adds that address too, as long as it is private. Pass `--bind` to choose only one.
- A firewall can still block other devices. Windows asks separately about private and public networks, and marks many home Wi-Fi networks as public.
- Traffic is plain HTTP. Tailscale encrypts it between devices. On a local network, use it only where you trust the other devices.
- For HTTPS, keep the default address and put a reverse proxy with a valid certificate in front of it.

## Routes

| Route | Token | Response |
| --- | --- | --- |
| `GET /v1/health` | No | `name`, `schemaVersion`, `version`, and `routes`. It never includes usage. |
| `GET /v1/graph` | Yes | The same JSON as `tokscale graph`. |
| `GET /v1/events` | Yes | Server-sent events that report each usage check. |
| `GET /v1/usage` | Yes | Subscription limits, as in `tokscale usage --json`, without emails or account IDs. |
| `GET /v1/sessions` | Yes | The newest 500 sessions and all project totals. |

Send the token as `Authorization: Bearer <token>`.

`/v1/graph` returns an `ETag`. Send it back in `If-None-Match` to get `304 Not Modified` while usage is unchanged. If the first scan fails, the route returns `503` instead of an empty report.

`/v1/events` sends the current status when it opens and after every check:

```
event: status
data: {"revision":"9de7f0ab…","checkedAt":"2026-12-21T19:00:00+00:00","stale":false}
```

Request `/v1/graph` again when `revision` changes. `stale` means the last check failed and the revision is from an earlier one. Usage is checked once at startup, then on the interval while a device is connected here. A check first compares the session files' sizes and times, and reads them only when something changed or 5 minutes have passed. After a slow read, the next one waits at least four times as long as that read took.

`/v1/graph` and `/v1/events` answer at once with the last report when it is under 10 minutes old, and check for newer usage in the background. `checkedAt` says when that report was read, and a new `revision` follows if usage changed.

`/v1/usage` and `/v1/sessions` are read only when a device asks for them. Limits are asked from each provider at most every 15 minutes, and sessions are scanned at most once a minute. Both use `ETag` like `/v1/graph`. If a refresh fails, the last result is sent with a `tokscale-stale: true` header. `routes` in `/v1/health` lists what this version can share.

A provider that is set up but could not be read, for example because its sign-in expired, is sent as `{"provider": "Claude", "metrics": [], "unavailable": true}`. The reason is not sent; `tokscale usage` shows it on the computer.

Session rows match `tokscale sessions --json`, except that `workspacePath` is always `null` and `title` is `null` unless you pass `--titles`.

`schemaVersion` changes only when an existing field or route changes meaning. Ignore fields and events you don't recognize.

## Pairing code

The QR code holds this JSON. Try the URLs in order.

```json
{"type":"tokscale-serve","schemaVersion":1,"urls":["http://100.64.0.1:17425"],"token":"…"}
```
