# Releasing railgate v2

v2 is a Rust workspace producing **one** `railgate` binary (relay + client) plus
two Rust plugin binaries (`railgate-cloudflare`, `railgate-namecheap`) and one
Node plugin (`railgate-railway`). The v0.6 Node packages in `relay/`, `cli/` and
`shared/` keep shipping from the existing pipelines until v2 is released.

## Tag scheme (important)

| Tag | Workflow | Purpose |
|---|---|---|
| `v*` (e.g. `v0.6.2`) | `.github/workflows/release.yml` | Existing Node release: `ghcr.io/codyde/railgate-relay:latest` |
| `rust-v*` (e.g. `rust-v0.7.0-alpha.1`) | `.github/workflows/release-v2.yml` | v2 Rust binaries, draft GitHub release, v2 image, npm tarballs |

Never tag a v2 release as plain `v*`; it would trigger the Node workflow and
(among other things) move the `:latest` image and publish the v0.6 CLI.

## CI

`.github/workflows/rust.yml` runs on pushes to `main` and on pull requests:

- **linux**: `cargo fmt --all --check`, `cargo clippy --workspace
  --all-targets -- -D warnings`, `cargo test --workspace`, then
  `cargo build --locked -p railgate --features relay`.
- **macos**: `cargo build --workspace --locked` and the relay-feature build.
- **node-plugin**: `npm ci`, build + typecheck `@railgate/railway`, `npm test`
  (root vitest includes `plugins/*/src/**/*.test.ts`).

Rust dependencies are cached with `Swatinem/rust-cache`. The existing Node CI
(`ci.yml`) is unchanged and continues to run alongside this workflow.

## Cutting an npm + binaries + image release

Preconditions:

1. `cargo fmt --all --check`, clippy, and tests are green on `main`.
2. The CLI crate is merged and `cargo build -p railgate --features relay`
   succeeds locally (the `relay` feature is required for `railgate serve`).
3. `npm ci && npm run build --workspace=@railgate/railway && npm test` is green.
4. Decide the version. `Cargo.toml`'s `[workspace.package] version` is the
   source for the binaries. The npm wrapper's committed default version is
   `2.0.0-alpha.0`; the release workflow stamps the tag version over it, so it
   does not need to be bumped for every pre-release, but keep it sane.

Then:

```sh
git tag rust-v0.7.0-alpha.1
git push origin rust-v0.7.0-alpha.1
```

The workflow does the following:

1. **build** — matrix of five targets:
   - `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl` (`cross` on
     ubuntu-latest),
   - `x86_64-apple-darwin`, `aarch64-apple-darwin` (macos-14; the x86_64 target
     is cross-compiled on the arm runner),
   - `x86_64-pc-windows-msvc` (windows-latest).

   Each target builds `railgate` (with `--features relay`),
   `railgate-cloudflare`, and `railgate-namecheap`. It packages a `tar.gz`
   (zip on Windows) containing the three binaries and `LICENSE`, plus a
   `.sha256`, and uploads them as artifacts.
2. **release** — downloads all archives and creates a **draft** GitHub release
   with auto-generated notes. Nothing is published automatically; review the
   draft and un-draft it when approved.
3. **relay-image** — buildx multi-arch (`linux/amd64,linux/arm64`) build of
   `Dockerfile.relay`, pushed to:
   - `ghcr.io/codyde/railgate-relay:<version>`
   - `ghcr.io/codyde/railgate-relay:v2`

   There is deliberately **no `:latest`** tag yet.
4. **npm-packages** — unpacks the per-target artifacts, runs
   `node packaging/npm/build.mjs <version> dist/bin`, which stages and `npm
   pack`s the wrapper and five platform packages, then uploads the `.tgz`
   files as the `npm-packages` artifact. The `npm publish` step is present but
   guarded by `if: false`; see "Publishing npm" below.

## Relay image

`Dockerfile.relay` is a multi-stage build:

- `rust:1-alpine` + `cargo-chef` planner/builder. Alpine's default target is
  musl, so the output is a **static** binary (rusqlite `bundled` and ring both
  get a C compiler via `build-base`). `CARGO_BUILD_JOBS` defaults to 4.
- Runtime `gcr.io/distroless/static-debian12:nonroot`; only `/railgate`, CA
  certificates, an empty `/data`, and the nonroot user are present.
- `ENV RAILGATE_DATA_DIR=/data`, `PORT=3000`, `EXPOSE 3000`,
  `ENTRYPOINT ["/railgate","serve"]`. An owned `/data` and `/tmp` are created
  in the image (`TMPDIR=/tmp`) because distroless ships neither and SQLite may
  need temp files.

Local build:

```sh
docker build -f Dockerfile.relay -t railgate-relay:dev .
docker run --rm -p 3000:3000 -v "$PWD/data:/data" railgate-relay:dev
```

Multi-arch (what the release workflow does):

```sh
docker buildx build -f Dockerfile.relay \
  --platform linux/amd64,linux/arm64 \
  -t ghcr.io/codyde/railgate-relay:v2 .
```

Observed sizes (local Docker, uncompressed):

| Image | Size |
|---|---|
| Node relay (`relay/Dockerfile`, node:20-slim), real build | **251 MB** |
| v2 Rust relay (`Dockerfile.relay`), stand-in binary | **4.72 MB** |

The Rust figure is with a stand-in `railgate` binary (2.5 MB, `static-pie`,
stripped) because the real CLI crate was still being written; the real binary
will be larger, but the runtime layer only adds the distroless static base
(~2 MB) and CA certificates. The stand-in image was run successfully as
`nonroot`, with the expected entrypoint/env/exposed port.

### Railway

`railway.v2.json` points a Railway service at `Dockerfile.relay` (Railway only
auto-detects `railway.json`/`railway.toml`, so rename/copy it for the v2
service, or set the Dockerfile path in the service settings). Keep the existing
`railway.json` for the Node relay. Healthcheck remains `GET /`. Mount a volume
at `/data` to persist tunnel history; without one, history is in-memory.

## npm packages (`packaging/npm`)

```
packaging/npm/
  package.json                 # wrapper "railgate" (v2 next major)
  bin/railgate.js              # launcher
  platforms/<platform>/package.json
  build.mjs                    # node build.mjs <version> <artifacts-dir>
```

- Wrapper `railgate@<version>` has `optionalDependencies` on
  `@railgate/cli-linux-x64`, `-linux-arm64`, `-darwin-x64`, `-darwin-arm64`,
  `-win32-x64`. Platform packages carry `os`/`cpu` so npm installs only the
  matching one.
- `bin/railgate.js` resolves the platform package, spawns its
  `bin/railgate[.exe]` with inherited stdio, forwards SIGINT/SIGTERM/SIGHUP,
  and exits with the child's code (or re-raises its signal).
- The Railway plugin bundle is copied from
  `plugins/railway/dist/railgate-railway` into the wrapper at
  `plugins/railgate-railway`. When `RAILGATE_PLUGIN_DIR` is unset, the
  launcher sets it to `<package>/plugins`, so `npx railgate setup` finds the
  plugin with no extra install.
- `<artifacts-dir>` must contain `<rust-target>/railgate` for the five targets.
  This is exactly the layout the release workflow creates from the archives.

Local check of the launcher (fake binary):

```sh
mkdir -p packaging/npm/platforms/linux-x64/bin
printf '#!/bin/sh\necho fake "$@"\nexit 0\n' > packaging/npm/platforms/linux-x64/bin/railgate
chmod +x packaging/npm/platforms/linux-x64/bin/railgate
mkdir -p packaging/npm/node_modules/@railgate
ln -sfn ../../../../packaging/npm/platforms/linux-x64 \
  packaging/npm/node_modules/@railgate/cli-linux-x64
node packaging/npm/bin/railgate.js --version
```

(The symlink target is relative to `packaging/npm/node_modules/@railgate`.)

Full staging dry run:

```sh
# build the plugin first
npm ci && npm run build --workspace=@railgate/railway
# create fake <target>/railgate binaries, then (all platforms):
node packaging/npm/build.mjs 2.0.0-alpha.0 /path/to/artifacts

# Local single-platform check (only linux-x64 artifacts present):
node packaging/npm/build.mjs 2.0.0-alpha.0 /path/to/artifacts linux-x64
```

### Publishing npm

The publish step is disabled (`if: false`) in `release-v2.yml`. When v2 is
approved:

1. Add an `NPM_TOKEN` repository secret (automation token with publish rights
   to the `railgate` and `@railgate` scope).
2. Remove `if: false` from the publish step.
3. Publish **platform packages first**, then the wrapper, so an install never
   resolves to a wrapper whose binaries do not exist yet.
4. Publish with `--access public` (the workflow already does).

The wrapper intentionally reuses the name `railgate`, taking over from the
v0.6 Node CLI at the next major. Until then the two must not publish
conflicting versions: v0.6 continues to use `cli/package.json`, v2 uses
`packaging/npm/package.json`.

## Validation performed on this branch

- `actionlint` 1.7.12: both workflows clean (the intentional
  `if: false` publish guard is the only suppressed diagnostic).
- `hadolint` 2.15.1 on `Dockerfile.relay`: no warnings/errors; two info-level
  DL3059 (consecutive `RUN`) notes.
- `cargo clippy --workspace --all-targets -- -D warnings`: passes.
- `cargo test --workspace`: passes (including relay, client, plugin, store).
- `npm ci`, `@railgate/railway` build + typecheck, root `npm test`: passes
  (79 tests).
- npm launcher with a fake linux-x64 binary: `--version` exits 0, a failing
  child exits 42, SIGTERM is forwarded (143), and `RAILGATE_PLUGIN_DIR` is set
  to the bundled plugin dir unless already set. `build.mjs` produced all six
  tarballs from fake per-target artifacts.
- Docker: the Node relay image was built for real (251 MB). The Rust image was
  built and run with the stand-in binary (4.72 MB, static-pie, nonroot).

## Unverified / known gaps

- `cargo fmt --all --check` currently fails on `main` in
  `crates/railgate-proto` (`src/lib.rs`, `src/mux.rs`, `src/ws.rs`). The Rust CI
  format step will be red until that crate is formatted. This is outside the
  release-engineering files, so it was not changed here.
- The Rust image was **not built from the real `railgate` crate**: at the time
  of writing, `crates/railgate/src/main.rs` is a stub and has no `relay`
  feature (the CLI crate is being written concurrently). `Dockerfile.relay`
  was validated end-to-end in a scratch copy with the same workspace and
  dependency graph plus a stand-in `relay` feature/main; the real build must be
  re-run once the CLI lands.
- The bundled `railgate-railway` plugin is a shebang JS file (the existing
  esbuild plugin pattern). It is executable on Linux/macOS. On Windows the
  plugin host must find a spawnable `railgate-railway` (npm's `.cmd` shims in
  `node_modules/.bin` are not consulted by a directory-based lookup), so
  Windows plugin execution needs a shim or host-side adjustment; not tested.
- `release-v2.yml` has not run on GitHub. Its YAML/expressions pass
  `actionlint`; the only suppressed diagnostic is the intentional `if: false`
  publish guard.
- The aarch64-musl, macOS, and Windows binaries were not built locally (no
  `cross`, no macOS/Windows hosts).
- The multi-arch image was not built/pushed locally; only the local single-arch
  Dockerfile was exercised.
- `railway.v2.json` was not deployed to Railway.
- Nothing was pushed, published, or released from this branch.
