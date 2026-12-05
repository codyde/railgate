# Migrating from railgate v0.6 (Node) to v2

v0.6 is the Node relay + `npx railgate` CLI. v2 is a Rust workspace producing
one `railgate` binary (relay and client) plus plugin binaries. The two wire
protocols and config formats are related, but not identical.

> **Alpha.** The v2 npm wrapper and platform packages are prepared but not
> published. `npm install -g railgate` still installs v0.6. Build v2 from source
> or use a `rust-v*` release artifact when one is published.

## Compatibility at a glance

| Direction | Works? | Notes |
|---|---|---|
| v0.6 Node client → v2 Rust relay | **Yes** | The v2 relay serves the legacy protocol v2 WebSocket at `/_tunnel/connect`. |
| v2 Rust client → v0.6 Node relay | **No** | The v2 client only opens protocol v3 at `/_railgate/v3/connect`. `setup --manual` treats a protocol-2 relay as an error and only saves it if you explicitly confirm; tunnel commands will not work against it. |
| v0.6 config file → v2 CLI | **Yes, on read** | Migrated in memory; see below. |
| v2 config file → v0.6 CLI | **No** | v0.6 only understands the flat `relayUrl` shape. Pass `--relay`/`--token` or environment variables instead. |
| v0.6 `setup` → v2 relay | **No** | v0.6 setup deploys the Node relay template (port 8080), not the v2 Rust image. Use v2 `railgate setup`. |

## Config migration

The v2 CLI reads `~/.config/railgate/config.json` (or
`$XDG_CONFIG_HOME/railgate/config.json`) and accepts both shapes.

v0.6 shape:

```json
{
  "relayUrl": "wss://relay.example.com",
  "token": "rg_…",
  "baseDomain": "relay.example.com",
  "protocol": "https",
  "protocolVersion": 2,
  "railway": { "projectId": "…", "environmentId": "…", "serviceId": "…", "serviceDomain": "…" },
  "customDomain": { "domain": "*.tunnels.example.com", "baseDomain": "tunnels.example.com", "finalized": true }
}
```

is read as:

```json
{
  "version": 2,
  "default_relay": "default",
  "relays": {
    "default": {
      "url": "wss://relay.example.com",
      "token": "rg_…",
      "base_domain": "relay.example.com",
      "protocol": "https",
      "protocol_version": 2,
      "provider": "railway",
      "provider_ref": { "projectId": "…", "environmentId": "…", "serviceId": "…", "serviceDomain": "…" }
    }
  },
  "legacy": {
    "customDomain": { "domain": "*.tunnels.example.com", "baseDomain": "tunnels.example.com", "finalized": true }
  }
}
```

Details:

- The old `railway` object becomes `provider: "railway"` plus an opaque
  `provider_ref`. If the v2 Railway plugin is installed, provider-backed
  commands (`domain`, provider `connect` URIs) can use that ref.
- `customDomain` has no v2 equivalent yet. It is preserved under `legacy` so
  data is not lost, but v2 `domain status` asks the hosting plugin rather than
  reading it.
- Any unknown top-level or relay field is preserved (`legacy` / per-relay
  `extra`) and written back, so a newer CLI's data is not dropped.
- The migration happens **when the file is read**. Tunnel commands do not write
  the config; `railgate setup` (or another command that saves) writes the v2
  shape, with mode `0600` and the config directory at `0700`.
- A missing config file is an empty config, not an error.

Back up the file before upgrading:

```sh
cp ~/.config/railgate/config.json ~/.config/railgate/config.json.v06.bak
```

After installing v2, `railgate status` reads the migrated config without
changing it. To persist the v2 shape, re-run `railgate setup --manual` (same
URL/token) or `railgate setup --provider railway`. Move the backup somewhere
safe once you are happy.

## Using the v0.6 CLI with a v2 relay

The v0.6 client stores `relayUrl` and appends `/_tunnel/connect`; the v2 relay
accepts that path. Because the v0.6 CLI cannot parse the v2 config shape, point
it at the relay explicitly:

```sh
npx railgate http 3000 \
  --relay wss://relay.example.com \
  --token "$RAILGATE_TOKEN"
```

or with environment variables:

```sh
export RAILGATE_RELAY_URL=wss://relay.example.com
export RAILGATE_TOKEN=rg_…
npx railgate http 3000
```

Use a `ws(s)://` URL for the v0.6 `--relay` flag; it does not normalize
`https://` or a bare host. The v0.6 `domain` commands talk to the old Railway
implementation inside that CLI, not the v2 plugin.

## What changed

- **One binary.** `railgate serve` runs the relay; `http`, `tcp`, `connect`,
  `up`, `setup`, `status`, `domain`, `plugin` and `reset` are client/admin
  commands in the same binary. A client-only build is possible with
  `--no-default-features`.
- **Protocol v3 for v2 clients.** One WebSocket per session, yamux
  multiplexing, per-stream flow control, HTTP and TCP tunnels plus reverse
  `connect` on one data plane. The relay still runs its separate protocol-v2
  implementation for old clients.
- **Plugins.** Hosting is no longer baked into the CLI. Railway is
  `railgate-railway`; Cloudflare and Namecheap are separate DNS plugins.
  Discovery, the JSON-RPC protocol and the SDK are covered in
  [PLUGINS.md](PLUGINS.md).
- **New commands.** `tcp`, `connect`, `up`, `status` and `plugin` did not exist
  in the v0.6 CLI. `railgate serve` lets the same binary be the relay.
- **Setup options.** `railgate setup` defaults to the Railway provider and adds
  `--provider <name>` and `--name <entry>` (the global `--relay-name` works as
  an alias). `--manual` still takes a URL and token. There is no `--browser`
  flag in v2.
- **Domain options.** `railgate domain add` accepts a bare or wildcard domain
  and has `--dns cloudflare|namecheap` to apply records automatically. v0.6 had
  no DNS-plugin option.
- **Config shape.** Named relays under `relays`, `default_relay`, and
  `provider`/`provider_ref` replace the single flat relay plus `railway`
  object. `--relay-name` selects a named relay; `-r`/`-t` and
  `RAILGATE_RELAY_URL`/`RAILGATE_TOKEN` still override.
- **Paths and TLS.** The relay still does not terminate TLS; `PROTOCOL` and
  `RAILGATE_WILDCARD_TLS` control advertised URLs. Path mode
  (`/_t/<name>/`) rewrites redirects, cookies and streaming HTML; subdomain
  mode needs wildcard DNS and a wildcard certificate. See
  [SELF-HOSTING.md](SELF-HOSTING.md#wildcard-tls-and-path-mode).
- **TCP and connect are relay-configured.** TCP needs `RAILGATE_TCP_PORTS`;
  `connect` needs `RAILGATE_CONNECT_ALLOW` and is disabled by default. These are
  deliberate security defaults, not regressions.

## What is not released yet

- **npm.** The wrapper (`railgate@2.0.0-alpha.0`) and the five platform
  packages are staged by `packaging/npm/build.mjs`, but the publish step in
  `.github/workflows/release-v2.yml` is disabled. `npm install railgate` still
  gives v0.6.
- **Binaries and images.** The Rust release workflow is keyed to `rust-v*` tags,
  creates a **draft** GitHub release, and is documented in
  [RELEASING.md](RELEASING.md). It has not run against a real tag. When cut, it
  publishes `ghcr.io/codyde/railgate-relay:<version>` and `:v2` (no `:latest`);
  until then, build `Dockerfile.relay` locally.
- **Platform coverage.** Release targets include Linux musl, macOS and Windows,
  but only local Linux builds were exercised during the alpha. The bundled
  Railway plugin is a Node shebang executable; Windows plugin spawning needs a
  shim and was not tested.
- **Stability.** Command flags, the plugin protocol and the config shape may
  still change before a stable v2. Pin a `rust-v*` artifact rather than
  tracking `main` on production relays.

## Suggested upgrade path

1. Back up the v0.6 config and note the deployed relay's URL/token.
2. Build/install the v2 binary and, if you use Railway, the
   `railgate-railway` plugin (see [GETTING-STARTED.md](GETTING-STARTED.md)).
3. Run `railgate status` to confirm the migrated config reaches the relay.
4. For a v2 relay, run `railgate setup --provider railway` (or
   `--manual` against an existing v2 relay) to persist the v2 config and
   refresh `provider_ref`.
5. Move tunnels to v2 commands or a `railgate.yml` + `railgate up`.
6. Keep the old npm CLI only as a protocol-v2 client against the new relay; do
   not expect it to read the new config or deploy a v2 relay.
