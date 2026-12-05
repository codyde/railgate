# Releasing railgate v2

v2 is the new `main`: a Rust workspace producing **one** `railgate` binary
(relay + client) plus two Rust plugins (`railgate-cloudflare`,
`railgate-namecheap`) and one Node plugin (`railgate-railway`). The legacy v0.6
Node packages are gone. The release/upgrade contract is
[UPGRADES.md](UPGRADES.md); this page is the operator's checklist.

## Tag scheme

Every release is the git tag `v<version>` (e.g. `v0.7.0-alpha.2`) and runs
`.github/workflows/release.yml`.

- A version with a pre-release suffix (`-...`) is a GitHub **prerelease**.
- Both prereleases and stable releases are published **immediately** (not
  drafts) so `railgate upgrade --pre` can find prereleases.
- Stable releases also move the `:latest` container tag. Prereleases do not.

`scripts/release.sh <version>` is the only supported way to cut a release.

## CI

- `.github/workflows/ci.yml` — the Node side: `npm ci`, `npm run build`,
  `npm run lint`, `npm test` (Railway plugin + esbuild packaging).
- `.github/workflows/rust.yml` — `cargo fmt --all --check`, clippy with
  `-D warnings`, `cargo test --workspace`, the relay-feature build, a macOS
  build, and the Pebble ACME DNS-01 test.

Both run on pushes to `main` and on pull requests. Rust deps use
`Swatinem/rust-cache`.

## Cutting a release

Preconditions: CI is green on `main`, and the version you want is not tagged.

```sh
scripts/release.sh 0.7.0-alpha.2
git push origin main
git push origin v0.7.0-alpha.2
```

`release.sh` validates semver, sets the version in:

- `Cargo.toml` `[workspace.package].version`,
- `plugins/railway/package.json`,
- `packaging/npm/package.json` (wrapper + every `optionalDependencies` entry),
- `packaging/npm/platforms/*/package.json`,

then refreshes `Cargo.lock` for the workspace members (`cargo update
--workspace`), commits `release: v<version>`, and creates the annotated tag. It
never pushes; it prints the two push commands. It refuses a dirty tree, an
invalid version, or an existing tag.

Pushing the tag runs `.github/workflows/release.yml`:

1. **meta** — derives `<version>`, `prerelease` (`true` when the version
   contains `-`), and the image tags.
2. **build** — five targets: `x86_64-unknown-linux-musl`,
   `aarch64-unknown-linux-musl` (via `cross`), `x86_64-apple-darwin`,
   `aarch64-apple-darwin` (macos-15), `x86_64-pc-windows-msvc`. Each builds
   `railgate` (`--features relay`), `railgate-cloudflare` and
   `railgate-namecheap`, then packages
   `railgate-<version>-<target>.tar.gz` (`.zip` on Windows) containing the
   three binaries and `LICENSE`.
3. **publish** — builds `railgate-railway-<version>.js`, downloads all
   archives, and runs `scripts/gen-manifest.mjs <version> dist --base-url …`.
   That writes `manifest.json` (version, protocol `3`, `min_relay_protocol`,
   image, and `{url, sha256}` per target plus `railway-plugin`) and
   `SHA256SUMS`, then creates the GitHub release with `draft: false`,
   `prerelease` set from the version, and all assets. Stable releases are
   marked latest; prereleases are not.
4. **relay-image** — buildx `linux/amd64,linux/arm64` of `Dockerfile.relay`
   pushed as `ghcr.io/codyde/railgate-relay:<version>`; stable also `:latest`.
5. **npm-packages** — rebuilds the plugin, unpacks every archive into
   `<target>/`, runs `node packaging/npm/build.mjs <version> dist/bin`, and
   uploads the six `.tgz` files as the `npm-packages` workflow artifact. The
   `npm publish` step is present but disabled (`if: false`).

### Manifest generator

`scripts/gen-manifest.mjs` is plain ESM with no dependencies and a unit test:

```sh
node --test scripts/gen-manifest.test.mjs
node scripts/gen-manifest.mjs 0.7.0-alpha.2 /path/to/assets
```

It fails if any of the five archives or the plugin bundle is missing, and
writes `manifest.json` + `SHA256SUMS` into the assets directory. The GitHub
release URL base defaults to
`https://github.com/codyde/railgate/releases/download/v<version>`; the
workflow overrides it with the actual repository and tag.

## Relay image

`Dockerfile.relay`: `rust:1-alpine` + `cargo-chef` → static musl binary →
`gcr.io/distroless/static-debian12:nonroot`. Artifacts: `/railgate`, an owned
`/data` and `/tmp`, CA certificates. `RAILGATE_DATA_DIR=/data`,
`TMPDIR=/tmp`, `PORT=3000`, `EXPOSE 3000`,
`ENTRYPOINT ["/railgate","serve"]`.

```sh
docker build -f Dockerfile.relay -t railgate-relay:dev .
docker run --rm -p 3000:3000 -e RAILGATE_TOKEN=... -v "$PWD/data:/data" railgate-relay:dev
```

The real, full v2 image has been built and measured at **15.4 MB**
(uncompressed). Multi-arch is built by the release workflow; locally:

```sh
docker buildx build -f Dockerfile.relay --platform linux/amd64,linux/arm64 \
  -t ghcr.io/codyde/railgate-relay:dev .
```

### Railway

`railway.v2.json` points a Railway service at `Dockerfile.relay`; Railway only
auto-detects `railway.json`/`railway.toml`, so use it as the service config
file (or set the Dockerfile path in the service settings). Healthcheck is
`GET /`; mount a volume at `/data` for history.

## npm packages (`packaging/npm`)

The wrapper `railgate@<version>` depends (optionally) on
`@railgate/cli-{linux-x64,linux-arm64,darwin-x64,darwin-arm64,win32-x64}`;
platform packages carry `os`/`cpu`. `bin/railgate.js` resolves the package,
spawns `bin/railgate[.exe]` with inherited stdio, forwards signals, and exits
with the child's status. The Railway plugin bundle is copied to
`plugins/railgate-railway` inside the wrapper; when `RAILGATE_PLUGIN_DIR` is
unset the launcher points it there, so `npx railgate setup` works out of the
box. A nested `plugins/package.json` (`{"type":"commonjs"}`) keeps the CJS
bundle loadable even though the wrapper is ESM.

`build.mjs` accepts the five target directories produced by the release
workflow; pass a platform directory (`linux-x64`) to stage one for a local
test.

### Publishing npm

Disabled until credentials and the name are sorted out: the `railgate` name is
already owned by the published 0.6 CLI. To enable: add `NPM_TOKEN`, remove
`if: false`, and publish platform packages **before** the wrapper.

## Validation performed on this branch

- `actionlint` 1.7.12 on all three workflows: clean (the intentional
  `if: false` npm publish guard is the only suppressed diagnostic).
- `shellcheck` on `scripts/release.sh`: clean.
- `node --test scripts/gen-manifest.test.mjs`: 4 passing tests (naming,
  hashing/URLs, checksum ordering, missing-asset failure).
- End-to-end `gen-manifest.mjs` on fake artifacts: manifest + `SHA256SUMS`,
  both verified with `sha256sum -c`.
- `scripts/release.sh 0.7.0-alpha.2` in a throwaway clone under `.tmp`:
  updated Cargo.toml/Cargo.lock, plugin + npm package versions, committed
  `release: v0.7.0-alpha.2`, tagged it, and printed the push commands. Dirty
  tree and invalid semver were rejected; a leading `v` was accepted.
- `cargo fmt --all --check` passes on this tree.
- The full v2 relay image builds (15.4 MB) and the npm packages were installed
  and exercised with real binaries.

## Unverified / known gaps

- `release.yml` has not run on GitHub yet: the cross/macOS/Windows builds,
  GitHub release creation, and the multi-arch ghcr push are unexercised here.
- `release.sh` was tested offline in a clone; `cargo update --workspace` used
  the local index/cache.
- npm publishing is intentionally disabled.
- The current CLI binary does not yet implement `railgate upgrade` (it is
  specified in UPGRADES.md); `README.md` calls it out as the release-contract
  command. Re-check `railgate --help` after the CLI lands.
- Nothing was pushed, published, or released from this branch.
