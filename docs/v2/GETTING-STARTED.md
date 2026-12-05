# Getting started with railgate v2

railgate v2 is the Rust rewrite of railgate: one `railgate` binary that can run
a relay (`railgate serve`) or act as a tunnel client (`railgate http`, `tcp`,
`connect`, `up`). Hosting providers such as Railway and DNS providers such as
Cloudflare and Namecheap are plugins.

> **Alpha.** This is the `0.7.0-alpha.1` Rust binary. The npm wrapper for v2 is
> prepared but **not published yet** — `npm install -g railgate` still installs
> the v0.6 Node CLI. Build v2 from source for now.

## Install from source

Prerequisites:

- Rust 1.80 or newer (the workspace's `rust-version`).
- Node.js 20 or newer only if you want to use the bundled Railway plugin.

From a checkout of the repository:

```sh
cargo build --release -p railgate
./target/release/railgate --version
# railgate 0.7.0-alpha.1
```

To put it on your `PATH`:

```sh
cargo install --path crates/railgate --locked
```

`railgate serve` is compiled in by default (the `relay` feature). A
client-only binary can be built with `--no-default-features`; in that build
`railgate serve` prints a stub instead of starting a relay.

The DNS plugins are separate binaries:

```sh
cargo build --release -p railgate-cloudflare -p railgate-namecheap
```

## Configure a relay

### Deploy a Railway relay with the plugin

The Railway plugin ships in this repository as a Node executable. Build it and
place it where the CLI discovers plugins:

```sh
npm ci
npm run build --workspace @railgate/railway
mkdir -p ~/.config/railgate/plugins
ln -sf "$PWD/plugins/railway/dist/railgate-railway" \
  ~/.config/railgate/plugins/railgate-railway
```

Then:

```sh
railgate setup
```

`railgate setup` defaults to the `railway` hosting provider. It generates a
relay token, opens the Railway OAuth flow if you are not already authenticated,
deploys the relay (with a `/data` volume), waits for `/_railgate/whoami` to
answer, and saves the relay to `~/.config/railgate/config.json`. The token is
shown once and acts as a password: anyone with it can register tunnels.

Choose a provider or a named config entry explicitly:

```sh
railgate setup --provider railway
railgate setup --provider railway --name work
railgate setup --provider railway --relay-name work   # alias for --name
```

`--name` (or the global `--relay-name`) is useful when you keep several
relays; select one later with the same global `--relay-name <name>` flag.

### Connect to an existing relay manually

```sh
railgate setup --manual
```

You are prompted for the relay URL (for example `https://relay.example.com`
or `http://localhost:3000`) and the token. Leave the token empty only if the
relay runs in open mode. The CLI verifies `/_railgate/whoami` before saving.
A protocol-2 (v0.6 Node) relay is an error, not a warning: the v2 client only
speaks protocol 3, so tunnel commands cannot work against it. Setup prints:

> This relay runs railgate v0.6 (protocol 2). The v2 CLI needs a v2 relay —
> upgrade the relay (see docs/v2/MIGRATING.md) or keep using `npx railgate@0.6`.

It only saves the config if you explicitly confirm “Save this legacy relay
anyway?”; the default is to leave the config untouched.

A manual relay has no hosting provider attached, so `railgate domain` and
`railgate connect railway://...` are unavailable. Bind custom domains in your
hosting provider and set the relay's `BASE_DOMAIN` instead (see
[SELF-HOSTING.md](SELF-HOSTING.md)).

### Relay selection and overrides

For every client command, the relay is resolved in this order:

1. `-r/--relay <URL>` and `-t/--token <TOKEN>` flags
2. `RAILGATE_RELAY_URL` and `RAILGATE_TOKEN`
3. the selected entry in `~/.config/railgate/config.json`

`--relay-name <name>` selects a named entry. A URL may be `http(s)://`,
`ws(s)://`, a bare host, or include a path; it is normalized to the relay
origin.

## Expose an HTTP server

With a local app on port 3000:

```sh
railgate http 3000
```

The relay registers either `https://<random-name>.<base-domain>` or, when the
base domain is not covered by a wildcard certificate, a path URL such as
`https://<base-domain>/_t/<random-name>/`. The CLI prints what it got.

Common options:

```sh
railgate http 3000 -s my-app          # request a specific subdomain
railgate http 3000 -s my-app --force  # take it from another live tunnel
railgate http localhost:8080          # explicit local address
railgate http 3000 --host-header localhost:3000
railgate http 3000 --basic-auth user:pass
railgate http 3000 --allow-ip 203.0.113.0/24 --allow-ip 10.0.0.0/8
```

`--host-header` sets the `Host` header the relay sends to your local server;
the original visitor host remains available in `X-Forwarded-Host`. `--force`
only affects a live conflicting tunnel; the displaced client receives a
notice.

`--basic-auth` requires visitors to supply HTTP basic credentials (401 with
`WWW-Authenticate` otherwise). `--allow-ip` is repeatable and accepts IP
addresses or CIDRs; disallowed visitors get 403. The relay decides the visitor
IP using the same trusted-proxy rules as `X-Forwarded-For`; on a relay behind a
proxy set `RAILGATE_TRUSTED_PROXY=true` (the default when `RAILWAY_*` is
present).

### Inspect and replay requests

```sh
railgate http 3000 --inspect                 # http://127.0.0.1:4040
railgate http 3000 --inspect=0.0.0.0:4040    # share on your LAN (be careful)
```

The inspector is a local dashboard served by the client. It observes HTTP/1.1
bytes without delaying or changing the tunnel, keeps the last 500
request/response pairs with 64 KiB body previews, and supports replaying a
captured request directly to your local server. The tunnel panel prints the
inspector URL. In `railgate.yml`, set `inspect: true` on an HTTP tunnel; all
inspected tunnels in one `up` share `http://127.0.0.1:4040`. The inspector has
no authentication, so do not bind it to a public interface.

## Expose a TCP service

```sh
railgate tcp 5432
railgate tcp 5432 --remote-port 20001
railgate tcp 5432 --allow-ip 203.0.113.0/24
```

`--allow-ip` (repeatable) drops connections from IPs outside the listed
CIDRs before they reach the tunnel.

The relay must be configured with a public port range, for example
`RAILGATE_TCP_PORTS=20000-20100`. Without it, the relay rejects the tunnel with
“TCP tunnels are disabled on this relay (set RAILGATE_TCP_PORTS)”. The CLI
prints an address like `tcp://relay.example.com:20001`.

`--remote-port` is a preference, not a guarantee: it must be inside the relay's
range and currently free. If you run the relay in Docker, publish the same
range (`-p 20000-20100:20000-20100`). On Railway, create a TCP proxy for the
port yourself; the bundled plugin implements `tcp/allocate`, but the current
CLI does not call it.

## Reach a private service with `connect`

`railgate connect` opens a local listener and forwards each connection through
the relay to a target reachable **from the relay's network**:

```sh
railgate connect railway://postgres:5432 -l 127.0.0.1:5432
```

Then connect any local client to `127.0.0.1:5432` as if the database were local.
The local listener must be given with `-l/--listen`; a bare port
(`-l 5432`) and `localhost:5432` bind to `127.0.0.1`.

Accepted targets:

| Target | Meaning |
|---|---|
| `host:port` | The relay dials this address directly. |
| `tcp://host:port` | Same as `host:port`. |
| `railway://service:port` | Resolved by the Railway plugin, e.g. `railway://postgres:5432`. |
| `railway://project/env/service:port` | Fully qualified Railway target. |

Provider URIs need a relay configured by `railgate setup --provider railway`
(so the config has a provider and `provider_ref`); `setup --manual` relays
cannot resolve them. A direct target works with any relay.

The relay only permits targets matching `RAILGATE_CONNECT_ALLOW`; an empty
allow-list disables `connect` entirely. Ask the relay operator to include the
hosts you need, for example `*.railway.internal:*`. See
[SELF-HOSTING.md](SELF-HOSTING.md#connect-allowlist) for the glob rules.

Listening on `0.0.0.0` or `::` exposes the forwarded service to your LAN. Use
`127.0.0.1` unless you intend that.

## Run a project file with `railgate up`

`railgate up` runs a set of tunnels from `railgate.yml` (override with
`-c/--config`):

```yaml
relay: default

tunnels:
  web:
    expose: "http://localhost:3000"
    subdomain: app
    host_header: localhost:3000
    basic_auth: user:pass
    allow_ips: ["203.0.113.0/24"]

  api:
    expose: "https://localhost:8080"
    subdomain: api

  db:
    expose: "tcp://localhost:5432"
    remote_port: 20001
    allow_ips: ["10.0.0.0/8"]

  private-api:
    connect: "railway://api:8080"
    listen: "127.0.0.1:18080"
```

Then:

```sh
railgate up
railgate up -c examples/railgate.yml
railgate up --relay-name work
```

Entry fields:

| Field | Applies to | Notes |
|---|---|---|
| `expose` | HTTP/TCP | `http://host:port`, `https://host:port` or `tcp://host:port`. Exactly one of `expose` or `connect`. |
| `connect` | connect | Provider URI or `host:port`. |
| `listen` | connect | Required local listener, e.g. `127.0.0.1:5432`. |
| `subdomain` | HTTP only | Requested public name. |
| `host_header` | HTTP only | `Host` header sent to the local server. |
| `remote_port` | TCP only | Preferred public port. |
| `basic_auth` | HTTP only | Require `user:password` basic auth from visitors. |
| `allow_ips` | HTTP/TCP | Visitor IP/CIDR allowlist. |

Unknown fields are rejected, as is mixing fields that do not apply (for
example `remote_port` on an HTTP tunnel, or `subdomain` on `connect`). Requested
subdomains are lowercased and sanitized by the relay. A complete, validated
example lives at [`examples/railgate.yml`](../../examples/railgate.yml).

`up` runs everything from one command, prints one combined panel, and prefixes
log lines with the tunnel name. Press Ctrl+C for a summary.

## Check the relay

```sh
railgate status
railgate status --relay-name work
```

`status` checks every configured relay (or the named one) through
`/_railgate/whoami`, prints the relay version, protocol, auth mode and active
tunnels, and exits non-zero if any checked relay is unreachable. A relay older
than the CLI is flagged with the `railgate upgrade --relays` command. Use
`--relay-name` to select a saved relay, or `-r <url>` to check an ad-hoc relay
instead of the configured ones; `-t <token>` overrides its token. `-t` without
`-r` is ignored because `status` only reads tokens from the config for saved
relays.

## Upgrade railgate

All v2 components share one version. `railgate upgrade` resolves the newest
release from GitHub (or `RAILGATE_RELEASES_URL`), reads `manifest.json`,
verifies SHA-256 checksums and upgrades in order: CLI, installed plugins, then
relays.

```sh
railgate upgrade --check        # table; exits 10 if anything is upgradable
railgate upgrade                # all three steps
railgate upgrade --pre          # include prereleases
railgate upgrade --version 0.8.0
railgate upgrade --cli
railgate upgrade --plugins
railgate upgrade --relays --relay-name work --yes
```

The CLI replaces itself atomically when installed directly. If it lives under
`node_modules` or `~/.cargo/bin`, the command prints `npm i -g …` /
`cargo install …` instead. Plugins installed through `railgate plugin install`
are tracked in `~/.config/railgate/plugins/installed.json`; release-sourced
plugins (including `railgate-railway`) are replaced, while path/URL installs
are listed and left alone. Provider-managed relays call the hosting plugin's
`deploy/upgrade` with the release image; self-hosted relays print `docker
pull` and systemd steps. Relay upgrades ask for confirmation unless `--yes`.
Interactive commands also show a cached, non-blocking update notice (disable
with `RAILGATE_NO_UPDATE_CHECK=1`).

`railgate plugin install` accepts local executables, URLs and versioned release
asset names such as `railgate-railway-0.7.0-alpha.2.js`; it installs them as
`railgate-<name>` and records the version/source/hash for `upgrade`.

## Use the relay as a forward proxy

```sh
railgate proxy                                # SOCKS5 on 127.0.0.1:1080
railgate proxy --http 127.0.0.1:8080         # add HTTP proxy on :8080
railgate proxy --socks5 127.0.0.1:1080 \
  --http 127.0.0.1:8080 --proxy-auth user:pass
```

`railgate proxy` accepts SOCKS5 CONNECT (IPv4, IPv6 and domain names) and
HTTP `CONNECT` / absolute-form `http://` requests. It opens
`Connect` streams on one shared relay session, so the relay's
`RAILGATE_CONNECT_ALLOW` and any scoped token's `connect_allow` decide what is
reachable. Denied targets get SOCKS reply `0x02` (HTTP 403); unreachable
targets get `0x04` (HTTP 502).

Listeners bind loopback by default. A non-loopback address is refused unless
you pass `--allow-lan`, which prints a warning. **This is an egress proxy into
your relay's network**: anyone who can reach the listener can use that access.
Keep it loopback-only and use a scoped relay token restricted to the targets
you mean to expose. In `railgate.yml`, add a top-level `proxy:` block (same
fields, `auth:` instead of `--proxy-auth`); `up` runs it alongside the tunnels.

## Bind a custom wildcard domain

Custom domains require a relay deployed through a hosting provider plugin, so
the plugin can register the domain and the relay can be redeployed with the new
`BASE_DOMAIN`.

Cloudflare:

```sh
railgate domain add '*.tunnels.example.com' --dns cloudflare
```

Namecheap:

```sh
railgate domain add '*.tunnels.example.com' --dns namecheap
```

The domain argument may be bare (`tunnels.example.com`); railgate registers it
as a wildcard and says so. With `--dns`, the CLI finds a DNS zone that covers
the domain, upserts the records the hosting plugin requires, then polls the
hosting plugin until the domain is active (up to 10 minutes; Ctrl+C is safe).
Without `--dns` (or if you decline the DNS-plugin prompt), it prints the
records to add manually.

```sh
railgate domain status
railgate domain remove
```

The DNS plugins authenticate lazily the first time they are used: they prompt
for credentials and store them with mode `0600`. You can also run
`railgate auth login cloudflare` or `railgate auth login namecheap` explicitly;
`railgate auth whoami <plugin>` shows the stored account and
`railgate auth logout <plugin>` removes it. Cloudflare tokens need
`Zone:Read` + `DNS:Edit`; Namecheap needs API access enabled and your public
IPv4 whitelisted. Details and safety notes are in [PLUGINS.md](PLUGINS.md).

## Next steps

- [SELF-HOSTING.md](SELF-HOSTING.md) — run `railgate serve`, Docker, systemd,
  environment variables, TCP ports, `connect` security and TLS.
- [PLUGINS.md](PLUGINS.md) — provider/DNS plugins, Railway, Cloudflare,
  Namecheap, and writing your own plugin.
- [MIGRATING.md](MIGRATING.md) — moving from the v0.6 Node CLI.
