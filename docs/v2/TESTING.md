# Testing railgate

Normal tests never touch Railway:

```sh
cargo test -p railgate
npm test
```

## Real Railway end-to-end suite

`crates/railgate/tests/live_railway.rs` is opt-in (`RAILGATE_LIVE=1`). It
creates one Railway project named `railgate-e2e-<random>`, deploys an older
relay image, verifies HTTP (path mode), redirects, 404, a 5 MiB POST,
WebSocket echo, TCP (Railway TCP proxy, 10 MiB sha256), and a private-network
`connect` to a second echo service; upgrades the relay via
`railgate upgrade --relays`; checks durable history survived; then destroys the
project. A guard and janitor delete `railgate-e2e-*` projects on every exit
path (including panic), and projects older than two hours.

### Local run

```sh
railway whoami >/dev/null   # refresh the CLI session
export RAILWAY_API_TOKEN=$(jq -r .user.accessToken ~/.railway/config.json)

npm ci && npm run build --workspace=@railgate/railway
cargo build -p railgate

RAILGATE_LIVE=1 \
RAILGATE_BIN=target/debug/railgate \
RAILGATE_PLUGIN_DIR="$PWD/plugins/railway/dist" \
RAILGATE_E2E_FROM_VERSION=0.7.0-alpha.3 \
RAILGATE_E2E_TO_VERSION=0.7.0-alpha.4 \
cargo test -p railgate --test live_railway -- --nocapture | tee live-e2e.txt
```

Environment:

| Variable | Default | Meaning |
|---|---|---|
| `RAILWAY_API_TOKEN` | — | account token (required); local fallback is `~/.railway/config.json` |
| `RAILGATE_BIN` | built test binary | CLI under test |
| `RAILGATE_PLUGIN_DIR` | `plugins/railway/dist` | Railway plugin executable |
| `RAILGATE_E2E_FROM_VERSION` | `0.7.0-alpha.3` | older relay image to deploy |
| `RAILGATE_E2E_TO_VERSION` | `0.7.0-alpha.4` | release to upgrade to |
| `RAILGATE_RAILWAY_WORKSPACE` | Cody De Arkland's Projects id | workspace for projects |

The suite refuses to run without `RAILGATE_LIVE=1` and prints `SKIPPED`
otherwise. It uses an isolated `XDG_CONFIG_HOME` and never prints the relay or
Railway token.

### Safety and cost

- Only `railgate-e2e-*` projects in workspace
  `ef713e4f-b0af-4e96-aa9d-7e26a438e93c` are created or deleted. Existing
  relays are never touched.
- Railway deletions have a 48-hour grace period; the suite force-deletes its
  project (`projectScheduleDeleteForce`) and the janitor does the same for old
  `railgate-e2e-*` projects.
- Runs are short-lived and use the smallest available Railway resources. A
  complete run currently takes roughly 1.5–3 minutes plus deploy time.
- Delete any leftover test project immediately with
  `railway delete -p <railgate-e2e-name> -y`; verify with
  `railway list --json`.

### CI

`.github/workflows/live-e2e.yml` runs nightly and on `workflow_dispatch` with
`from_version`/`to_version` inputs. It skips with a notice when the
`RAILWAY_API_TOKEN` repository secret is absent. The transcript is uploaded as
the `live-e2e-transcript` artifact.

## Known flakiness

Observed while hardening the suite (2026-12-05):

- **Redeploy race (fixed).** Changing relay variables used to start two
  deployments, and health checks passed against the old one. The suite now
  upserts with `skipDeploys`, starts exactly one deployment, and waits until it
  is the only live deployment (`wait_sole_deployment`), also after `upgrade`.
- **Fresh-domain 404 (mitigated, not root-caused).** Once in four runs, a
  brand-new `*.up.railway.app` domain answered 200 and then 404 on the next
  request. Likely edge propagation; readiness now requires five consecutive
  successes. Failures print status, `server` header and body.
