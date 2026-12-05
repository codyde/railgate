# railgate v2 — status (overnight build, 2026-12-05)

Branch `v2` (79 commits on top of `main` 0.6.0). Nothing has been published:
no npm release, no image push, no GitHub release, no live Railway/Cloudflare/
Namecheap calls. Build log with screenshots: https://railgate-v2.hatchway.run/

## What exists

| Area | State | Verified by |
|---|---|---|
| `railgate-proto` — yamux over WebSocket, framed control protocol v3 | done | unit tests (5 MiB, 200 concurrent streams) |
| `railgate` single binary: `serve`, `http`, `tcp`, `connect`, `proxy`, `up`, `setup`, `status`, `auth`, `domain`, `plugin`, `reset` | done | 68 CLI tests + manual runs (screenshots on the feed) |
| Relay: routing/dashboard/history parity with 0.6, pooling, streaming bodies, WebSocket upgrades | done | 76 relay tests |
| Old Node CLI (protocol v2) against the Rust relay | done | tests spawn the real 0.6 CLI |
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
| Node 0.6 backpressure fix (Phase 0) | done | branch `phase0-backpressure` (from `main`), 67 tests |
| Dockerfile.relay (15.4 MB), Rust CI, release workflow, npm packaging | done | image built + smoke-tested locally; npm tarballs installed + `npx railgate` tunnel; **workflows never ran on GitHub** |

Workspace: 266 Rust tests green; `cargo fmt --check` and `clippy -D warnings` clean.

## Performance (interleaved runs vs Node 0.6, see dashboard for the table)

Met 10×: idle/peak memory (11–16×), image size (16×). Close: client CPU/MB (6.9×),
10 MB throughput (5.8×), relay CPU/MB (4.6×), p99 (4.4×). Not met: small-request
CPU (1–4.5× depending on box drift; callgrind shows 139k → 66k relay
instructions/request). The benchmark box's speed drifted up to ~3× between runs,
so treat single runs as noise; `bench/run.sh` + interleaving is the method.

## Decisions for you

1. **Versioning**: crates say `0.7.0-alpha.1`, npm wrapper is stamped `2.0.0-alpha.0`.
2. **Ship Phase 0** (`phase0-backpressure`) as 0.6.1 for current npm users?
3. **Live verification** before release: Railway deploy/TCP proxy/redeploy via the
   plugin, Cloudflare/Namecheap with real zones, Let's Encrypt staging.
4. **npm install size** grows 1.1 MB → 11 MB (native binary instead of JS).
5. **Raw HTTP passthrough** is the remaining lever for small-request CPU. An
   experiment replacing only the tunnel-side hyper client (branch
   `experiment/http-fastpath`) passed every test but cost +10.6% instructions,
   so it was not merged.

## Known gaps

- TCP tunnels are per-replica (not peered).
- ACME DNS propagation polling path not exercised against real DNS.
- Windows: plugin spawning of the JS Railway plugin needs a shim.
- `plugin install` has no registry/index yet (local path or URL + sha256).
