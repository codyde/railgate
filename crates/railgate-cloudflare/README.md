# railgate-cloudflare

A railgate v2 **DNS plugin** for Cloudflare. It implements the `auth` and
`dns` capabilities of the plugin protocol (`docs/v2/DESIGN.md`) and talks to
the Cloudflare API v4.

## Setup

```sh
cargo build --release -p railgate-cloudflare
# put the binary on PATH or in ~/.config/railgate/plugins/
railgate auth login cloudflare
```

`auth/login` prompts (secret input) for a Cloudflare API token, verifies it
with `GET /user/tokens/verify`, and stores it at:

```
$XDG_CONFIG_HOME/railgate/cloudflare-auth.json   # default ~/.config/...
```

The file is created with mode `0600` and holds the token in plain text.
`railgate auth logout cloudflare` deletes it.

The token is resolved in this order:

1. `CLOUDFLARE_API_TOKEN` in the environment
2. the credentials file above

If neither is present every DNS/auth call fails with RPC code `-32001`
(`NOT_AUTHENTICATED`) and a message explaining how to log in.

### Token permissions

Create a **scoped API token** at Cloudflare → My Profile → API Tokens with:

- **Zone → Zone → Read** (`Zone:Read`) — list zones and records.
- **Zone → DNS → Edit** (`DNS:Edit`) — create/update/delete records.

Optionally restrict *Zone Resources* to specific zones. No account-level
permission is needed.

## Methods

| Method | Params | Result |
|---|---|---|
| `dns/zones` | `{}` | `{zones:[{id,name}]}` — follows `page`/`per_page` pagination |
| `dns/records/list` | `{zone, name?}` | `{records:[Record]}` — paginates; optional exact-name filter |
| `dns/records/upsert` | `{zone, records:[Record]}` | `{records:[Record]}` — create or update by `type` + `name` |
| `dns/records/delete` | `{zone, records:[{type,name}]}` | `{deleted:n}` |

`Record = {type, name, value, ttl?}`; `name` is fully qualified
(`*.tunnels.example.com` works; wildcards are sent through unchanged).

`zone` may be a Cloudflare zone **id** (32 hex characters, no dot) or a
**zone name** (`example.com`). Names are resolved with `GET /zones?name=…`.

### Behavior notes

- **DNS-only records.** Upserts always send `proxied: false`. Cloudflare would
  otherwise proxy A/AAAA/CNAME records through its edge; Railway custom
  domains and TCP proxies require records that resolve directly to Railway,
  so proxying must stay off.
- **Minimal writes.** For each requested record the plugin looks up an
  existing record by `(type, name)`: `PUT` if found, `POST` otherwise.
  Records not named in the request are never modified or deleted. Deletes
  match only the requested `(type, name)` pairs.
- **TTL.** Missing `ttl` is sent as `1` (Cloudflare "automatic"). Listed
  automatic TTLs are returned as absent.
- **TXT values.** TXT content returned by Cloudflare may be double-quoted;
  the plugin strips surrounding quotes (and unescapes `\"`/`\\`) on output
  and when comparing, so `"hello"` and `hello` are the same record.

### Errors

- `-32001` `NOT_AUTHENTICATED` — missing credentials, or HTTP 401/403 from
  Cloudflare (`token invalid or lacks permission (needs Zone:Read + DNS:Edit)`).
- `-32000` `PROVIDER_ERROR` — any other Cloudflare API error; the message is
  Cloudflare's `errors[].message`, suitable for showing to the user.
- `-32602` `INVALID_PARAMS` — malformed params or an empty token.

## Tests

Tests use an in-process mock Cloudflare API (`wiremock`-free: a tiny hyper
server in `tests/mock.rs`) and drive the real binary through
`railgate_plugin::host::PluginProcess`. No network access or real Cloudflare
credentials are used. `RAILGATE_CLOUDFLARE_API_BASE` points the plugin at the
mock.

```sh
CARGO_TARGET_DIR=... TMPDIR=... cargo test -p railgate-cloudflare
```

Covered: zones pagination, record pagination, upsert create vs. update (and
`proxied:false` in the wire body), unrelated records preserved, delete
matching, zone name → id resolution, 403 → `-32001`, API error → `-32000`,
missing credentials, and login via a scripted host prompt saving a `0600`
file.
