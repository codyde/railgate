# railgate v2 — design

railgate v2 is a Rust rewrite and a generalization: a self-hostable proxy that
exposes local HTTP and TCP services publicly, and lets you reach private
services (e.g. a Railway private network) from your laptop. Hosting providers
(Railway first) are plugins; the core never depends on them.

## Goals

1. 10x the Node relay/client on CPU per request, throughput per core, and memory.
2. Bounded memory under slow consumers (per-stream flow control end to end).
3. HTTP, WebSocket, TCP tunnels and reverse `connect` on one data plane.
4. Providers as out-of-process plugins; Railway is `railgate-railway`.
5. Existing `npx railgate` (protocol v2) clients keep working against the new relay.

## Crates

| Crate | Role |
|---|---|
| `railgate-proto` | Wire protocol: `WsByteStream`, `Mux` (yamux), `read_frame`/`write_frame`, message types. **The contract.** |
| `railgate-relay` | Library: the relay server (`railgate serve`). |
| `railgate-rewrite` | Path-mode rewriting: `Location`, `Set-Cookie`, streaming HTML (`lol_html`). |
| `railgate-client` | Library: tunnel client (`railgate http/tcp/connect`). |
| `railgate-plugin` | Plugin protocol types + host (spawns `railgate-<name>`, JSON-RPC over stdio). |
| `railgate` | The single binary (clap CLI) wiring everything together. |
| `plugins/railway` | `railgate-railway` provider plugin (TypeScript, ported from `cli/src/railway`). |
| `crates/railgate-cloudflare`, `crates/railgate-namecheap` | DNS provider plugins (`dns` capability). |

## Protocol v3 (see `crates/railgate-proto/src/lib.rs` for the types)

- Client opens a WebSocket to `/_railgate/v3/connect` with `Authorization: Bearer <token>`.
- Both ends wrap it in `WsByteStream` and run `Mux::spawn` (client `Side::Client`, relay `Side::Relay`).
- Client opens the first stream, writes `StreamOpen::Control`, then `ClientControl::Register`.
  Relay answers `RelayControl::Registered` (or `Error`). Control frames continue for the
  session: `Ping`/`Pong` (either side, every 15s), `Notice`, `RequestLog`,
  and the additive `RequestLogs { logs }` batch (the relay coalesces queued
  logs so request logging costs one control write per batch, not per request).
- **HTTP tunnel**: for an inbound request the relay takes an idle pooled HTTP/1.1
  connection for that tunnel or opens a new stream (`StreamOpen::Http{tunnel,peer}`)
  and runs a hyper HTTP/1.1 *client* over it. The tunnel client pipes the stream's
  bytes verbatim to its local target (`copy_bidirectional`). Upgrades (WebSocket)
  are hyper upgrades on both relay sides → raw copy. The relay emits `RequestLog`
  on the control stream after each response finishes.
- **Fast path (experimental)**: `RAILGATE_FASTPATH=1` replaces the hyper client
  over the tunnel stream with a minimal HTTP/1.1 writer/reader for bodyless
  HTTP/1.1 requests. The visitor side stays hyper, so upgrades, access
  control, metrics and path mode are unchanged. Request bodies, `Expect`,
  trailers, `Connection`/`Upgrade`, HTTP/1.0, `CONNECT` and path mode fall
  back to hyper. It is off by default: measurements on the v2 perf box showed
  no per-request instruction or syscall win (the visitor-side hyper server
  dominates), so it exists only for further experiments.
- **TCP tunnel**: relay binds a public port (from `RAILGATE_TCP_PORTS`, e.g.
  `20000-20100`); each accepted connection → `StreamOpen::Tcp` stream → client
  pipes to local target.
- **Connect**: client opens `StreamOpen::Connect{target}`; relay checks
  `RAILGATE_CONNECT_ALLOW` (comma-separated `host:port` globs, e.g.
  `*.railway.internal:*`; empty = disabled), dials, replies `ConnectReply`, then raw copy.

Flow control: yamux per-stream windows + hyper/tokio backpressure. No component
buffers an unbounded amount: a slow visitor stalls only its own stream.

## Relay HTTP routing (behavior parity with the Node relay)

Order: `WHOAMI_PATH` → v3/v2 WebSocket upgrade on connect paths → subdomain from
`Host` (`<name>.<base_domain>`) → path mode `/_t/<name>/...` → base host: `/` serves
dashboard HTML, `TUNNELS_API_PATH` serves JSON, else `railgate relay server\n` (200).
`dashboard.<base>` always serves the dashboard. Unknown tunnel → 502
`No tunnel found for subdomain: <name>`. Forwarded headers: X-Forwarded-For
(append), X-Forwarded-Proto, X-Forwarded-Host, Forwarded. Hop-by-hop headers
stripped. Path mode rewrites `Location`, `Set-Cookie` Path, and (streaming, via
`lol_html`) root-absolute URLs in uncompressed HTML.

Env: `PORT`, `RAILGATE_TOKEN` (absent = open mode), `BASE_DOMAIN`,
`RAILWAY_PUBLIC_DOMAIN`, `PROTOCOL`, `RAILGATE_DATA_DIR`/`RAILGATE_DB_PATH`
(SQLite history, same schema as v0.6), `RAILGATE_MAX_BODY_BYTES`,
`RAILGATE_REQUEST_TIMEOUT_MS`, `RAILGATE_FASTPATH` (experimental: bodyless HTTP/1.1 requests bypass the hyper tunnel-side client; default off), `RAILGATE_TCP_PORTS`, `RAILGATE_TCP_HOST`
(public host for tcp addrs), `RAILGATE_CONNECT_ALLOW`, `RAILGATE_TRUSTED_PROXY`
(trust X-Forwarded-For for client IP; default true when `RAILWAY_*` env present),
`RAILGATE_WILDCARD_TLS` (default: false if base domain ends in `.up.railway.app`, else true).

## Plugin protocol (v1)

Plugins are executables named `railgate-<name>`, found in
`$RAILGATE_PLUGIN_DIR`, then `~/.config/railgate/plugins/`, then `PATH`.
The host spawns the plugin per command and speaks **JSON-RPC 2.0, one JSON
object per line**, over the plugin's stdin/stdout. stderr is passed through to
the user's terminal. Plugins never read the TTY; they ask the host to prompt.

Host → plugin requests:

| Method | Params | Result |
|---|---|---|
| `initialize` | `{protocol:1, host_version}` | `{name, version, display_name, capabilities:[...], uri_schemes:[...]}` |
| `auth/login` / `auth/logout` / `auth/whoami` | `{}` | `{account?: string}` |
| `deploy/apply` | `{name?, token, settings?}` | `{relay:{url, base_domain, protocol, wildcard_tls}, provider_ref:{...}}` |
| `deploy/status` | `{provider_ref}` | `{state:"running"\|"deploying"\|"failed"\|"missing", url?, detail?}` |
| `deploy/upgrade` / `deploy/destroy` | `{provider_ref}` | `{}` |
| `domains/add` | `{provider_ref, domain}` | `{domain, records:[{type,name,value}], state}` |
| `domains/status` / `domains/remove` | `{provider_ref}` | `{domain?, state, records?}` |
| `tcp/allocate` | `{provider_ref, internal_port}` | `{public_addr}` |
| `tcp/release` | `{provider_ref, public_addr}` | `{}` |
| `targets/list` | `{provider_ref}` | `{targets:[{name, uri, address}]}` |
| `targets/resolve` | `{provider_ref, uri}` | `{address}` (host:port dialable *from the relay*) |
| `shutdown` | `{}` | `{}` |

Capabilities: `auth`, `deploy`, `domains`, `tcp_endpoints`, `targets`, `dns`.

### DNS plugins (`dns` capability)

Hosting and DNS are separate plugin kinds: a relay on Railway with DNS on
Cloudflare or Namecheap is the common case. First-party DNS plugins:
`railgate-cloudflare` and `railgate-namecheap` (Rust, built on the
`railgate-plugin` SDK).

| Method | Params | Result |
|---|---|---|
| `dns/zones` | `{}` | `{zones:[{id, name}]}` |
| `dns/records/list` | `{zone, name?}` | `{records:[Record]}` |
| `dns/records/upsert` | `{zone, records:[Record]}` | `{records:[Record]}` (create or update by `type`+`name`) |
| `dns/records/delete` | `{zone, records:[{type, name}]}` | `{deleted: n}` |

`Record = {type:"A"|"AAAA"|"CNAME"|"TXT", name, value, ttl?}`; `name` is the
fully-qualified name (e.g. `*.tunnels.example.com`). Upserts only touch the
named records; every other record in the zone is preserved.

The `zone` parameter is the **zone name** (e.g. `example.com`) as returned by
`dns/zones`, not the provider's numeric zone id. Plugins may also accept a
provider zone id for convenience, but the host always sends the name.

Provider notes: Cloudflare records are created **DNS-only** (`proxied:false`),
which Railway custom domains and TCP proxies require. Namecheap's `setHosts`
replaces the entire host list, so the plugin must read (`getHosts`), merge,
and write back, and must refuse to write if the read failed.

`railgate domain add` flow: hosting plugin `domains/add` returns the required
records → if a DNS plugin is configured for the zone (or the user picks one),
the host calls `dns/records/upsert` with them, then polls `domains/status`.
Without a DNS plugin the records are printed, as today.

Plugin → host requests (UI is owned by the host for consistent UX):
`ui/prompt {message, placeholder?, default?, secret?}` → `{value}`,
`ui/confirm {message, default?}` → `{value: bool}`,
`ui/select {message, options:[{value,label,hint?}]}` → `{value}`,
`ui/open_url {url}` → `{}`.
Notifications (no reply): `ui/log {level:"info"|"warn"|"error"|"success", message}`,
`ui/progress {message}` (spinner text), `ui/progress_done {message?, ok}`.

Errors: JSON-RPC error codes `-32601` method not found, `-32001` not
authenticated, `-32002` capability unsupported, `-32000` provider error
(`message` is user-facing).

Provider credentials are owned by the plugin (it stores them where it wants,
e.g. `~/.config/railgate/railway-auth.json`). The core stores only
`provider` + opaque `provider_ref` per relay.

## Config

Global: `~/.config/railgate/config.json` (or `$XDG_CONFIG_HOME/railgate/`), v2 shape:

```json
{ "version": 2, "default_relay": "default",
  "relays": { "default": { "url": "wss://…", "token": "…", "base_domain": "…",
                           "provider": "railway", "provider_ref": { … } } } }
```

The v0.6 shape (`relayUrl`, `token`, `railway: {…}`) is migrated on read.
Project file `railgate.yml` declares tunnels (`expose`/`connect`) for `railgate up`.

## CLI surface

```
railgate serve                       run a relay (env-configured)
railgate http <port> [-s name] [-f] [--inspect[=addr]]  expose local HTTP
railgate tcp <port> [--remote-port]  expose local TCP
railgate connect <target> -l <addr>  reach a target from the relay's network
railgate proxy [--socks5 addr] [--http addr]  local SOCKS5/HTTP egress proxy
railgate up [-c railgate.yml]        run all tunnels from a project file
railgate setup [--provider railway | --manual]
railgate status [-r url] [--relay-name name]  relay health + active tunnels
railgate auth login|logout|whoami <plugin>    manage provider credentials
railgate plugin list|install|path
railgate domain add|status|remove    (delegates to the relay's provider plugin)
railgate reset
```
