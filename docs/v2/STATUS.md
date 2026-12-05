# railgate — status (2026-12-05)

`main` is the Rust v2 line. Legacy Node v0.6 code and protocol-v2 compatibility
were removed (no users). Prereleases `v0.7.0-alpha.1`…`alpha.4` are published on
GitHub with binaries for 5 targets, `manifest.json`, and multi-arch relay images
on `ghcr.io/codyde/railgate-relay`. npm is not published. No live Railway/
Cloudflare/Namecheap calls have been made. Build log: https://railgate-v2.hatchway.run/

**Upgrades** (`railgate upgrade`, docs/v2/UPGRADES.md) were verified end to end
against real releases: alpha.3 → alpha.4 upgraded the CLI, all three plugins,
and (via the printed docker steps) a self-hosted relay. `alpha.1` and `alpha.2`
cannot self-upgrade (release-JSON parsing bug fixed in alpha.3) — reinstall from
the releases page.

## What exists

| Area | State | Verified by |
|---|---|---|
| `railgate-proto` — yamux over WebSocket, framed control protocol v3 | done | unit tests (5 MiB, 200 concurrent streams) |
| `railgate` single binary: `serve`, `http`, `tcp`, `connect`, `proxy`, `up`, `setup`, `status`, `auth`, `domain`, `plugin`, `reset` | done | 68 CLI tests + manual runs (screenshots on the feed) |
| Relay: routing/dashboard/history, pooling, streaming bodies, WebSocket upgrades | done | 59 relay tests |
| TCP tunnels, `connect`, SOCKS5/HTTP proxy egress | done | e2e with real client (50 MiB SHA-256) |
| Streaming path-mode HTML rewriter | done | byte-equality vs lol_html, 52 MB stream |
| Scoped tokens, per-tunnel basic auth + IP allowlists | done | access tests + manual demo |
| Multi-replica relays (peer discovery, request hop, loop guard) | done | 3-relay test + live demo |
| Prometheus metrics, JSON access logs | done | scrape-parsing tests |
| Native TLS, ACME DNS-01 wildcard certs via DNS plugins, renewal, SIGHUP reload | done | Pebble (real ACME server) incl. renewal; **no live Let's Encrypt run** |
| Traffic inspector with replay (`--inspect`) | done | parser tests + real relay integration |
| Plugin host + Rust SDK | done | 15 tests |
| `railgate-railway` (TypeScript) | done | mocked fetch; **no live Railway calls** — `tcpProxyCreate`, redeploy semantics unverified (see plugins/railway/README.md) |
| `railgate-cloudflare`, `railgate-namecheap` | done | mock API servers; **no live API calls** |
| Dockerfile.relay (15.4 MB), Rust CI, release workflow, npm packaging | done | image built + smoke-tested locally; npm tarballs installed + `npx railgate` tunnel; **workflows never ran on GitHub** |

Workspace: Rust tests green; `cargo fmt --check` and `clippy -D warnings` clean.

## Performance (interleaved runs vs Node 0.6, see dashboard for the table)

Met 10×: idle/peak memory (11–16×), image size (16×). Close: client CPU/MB (6.9×),
10 MB throughput (5.8×), relay CPU/MB (4.6×), p99 (4.4×). Not met: small-request
CPU (1–4.5× depending on box drift; callgrind shows 139k → 66k relay
instructions/request). The benchmark box's speed drifted up to ~3× between runs,
so treat single runs as noise; `bench/run.sh` + interleaving is the method.

## Decided (2026-12-05, "we have no users")

- One version for every component; releases are tags `v<version>` cut with `scripts/release.sh`.
- Legacy Node packages, protocol v2 and the 0.6.1 backpressure release dropped.
- npm stays unpublished until someone with the npm credentials flips `if: false` in release.yml.

## Still open

- Live verification: Railway deploy/upgrade/TCP proxy, real Cloudflare/Namecheap zones, Let's Encrypt staging.
- npm install size (1.1 MB → 11 MB) once npm is published.
- Raw HTTP passthrough for small-request CPU (see `experiment/http-fastpath`).

## Known gaps

- TCP tunnels are per-replica (not peered).
- ACME DNS propagation polling path not exercised against real DNS.
- Windows: plugin spawning of the JS Railway plugin needs a shim.
- `plugin install` has no registry/index yet (local path or URL + sha256).
