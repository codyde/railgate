# Upgrades and releases

railgate has four kinds of components, all released together under **one
version** (the workspace version in the root `Cargo.toml`):

| Component | Installed as | Upgraded by |
|---|---|---|
| `railgate` CLI/relay binary | GitHub release asset, npm platform package, or `cargo install` | `railgate upgrade` (self-replace) |
| Rust plugins (`railgate-cloudflare`, `railgate-namecheap`) | release assets → `~/.config/railgate/plugins/` | `railgate upgrade` (plugins step) |
| `railgate-railway` (JS) | release asset / bundled in the npm wrapper | `railgate upgrade` (plugins step) |
| Relays | Docker image `ghcr.io/codyde/railgate-relay:<version>` | `railgate upgrade` (relays step) → provider plugin `deploy/upgrade`, or printed instructions for self-hosted relays |

## Release artifacts

A release is the git tag `v<version>` (e.g. `v0.7.0-alpha.2`). Versions with a
pre-release suffix are published as GitHub **prereleases**. The release workflow
uploads, per target (`x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`,
`x86_64-apple-darwin`, `aarch64-apple-darwin`, `x86_64-pc-windows-msvc`):
`railgate-<version>-<target>.tar.gz|.zip` containing `railgate`,
`railgate-cloudflare`, `railgate-namecheap`; plus `railgate-railway-<version>.js`
and **`manifest.json`**:

```json
{
  "version": "0.7.0-alpha.2",
  "protocol": 3,
  "min_relay_protocol": 3,
  "image": "ghcr.io/codyde/railgate-relay:0.7.0-alpha.2",
  "assets": {
    "x86_64-unknown-linux-musl": { "url": "…tar.gz", "sha256": "…" },
    "railway-plugin": { "url": "…railgate-railway-0.7.0-alpha.2.js", "sha256": "…" }
  }
}
```

The relay image is pushed as `:<version>`; stable releases also move `:latest`.

## `railgate upgrade`

```
railgate upgrade [--check] [--pre] [--version <v>] [--yes]
                 [--cli] [--plugins] [--relays] [--relay-name <name>]
```

No component flags = all three steps in order: CLI → plugins → relays.

1. **Resolve target**: GitHub releases API for `codyde/railgate` (override
   `RAILGATE_RELEASES_URL` for mirrors/tests); newest non-draft release, skipping
   prereleases unless `--pre` or the current version is itself a prerelease;
   `--version` pins. Download and parse `manifest.json`.
2. **CLI**: if the target is newer, download this platform's archive, verify
   sha256, extract, and atomically replace the running executable (rename-over;
   Windows via the `self_replace` crate). If the binary lives under
   `node_modules` (npm install) or `~/.cargo/bin` (cargo), don't touch it — print
   the right command (`npm i -g railgate@<v>` / `cargo install …`).
3. **Plugins**: for each plugin recorded in `~/.config/railgate/plugins/installed.json`
   (written by `plugin install` and by upgrade: name, version, source, sha256),
   replace it from the same release if it came from a release. Install
   first-party plugins with `railgate plugin install <name>` (or accept the
   install offer from `setup`/`domain add`) so they record `source: "release"`;
   path/URL installs are left alone and listed.
4. **Relays**: for each configured relay, read `whoami.version`. If older than
   the target: provider-managed relays → plugin `deploy/upgrade` with
   `{provider_ref, version, image}`; self-hosted → print the `docker pull` /
   systemd steps. Confirm before each relay unless `--yes`.
5. `--check` prints a table of current vs available per component and exits 0
   (exit 10 when something is upgradable, for scripts).

## Update notices

Interactive commands check for a newer release at most once per 24 h (cache in
`$XDG_CACHE_HOME/railgate/update-check.json`, 2 s timeout, never blocks or fails
a command) and print one dim line: `railgate 0.7.0-alpha.2 is available — run
railgate upgrade`. Disabled by `RAILGATE_NO_UPDATE_CHECK=1` and in non-TTY output.
`railgate status` also flags relays older than the CLI.

## Compatibility rule

Client and relay must share the protocol major (`protocol` in the manifest and
`whoami.protocolVersions`). Upgrade order CLI → relays keeps that true: a
newer CLI must keep speaking the protocol the previous relay release speaks
(additive fields only), until a release explicitly bumps `protocol`, in which
case `railgate upgrade` refuses to upgrade the CLI past the relay without
`--relays` in the same run.

## Cutting a release

`scripts/release.sh <version>` sets the version everywhere (Cargo workspace,
`plugins/railway/package.json`, npm packaging), updates `Cargo.lock`, commits
`release: v<version>`, and tags `v<version>`. Pushing the tag runs
`.github/workflows/release.yml`.
