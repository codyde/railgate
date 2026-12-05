# railgate

railgate is a self-hostable tunnel: run a relay you control, then expose local
HTTP or TCP services through a public URL — or reach private services (such as
a Railway private network) from your laptop.

Version 2 is a Rust rewrite and **one binary**:

- **Relay** — `railgate serve` (the `relay` feature, on by default).
- **Client** — `railgate http`, `tcp`, `connect`, `up`, `proxy`.
- **Plugins** — hosting and DNS providers live out of process
  (`railgate-railway`, `railgate-cloudflare`, `railgate-namecheap`), so the
  core never depends on a provider.

> **Pre-release.** v2 is the new `main` and ships as GitHub prereleases
> (`v0.7.0-alpha.*`) while the CLI, protocol and plugin API settle. Stable
> releases use the same tag scheme without a suffix.

## Install

### GitHub releases

Each release has one archive per platform under **Assets**:

```
railgate-<version>-x86_64-unknown-linux-musl.tar.gz
railgate-<version>-aarch64-unknown-linux-musl.tar.gz
railgate-<version>-x86_64-apple-darwin.tar.gz
railgate-<version>-aarch64-apple-darwin.tar.gz
railgate-<version>-x86_64-pc-windows-msvc.zip
```

Each contains `railgate`, `railgate-cloudflare` and `railgate-namecheap`.
Extract it and put `railgate` on your `PATH`:

```sh
tar -xzf railgate-<version>-x86_64-unknown-linux-musl.tar.gz
install -m 755 railgate ~/.local/bin/
```

Releases also include `railgate-railway-<version>.js`, `manifest.json` and
`SHA256SUMS`. `railgate upgrade` uses the manifest to check for updates and
replace the CLI/plugins (see [UPGRADES.md](docs/v2/UPGRADES.md)); use
`railgate upgrade --pre` to opt into prereleases. If your build predates
`upgrade`, reinstall from the release assets.

### cargo

From a checkout (the CLI crate is not published to crates.io yet):

```sh
cargo install --path crates/railgate --locked
```

A client-only build without the relay is `--no-default-features`; then
`railgate serve` is a stub.

### npm

The v2 npm wrapper (`npx railgate`) is prepared but **not published yet**.
`npm install -g railgate` still installs the old v0.6 Node CLI.

## 60-second quickstart

**1. Get a relay.** The Railway plugin ships in each release as
`railgate-railway-<version>.js` (the npm wrapper bundles it). Download it,
rename it to the plugin name, and install it:

```sh
mv railgate-railway-<version>.js railgate-railway
railgate plugin install ./railgate-railway
railgate setup                 # provider defaults to railway
```

or point at an existing relay:

```sh
railgate setup --manual        # asks for URL + token
```

Or run your own relay:

```sh
RAILGATE_TOKEN="$(openssl rand -hex 32)" \
BASE_DOMAIN=relay.example.com \
railgate serve                 # 0.0.0.0:$PORT, default 3000
```

The Docker image is `ghcr.io/codyde/railgate-relay:<version>` (stable releases
also tag `:latest`); it persists history in `/data`.

**2. Expose something.** With your app on port 3000:

```sh
railgate http 3000
```

railgate prints the public URL. Other commands:

```sh
railgate http 3000 --inspect                 # local inspector on :4040
railgate tcp 5432 --remote-port 20001        # public TCP port
railgate connect railway://postgres:5432 -l 127.0.0.1:5432
railgate proxy --http 127.0.0.1:8080         # SOCKS5/HTTP through the relay
railgate up -c examples/railgate.yml         # all tunnels from one file
railgate status                              # relay health + active tunnels
```

TCP and `connect` depend on relay configuration (`RAILGATE_TCP_PORTS`,
`RAILGATE_CONNECT_ALLOW`). See [SELF-HOSTING.md](docs/v2/SELF-HOSTING.md).

## Plugins

`railgate plugin list` shows discovered plugins; `railgate plugin path` prints
the search path (`$RAILGATE_PLUGIN_DIR`, `~/.config/railgate/plugins`, then
`PATH`). Install one from a file or URL:

```sh
railgate plugin install ./railgate-railway --sha256 <hex>
railgate plugin install https://example.com/plugins/railgate-cloudflare
```

The source filename must be `railgate-<name>` with a lowercase name
(`[a-z0-9-]+`), so rename versioned release assets before installing.

`railgate setup` uses the Railway hosting plugin; `railgate domain add` can
apply DNS records through Cloudflare or Namecheap (`railgate auth login
cloudflare`). Details in [PLUGINS.md](docs/v2/PLUGINS.md).

## Documentation

- [Getting started](docs/v2/GETTING-STARTED.md) — install, setup, HTTP/TCP,
  connect, project files, domains, inspector, proxy.
- [Self-hosting](docs/v2/SELF-HOSTING.md) — Docker, systemd, environment
  variables, TCP ports, connect allowlists, TLS.
- [Plugins](docs/v2/PLUGINS.md) — Railway, Cloudflare, Namecheap, and writing
  your own plugin.
- [Upgrades and releases](docs/v2/UPGRADES.md) — release assets, manifest,
  `railgate upgrade`, compatibility rule.
- [Migrating from v0.6](docs/v2/MIGRATING.md) — the old Node CLI/config.
- [Design](docs/v2/DESIGN.md) — protocol and architecture.
- [Releasing](docs/v2/RELEASING.md) — release engineering.

## License

MIT — see [LICENSE](LICENSE).
