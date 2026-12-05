# Self-hosting a railgate v2 relay

`railgate serve` is a single, statically linkable binary. It reads all relay
settings from environment variables, serves plain HTTP on `0.0.0.0:$PORT`, and
has no database server dependency: tunnel history is SQLite (or in-memory).

This page assumes you have built the binary as described in
[GETTING-STARTED.md](GETTING-STARTED.md).

## Run it directly

```sh
export RAILGATE_TOKEN="$(openssl rand -hex 32)"
export BASE_DOMAIN="relay.example.com"
export PROTOCOL="https"
export RAILGATE_DATA_DIR="$HOME/.local/share/railgate"

railgate serve
```

`serve` binds `0.0.0.0:$PORT` (default `3000`). It stops cleanly on Ctrl+C or
SIGTERM and drains in-flight requests for up to five seconds.

If `RAILGATE_TOKEN` is unset or empty, the relay runs in **open mode**: anyone
who can reach it can register tunnels. Only do that on a trusted local network.

### Scoped tokens

For teams, set `RAILGATE_TOKENS_FILE` to a JSON file of scoped tokens instead
of (or alongside) one all-powerful `RAILGATE_TOKEN`:

```json
[
  {"name": "ci", "token": "ci-secret",
   "scopes": ["http"], "names": ["ci-*"]},
  {"name": "ops", "token_sha256": "<64 hex chars>",
   "scopes": ["http", "tcp", "connect"],
   "names": ["ops-*"], "connect_allow": ["*.railway.internal:5432"]}
]
```

- `scopes` is any of `http`, `tcp`, `connect`.
- `names` are globs for the public name. If omitted, any name is allowed. If a
  client requests no name, the relay generates one matching the globs, or
  rejects the registration when that is impossible.
- `connect_allow` narrows the relay's `RAILGATE_CONNECT_ALLOW`; a target must
  match both. Omit it to inherit the relay list.
- Use `token_sha256` (hex SHA-256 of the token) for production. `token` plain
  text is accepted for convenience.
- `RAILGATE_TOKEN` remains an all-scopes token named `default`. The tunnel API
  reports each tunnel's token `name`, never the token.

The file is read at startup; restart the relay to change it. An unreadable or
invalid file aborts startup.

## Run it in Docker

The repository's `Dockerfile.relay` builds a static musl binary into
`gcr.io/distroless/static-debian12:nonroot`. It sets `RAILGATE_DATA_DIR=/data`,
`PORT=3000`, and the entrypoint `/railgate serve`.

```sh
docker build -f Dockerfile.relay -t railgate-relay:dev .
docker run --rm \
  -p 3000:3000 \
  -e RAILGATE_TOKEN="$(openssl rand -hex 32)" \
  -e BASE_DOMAIN=localhost:3000 \
  -v "$PWD/data:/data" \
  railgate-relay:dev
```

For TCP tunnels, publish the same range the relay is told to use:

```sh
docker run --rm \
  -p 3000:3000 -p 20000-20100:20000-20100 \
  -e RAILGATE_TOKEN=... \
  -e BASE_DOMAIN=relay.example.com \
  -e PROTOCOL=https \
  -e RAILGATE_TCP_PORTS=20000-20100 \
  -e RAILGATE_TCP_HOST=relay.example.com \
  -v "$PWD/data:/data" \
  railgate-relay:dev
```

The multi-arch release workflow publishes
`ghcr.io/codyde/railgate-relay:<version>` and `:v2` (no `:latest` yet). Until
the first `rust-v*` release is cut, build locally with the commands above.

## Run it under systemd

```ini
# /etc/systemd/system/railgate.service
[Unit]
Description=railgate relay
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=railgate
Group=railgate
ExecStart=/usr/local/bin/railgate serve
EnvironmentFile=/etc/railgate/relay.env
Environment=RAILGATE_DATA_DIR=/var/lib/railgate
StateDirectory=railgate
Restart=on-failure
RestartSec=2
NoNewPrivileges=true
PrivateTmp=true
ProtectSystem=strict
ProtectHome=true

[Install]
WantedBy=multi-user.target
```

`/etc/railgate/relay.env` is a plain `KEY=value` file, for example:

```sh
PORT=3000
BASE_DOMAIN=relay.example.com
PROTOCOL=https
RAILGATE_TOKEN=replace-with-a-long-random-token
# Add this only if a trusted reverse proxy is the sole route to the relay:
# RAILGATE_TRUSTED_PROXY=true
```

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now railgate
```

`StateDirectory=railgate` creates `/var/lib/railgate` with the service user's
ownership; `RAILGATE_DATA_DIR` points SQLite there. Without a data directory
or `RAILGATE_DB_PATH`, tunnel history is in-memory and lost on restart.

## TLS and reverse proxies

**The relay binary does not terminate TLS.** It serves HTTP/1.1 (including
WebSocket upgrades) on `PORT`. `PROTOCOL` and `RAILGATE_WILDCARD_TLS` only
control the URLs the relay advertises and prefers; they do not create a TLS
listener or obtain certificates.

For public HTTPS, put a TLS-terminating reverse proxy or load balancer in
front, with WebSocket upgrades enabled:

```nginx
location / {
    proxy_pass http://127.0.0.1:3000;
    proxy_http_version 1.1;
    proxy_set_header Host $host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto $scheme;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
}
```

Set `PROTOCOL=https` and `BASE_DOMAIN` to the public host the proxy serves. If
the proxy is the only thing that can reach the relay, set
`RAILGATE_TRUSTED_PROXY=true` so visitor IPs come from the first
`X-Forwarded-For` entry. If clients can reach the relay directly, leave it
false: otherwise they can spoof their source address.

For per-tunnel subdomains (`https://name.example.com`), the proxy must accept a
wildcard hostname and present a certificate covering it (`*.tunnels.example.com`
or equivalent). That is a proxy/ACME concern, not something `railgate serve`
manages.

## Environment reference

These are read by `RelayConfig::from_env()` at startup. Boolean values accept
`1/true/yes/on` and `0/false/no/off`; any other value is treated as unset.

| Variable | Default | Purpose |
|---|---|---|
| `PORT` | `3000` | HTTP listen port. `serve` always binds `0.0.0.0`. Invalid values abort startup. |
| `RAILGATE_TOKEN` | unset (open mode) | Shared all-scopes bearer token for tunnel registration, `whoami`, the tunnels API and `connect`. Empty means open mode unless scoped tokens are configured. |
| `RAILGATE_TOKENS_FILE` | unset | JSON file of scoped tokens (see “Scoped tokens”). Read at startup. |
| `RAILGATE_PEERS` | empty | Comma-separated peer base URLs, e.g. `http://10.0.0.2:3000,http://10.0.0.3:3000`. |
| `RAILGATE_PEERS_DNS` | unset | `hostname:port` re-resolved every 10 seconds; all A/AAAA records become peers (Railway private DNS). |
| `RAILGATE_PEER_SECRET` | unset | Required when peers are configured. Authenticates peer-to-peer owner/evict/tunnels calls. |
| `RAILGATE_SELF_ADDR` | unset | This replica's base URL, used to exclude itself from a static peer list. Self responses are also recognized by a random instance id. |
| `RAILGATE_METRICS_PUBLIC` | `false` | Set to `1`/`true` to serve `/_railgate/metrics` without a bearer token. |
| `RAILGATE_ACCESS_LOG` | unset | Set to `json` to print one JSON access-log line per completed HTTP exchange to stdout. |
| `RAILGATE_TLS_CERT` / `RAILGATE_TLS_KEY` | unset | PEM certificate chain and private key. Serving TLS implies HTTPS URLs and checks whether the cert covers `*.<BASE_DOMAIN>`. |
| `RAILGATE_HTTP_REDIRECT_PORT` | unset | Extra plain-HTTP listener that answers 301 to the HTTPS port. Only active with TLS. |
| `RAILGATE_ACME` | unset | `dns:<plugin>` to order/renew `<base>` + `*.<base>` via that DNS plugin (e.g. `dns:cloudflare`). Exclusive with static certs. |
| `RAILGATE_ACME_EMAIL` | unset | ACME account contact. |
| `RAILGATE_ACME_DIRECTORY` | Let's Encrypt production | ACME directory URL. Use `https://acme-staging-v02.api.letsencrypt.org/directory` while testing. |
| `RAILGATE_ACME_PROPAGATION_TIMEOUT_SECS` | `120` | DNS TXT propagation budget; `0` skips the public-DNS poll (test/custom DNS only). |
| `RAILGATE_ACME_CA_FILE` | unset | Extra CA PEM for the ACME directory (Pebble/private CA testing only). |
| `BASE_DOMAIN` | `RAILWAY_PUBLIC_DOMAIN`, else `localhost:<PORT>` | Public host suffix for tunnel URLs, e.g. `tunnels.example.com`. A port is allowed for local use. |
| `RAILWAY_PUBLIC_DOMAIN` | unset | Fallback for `BASE_DOMAIN`. Railway sets this automatically. |
| `PROTOCOL` | `http`; `https` when `BASE_DOMAIN` or `RAILWAY_PUBLIC_DOMAIN` is set | Scheme used in advertised tunnel URLs. Only `http` and `https` are recognized; this does not enable TLS. |
| `RAILGATE_MAX_BODY_BYTES` | `104857600` (100 MiB) | Reject inbound request bodies larger than this. |
| `RAILGATE_REQUEST_TIMEOUT_MS` | `30000` | Time-to-first-byte budget for forwarding a request to the local service. |
| `RAILGATE_DATA_DIR` | unset | Directory for `railgate.sqlite`. Unset means in-memory history. |
| `RAILGATE_DB_PATH` | unset | Exact SQLite file path; wins over `RAILGATE_DATA_DIR`. `:memory:` forces in-memory. |
| `RAILGATE_TCP_PORTS` | unset (disabled) | Public TCP port or inclusive range, e.g. `20001` or `20000-20100`. |
| `RAILGATE_TCP_HOST` | host part of `BASE_DOMAIN` | Host shown in `tcp://host:port` addresses. Use the public hostname or IP. |
| `RAILGATE_CONNECT_ALLOW` | empty (disabled) | Comma-separated `host:port` globs allowed for `connect`. |
| `RAILGATE_TRUSTED_PROXY` | `true` when any `RAILWAY_*` variable is present, else `false` | Trust the first `X-Forwarded-For` entry as the visitor IP. |
| `RAILGATE_WILDCARD_TLS` | `false` when the base-domain host ends in `.up.railway.app`, else `true` | Whether `<name>.<base_domain>` is covered by a TLS certificate. Controls which URL the client shows first. |

The relay version reported by `/_railgate/whoami` comes from the binary itself.

If the SQLite file cannot be opened, the relay still starts and falls back to
in-memory history, matching the v0.6 Node relay.

## TCP port ranges

TCP tunnels use additional public ports beyond the HTTP listener.
`RAILGATE_TCP_PORTS` accepts one port (`20001`) or an inclusive range
(`20000-20100`). On registration the relay:

1. If the client requested `--remote-port`, binds it only when it is inside the
   range and free; otherwise registration fails with “Port N is unavailable”.
2. With no requested port, scans the range and binds the first free port.

If no port in the range can be bound, the client is told the range is
exhausted. Tunnel ports are bound on `0.0.0.0`, like the HTTP listener, so they
are public as soon as the firewall/NAT allows them. Expose the range through
your firewall, NAT, container publishing, or hosting provider's TCP proxy.
`RAILGATE_TCP_HOST` is only the hostname printed to clients; it does not create
the mapping.

## Connect allowlist

`connect` lets an authenticated client ask the relay to dial a target from the
relay's network. It is disabled unless `RAILGATE_CONNECT_ALLOW` is non-empty.
The value is a comma-separated list of `HOST:PORT` globs, matched
case-insensitively:

```sh
RAILGATE_CONNECT_ALLOW='*.railway.internal:*,postgres.example.net:5432'
```

Glob rules:

- `*` and `?` match within one host label or within the port.
- A `*` host label never crosses a dot: `*.railway.internal:*` matches
  `postgres.railway.internal:5432`, but not `evil.com:5432` and not
  `x.railway.internal.evil.com:1`.
- IPv6 targets use `[addr]:port`.

The allow-list is the security boundary — treat it as such. A caller must hold
a token with the `connect` scope, and a scoped token's `connect_allow` further
narrows this list. `connect` traffic bypasses the HTTP request path (no body
limits, no HTTP request timeout; the relay still applies a 10-second dial
timeout). Keep the patterns narrow, do not enable it on a relay in open mode,
and rotate tokens if they leak.

## VPS + Cloudflare in 5 minutes

A self-hosted relay can terminate TLS itself, including a wildcard certificate
for `*.<BASE_DOMAIN>`. Wildcards require ACME **DNS-01**, which the relay
answers through the same DNS plugin protocol as `railgate domain add`.

1. Create a Cloudflare API token with **Zone → DNS → Edit** for the zone, and
   install the plugin binary as `railgate-cloudflare` somewhere on `PATH` (or
   in `$RAILGATE_PLUGIN_DIR`).
2. Point a wildcard at the VPS (`*.tunnels.example.com` and the apex, or use
   Cloudflare's proxy off / DNS-only), then start:

```sh
export PORT=443
export BASE_DOMAIN=tunnels.example.com
export PROTOCOL=https
export RAILGATE_DATA_DIR=/var/lib/railgate
export RAILGATE_ACME=dns:cloudflare
export RAILGATE_ACME_EMAIL=you@example.com
export CLOUDFLARE_API_TOKEN=...          # inherited by the plugin

railgate serve
```

On first start the relay creates an ACME account, orders `tunnels.example.com`
and `*.tunnels.example.com`, upserts `_acme-challenge.tunnels.example.com`
TXT records via `railgate-cloudflare`, waits for DNS propagation, finalizes,
writes `cert.pem`/`key.pem` under `$RAILGATE_DATA_DIR/acme`, deletes the TXT
records, and starts serving HTTPS (ALPN `http/1.1`). Certificates renew
automatically every 12 h check when under 30 days remain; the TLS config is
hot-swapped without dropping connections.

Test against staging first:

```sh
export RAILGATE_ACME_DIRECTORY=https://acme-staging-v02.api.letsencrypt.org/directory
```

Static certificates work too:

```sh
export RAILGATE_TLS_CERT=/etc/railgate/fullchain.pem
export RAILGATE_TLS_KEY=/etc/railgate/privkey.pem
export RAILGATE_HTTP_REDIRECT_PORT=80   # optional 301 listener
```

Certificate files are re-read when their mtime changes (checked every 5 s).
Clients that need to trust a private/self-signed CA can set
`RAILGATE_CA_FILE=/path/to/ca.pem` for `railgate http`/`tcp`/`connect`.

### Running the Pebble ACME test locally

`cargo test -p railgate-relay --test acme_pebble` prints a `SKIPPED:` line and
returns success unless `RAILGATE_PEBBLE_DIR` is set. To exercise the real
order/issuance/cleanup/renewal flow locally:

```sh
mkdir -p /tmp/pebble && cd /tmp/pebble
curl -fsSL -o pebble.tar.gz \
  https://github.com/letsencrypt/pebble/releases/download/v2.10.3/pebble-linux-amd64.tar.gz
tar xzf pebble.tar.gz --strip-components=3
mkdir -p test/config test/certs/localhost
for p in test/config/pebble-config.json test/certs/localhost/cert.pem \
         test/certs/localhost/key.pem test/certs/pebble.minica.pem; do
  curl -fsSL "https://raw.githubusercontent.com/letsencrypt/pebble/v2.10.3/$p" -o "$p"
done
PEBBLE_VA_ALWAYS_VALID=1 PEBBLE_VA_NOSLEEP=1 ./pebble \
  -config test/config/pebble-config.json &
RAILGATE_PEBBLE_DIR=/tmp/pebble RAILGATE_REQUIRE_PEBBLE=1 \
  cargo test -p railgate-relay --test acme_pebble -- --test-threads=1
```

The test uses a fake `railgate-fakedns` plugin (written by the test), verifies
TXT upsert/delete calls, a forced-failure cleanup path, and renewal hot-swap
while an existing TLS connection stays open. CI sets `RAILGATE_REQUIRE_PEBBLE=1`
so a missing/broken Pebble setup fails instead of silently skipping.

Note: peer-to-peer replica traffic remains plain `http://`; terminate TLS at
the relay's public listener or use a private network.

## Running multiple replicas

Railway (and ordinary load balancers) route each request independently, so a
visitor can land on a replica that does not hold the tunnel's control
WebSocket. Replicas discover each other and hop requests to the owner without a
database.

Set a shared secret and either a static peer list:

```sh
export RAILGATE_PEER_SECRET="$(openssl rand -hex 32)"
export RAILGATE_PEERS="http://10.0.0.2:3000,http://10.0.0.3:3000"
export RAILGATE_SELF_ADDR="http://10.0.0.2:3000"
```

or let a Railway private DNS name expand to every replica:

```sh
export RAILGATE_PEER_SECRET="$(openssl rand -hex 32)"
export RAILGATE_PEERS_DNS="relay.railway.internal:3000"
export RAILGATE_SELF_ADDR="http://$RAILWAY_PRIVATE_DOMAIN:3000"
```

Peer URLs must be plain `http://`; they are expected to stay on a private
network (peer traffic is not TLS-wrapped). `RAILGATE_PEER_SECRET` is mandatory
whenever peers are configured, and every replica needs the same value and the
same token configuration.

How it behaves:

- When a request names a tunnel this replica does not hold, it asks all peers'
  authenticated `/_railgate/internal/owner/<name>` endpoint (300 ms budget,
  first positive wins). Positive answers are cached for 5 s, misses for 1 s.
- The request is proxied to the owner over HTTP/1.1 with streaming bodies,
  original method/path/Host and headers, and `x-railgate-hop: 1`; WebSocket
  upgrades and path-mode `/_t/<name>` URLs work the same way. A request that
  already carries the hop header is never forwarded again (502), preventing
  loops.
- Registration checks peers. A live name on another replica produces the usual
  “already in use” error; `--force` asks the owner to evict via
  `POST /_railgate/internal/evict/<name>`. This is best-effort: a simultaneous
  registration race can still land after the check.
- `GET /_railgate/api/tunnels?cluster=1` merges active tunnels from every
  reachable replica and adds a `replica` field to each entry.
- TCP tunnels are **not** peered: their ports are bound on one replica, and a
  load balancer cannot forward an arbitrary TCP connection to the right one.
  Use HTTP/WebSocket tunnels when running replicas. DNS peer changes apply
  within one refresh interval (10 s); peer secrets and tokens are read at
  startup.

## Wildcard TLS and path mode

The relay always advertises two URLs for an HTTP tunnel:

- subdomain: `<protocol>://<name>.<base_domain>`
- path: `<protocol>://<base_domain>/_t/<name>/`

`RAILGATE_WILDCARD_TLS` decides which one the CLI presents first and whether it
prints a “needs custom wildcard domain” hint:

- **true** — the certificate covers `*.<base_domain>`; the subdomain URL is
  primary. This is the normal setup with a wildcard DNS record and certificate.
- **false** — only the base host is covered (the default on
  `*.up.railway.app`); the path URL is primary. Path mode keeps the visitor on
  one origin, which is friendlier to cookies and CORS.

In path mode the relay rewrites `Location`, `Set-Cookie` `Path` attributes, and
root-absolute URLs in uncompressed HTML so most applications keep working. It
cannot rewrite URLs built inside JavaScript (`fetch()`, WebSocket URLs, etc.);
those can “escape” the `/_t/<name>/` prefix. The relay sends a one-time notice
when it detects an escaped request. Use a dedicated subdomain (a custom
wildcard domain) for apps that construct absolute URLs in JavaScript.

Both URLs always work when a wildcard DNS/certificate setup is present; the
setting only changes client preference and the note shown by the CLI. If you
change `BASE_DOMAIN`, `PROTOCOL`, or `RAILGATE_WILDCARD_TLS`, restart the relay
and re-register clients so clients pick up the new relay info.

## Domain and certificate management

`railgate domain add` is implemented through the relay's hosting-provider
plugin (`domains/*`) and an optional DNS plugin. A manually deployed relay has
no provider attached, so the CLI refuses the command. For self-hosting, point
DNS at your relay and set `BASE_DOMAIN`/`PROTOCOL` yourself; certificate
issuance belongs to your reverse proxy or hosting platform.

## Health and observability

- `GET /_railgate/whoami` — authentication check, base domain, protocol and
  version.
- `GET /_railgate/api/tunnels` — active tunnels as JSON (token-protected).
- `GET /` on the base host, or `dashboard.<base_domain>` — dashboard HTML with
  recent history.
- `railgate status` from a configured client — calls the two endpoints above.

Set `RAILGATE_TOKEN` for any internet-facing deployment and keep the SQLite
directory backed up if you care about tunnel history.

### Prometheus metrics

`GET /_railgate/metrics` returns Prometheus text format. It requires a valid
relay bearer token like the rest of the relay API; set
`RAILGATE_METRICS_PUBLIC=1` to leave it unauthenticated (for a private scrape
network only). Exported metrics:

- `railgate_tunnels_active{kind="http|tcp"}`
- `railgate_sessions_active{protocol="v2|v3"}`
- `railgate_requests_total{tunnel_kind="http",status_class="2xx|3xx|4xx|5xx|error"}`
- `railgate_request_duration_seconds` (histogram, 1 ms … 30 s buckets, no
  per-tunnel labels)
- `railgate_bytes_total{direction="in|out"}`
- `railgate_tcp_connections_total`
- `railgate_connect_total{result="ok|denied|error"}`
- `railgate_peer_forwards_total{result="ok|error"}`
- `railgate_auth_failures_total{kind="token|basic|ip"}`
- `railgate_build_info{version="…"}`
- `process_resident_memory_bytes` (Linux `/proc/self/status`)

Counters use relaxed atomics and are maintained on the completed-exchange path;
the text encoder and `/proc` read only happen when scraped.

Example scrape config:

```yaml
scrape_configs:
  - job_name: railgate
    metrics_path: /_railgate/metrics
    authorization:
      type: Bearer
      credentials: "<RAILGATE_TOKEN>"
    static_configs:
      - targets: ["relay.example.com:3000"]
```

### JSON access logs

With `RAILGATE_ACCESS_LOG=json`, every completed HTTP exchange prints one line:

```json
{"ts":1765000000000,"tunnel":"web","method":"GET","path":"/hello","status":200,"duration_ms":1.2,"bytes_in":0,"bytes_out":5,"client_ip":"203.0.113.9","replica":"local"}
```

It is off by default. The relay never logs request bodies or credentials.
