# railgate v2 (Rust, alpha)

railgate exposes local HTTP/TCP services through a self-hosted relay, and
reaches private services (such as a Railway private network) from your laptop.
v2 is a Rust rewrite: one `railgate` binary runs either the relay
(`railgate serve`) or the client, and hosting/DNS providers are plugins.

> **Alpha — `0.7.0-alpha.1`.** The v2 npm wrapper is prepared but not
> published; `npm install -g railgate` still installs the v0.6 Node CLI. Build
> from source for now. Commands, config and plugin protocol may still change.

## Quick start from source

```sh
cargo build --release -p railgate
./target/release/railgate --version
```

Configure a relay:

```sh
railgate setup             # deploy via the Railway plugin
railgate setup --manual    # or enter an existing relay URL + token
```

Expose something:

```sh
railgate http 3000
railgate tcp 5432 --remote-port 20001
railgate connect railway://postgres:5432 -l 127.0.0.1:5432
railgate up -c examples/railgate.yml
railgate status
```

Run your own relay:

```sh
RAILGATE_TOKEN=... BASE_DOMAIN=relay.example.com railgate serve
```

## Documentation

- [GETTING-STARTED.md](GETTING-STARTED.md) — install, setup, `http`, `tcp`,
  `connect`, `up`, `status`, custom domains with Cloudflare/Namecheap.
- [SELF-HOSTING.md](SELF-HOSTING.md) — Docker, systemd, environment reference,
  TCP ports, `connect` allowlist, trusted proxies, TLS/path mode.
- [PLUGINS.md](PLUGINS.md) — plugin discovery and protocol, Railway,
  Cloudflare, Namecheap, and writing your own plugin.
- [MIGRATING.md](MIGRATING.md) — upgrading from the v0.6 Node CLI and config.
- [DESIGN.md](DESIGN.md) — protocol and architecture.
- [RELEASING.md](RELEASING.md) — release engineering.
