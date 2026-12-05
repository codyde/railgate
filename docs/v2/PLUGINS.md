# Plugins

railgate v2 keeps hosting and DNS providers out of the core. A plugin is a
separate executable that the CLI starts for a single command, talks to, and
then stops.

Two plugin kinds exist:

- **Hosting provider** — deploys and manages a relay (`deploy`), registers
  custom domains (`domains`), may allocate TCP endpoints and resolve private
  targets. Example: `railgate-railway`.
- **DNS provider** — lists zones and upserts/deletes records (`dns`). Examples:
  `railgate-cloudflare`, `railgate-namecheap`.

A relay hosted on Railway with DNS at Cloudflare or Namecheap is a normal
combination: one hosting plugin plus one DNS plugin.

## How discovery works

The host looks for an executable named `railgate-<name>` (`.exe` on Windows).
Search order, first match wins:

1. `$RAILGATE_PLUGIN_DIR`
2. `$XDG_CONFIG_HOME/railgate/plugins/` (default `~/.config/railgate/plugins/`)
3. every directory in `$PATH`

`railgate plugin list` shows what was found, its version, capabilities and
path. It spawns each candidate and runs `initialize` with a five-second timeout;
a broken plugin is listed with an error instead of aborting the list.
`railgate plugin path` only prints the search path and does not probe plugins.

`railgate plugin install` copies a built plugin into the user plugin directory:

```sh
railgate plugin install cloudflare       # first-party, from the current release
railgate plugin install railway --version 0.7.0-alpha.2
railgate plugin install target/release/railgate-cloudflare
railgate plugin install https://example.com/downloads/railgate-namecheap \
  --sha256 <64-hex-digest>
```

A bare first-party name (`cloudflare`, `namecheap`, `railway`) installs that
component from the release matching the running CLI (or `--version`), using the
release `manifest.json` checksums. This is the **upgradable** install form: it
records `source: "release"`. Anything else is a local executable path or
`http(s)` URL; its file name must match `railgate-<name>` or a versioned release
asset `railgate-<name>-<semver>[.js]` (for example
`railgate-railway-0.7.0-alpha.2.js`), and it records `path:`/`url:` source, so
`railgate upgrade` leaves it alone. Local files are copied, downloads are
fetched (optionally verified with `--sha256`), the file is written with mode
`0755`, and the CLI runs an `initialize` handshake with a five-second timeout.
A plugin that fails the handshake is removed and the command exits non-zero.
`setup --provider <first-party>` and `domain add --dns <first-party>` offer to
install a missing plugin from the current release. Successful installs are
recorded in
`~/.config/railgate/plugins/installed.json` for `railgate upgrade`:

```json
{"version":1,"plugins":[
  {"name":"cloudflare","version":"0.1.0","source":"release","sha256":"…"}
]}
```

`source` is `release`, `path:<absolute-path>` or `url:<url>`; path/URL installs
are left alone by `upgrade`, release installs are replaced from the next
release. `railgate plugin list` then shows its name, version and capabilities.

You can still install manually by copying an executable into
`~/.config/railgate/plugins/` with mode `0755`.

The npm wrapper, when it is published, bundles `railgate-railway` and sets
`RAILGATE_PLUGIN_DIR` to the package's `plugins/` directory if you have not set
it yourself. From a source checkout, build and link the Railway plugin:

```sh
npm ci
npm run build --workspace @railgate/railway
mkdir -p ~/.config/railgate/plugins
ln -sf "$PWD/plugins/railway/dist/railgate-railway" \
  ~/.config/railgate/plugins/railgate-railway
```

The Railway plugin is a Node executable with a shebang, so `node` must be on
`PATH`.

## Protocol

The plugin protocol is version 1. It is JSON-RPC 2.0 with **one JSON object per
line** over the plugin's stdin/stdout. stderr is passed through to your
terminal. The host owns the terminal: plugins never read the TTY, and ask the
host to prompt, confirm, select, log, show progress, or open a URL.

The full method list is in [DESIGN.md](DESIGN.md). Capabilities a plugin can
declare are `auth`, `deploy`, `domains`, `tcp_endpoints`, `targets` and `dns`.

Host → plugin methods:

| Area | Methods |
|---|---|
| Lifecycle | `initialize`, `shutdown` |
| Auth | `auth/login`, `auth/logout`, `auth/whoami` |
| Hosting | `deploy/apply`, `deploy/status`, `deploy/upgrade`, `deploy/destroy`, `domains/add`, `domains/status`, `domains/remove`, `tcp/allocate`, `tcp/release`, `targets/list`, `targets/resolve` |
| DNS | `dns/zones`, `dns/records/list`, `dns/records/upsert`, `dns/records/delete` |

Plugin → host requests: `ui/prompt`, `ui/confirm`, `ui/select`,
`ui/open_url`. Notifications: `ui/log`, `ui/progress`, `ui/progress_done`.

For a plugin that declares the `auth` capability, manage credentials directly:

```sh
railgate auth login <plugin>    # prompt and store provider credentials
railgate auth logout <plugin>   # delete stored credentials
railgate auth whoami <plugin>   # print the authenticated account, if any
```

The host spawns the plugin, initializes it, requires the `auth` capability and
calls `auth/login`, `auth/logout` or `auth/whoami` (printing the account when
the plugin returns one). Commands that need credentials also authenticate
lazily: before `setup`, `domain add`, or provider-backed `connect` the host
calls `auth/whoami`; if the plugin answers `-32001` (`NOT_AUTHENTICATED`) the
host calls `auth/login` and retries `auth/whoami`. Use the explicit `auth`
commands when you want to log in or out without running a deployment.

Error codes:

| Code | Meaning |
|---|---|
| `-32001` | not authenticated |
| `-32000` | provider error; `message` is user-facing |
| `-32002` | capability not supported |
| `-32601` | method not found |
| `-32602` | invalid params |
| `-32603` | internal error |

## Railway (hosting)

`railgate-railway` implements `auth`, `deploy`, `domains`, `tcp_endpoints` and
`targets`, plus the `railway` URI scheme.

### Authentication and permissions

The plugin uses Railway's OAuth flow. On first login it asks the host to open
the Railway authorization URL in your browser; if no browser can be opened, the
URL is logged so you can paste it manually. Tokens are stored at:

```sh
$XDG_CONFIG_HOME/railgate/railway-auth.json
# or ~/.config/railgate/railway-auth.json
```

The account must be allowed to create projects and deploy services in the
target workspace: the plugin calls `projectCreate`, `templateDeployV2`,
`volumeCreate`, custom-domain mutations, variable updates and (for private
targets) private-network queries on your behalf.

`railgate setup` (the default provider is `railway`) generates a relay token,
deploys the railgate template with `RAILGATE_TOKEN` set, attaches a `/data`
volume, discovers the public domain, waits for `/_railgate/whoami`, and saves
the relay URL, token and opaque `provider_ref` in your config.

### What the plugin manages

- `deploy/status` maps Railway deployment states to
  `running`/`deploying`/`failed`/`missing`.
- `deploy/upgrade` with no options redeploys the latest deployment's existing
  commit/image. With `{version?, image?}` it updates the service instance
  source image and starts a new deployment that pulls it.
- `deploy/destroy` confirms (default: no) and deletes the Railway project.
  `railgate reset` offers this before removing the config entry.
- `domains/add`, `domains/status` and `domains/remove` register a wildcard
  domain, return the required DNS records (including the ownership TXT record),
  and redeploy with the new `BASE_DOMAIN`/`PROTOCOL` once verified.

### Private targets

`targets/list` enumerates the environment's private networks and services and
returns `railway://<project>/<env>/<service>` URIs with the private DNS address.
`targets/resolve` accepts:

- `railway://service:port`
- `railway://project/env/service:port`

It returns `<host>:port` for the relay to dial, normally
`<service>.railway.internal`. If private networking is still initializing, the
plugin falls back to the documented `<service-name>.railway.internal`
convention (lowercased, non-alphanumerics replaced with `-`); this is a
convention, not an API guarantee.

Example:

```sh
railgate connect railway://postgres:5432 -l 127.0.0.1:5432
```

### TCP on Railway

The plugin implements `tcp/allocate` and `tcp/release` (Railway TCP proxies),
but the current CLI does not call them for `railgate tcp`. To use TCP tunnels on
a Railway relay, add a TCP proxy in Railway for the port and configure the
relay with `RAILGATE_TCP_PORTS`; see
[SELF-HOSTING.md](SELF-HOSTING.md#tcp-port-ranges). `tcpProxyCreate` is
deprecated upstream in favor of staged changes, so live behavior may change.

## Cloudflare (DNS)

`railgate-cloudflare` implements `auth` + `dns` and talks to the Cloudflare API
v4.

### Credentials

The token is resolved in this order:

1. `CLOUDFLARE_API_TOKEN`
2. `$XDG_CONFIG_HOME/railgate/cloudflare-auth.json` (default
   `~/.config/railgate/cloudflare-auth.json`)

The file is written with mode `0600` and stores the token in plain text. There
is no separate login subcommand in the v2 CLI: the first operation that needs
Cloudflare calls `auth/login`, which prompts with hidden input, verifies the
token with `GET /user/tokens/verify`, and saves it. For example:

```sh
CLOUDFLARE_API_TOKEN=... railgate domain add '*.tunnels.example.com' --dns cloudflare
```

Use a **scoped API token** with:

- **Zone → Zone → Read** — list zones and records.
- **Zone → DNS → Edit** — create/update/delete records.

Optionally restrict *Zone Resources* to specific zones. No account-level
permission is needed.

### Behavior

- Records are always written **DNS-only** (`proxied: false`). Railway custom
  domains and TCP proxies need records that resolve directly, not Cloudflare's
  proxy.
- For each requested record the plugin finds an existing `(type, name)` and
  `PUT`s it, or `POST`s a new one. Records not named in the request are never
  modified or deleted.
- Missing TTL is sent as `1` (“automatic”). Wildcard names are passed through
  unchanged.
- `zone` may be a Cloudflare zone id or a zone name; the host always sends the
  zone name.
- TXT values are normalized so surrounding quotes do not cause differences.

Errors: `-32001` for missing/invalid credentials or 401/403 (the message names
the required permissions), `-32000` for other API errors, `-32602` for bad
params.

## Namecheap (DNS)

`railgate-namecheap` implements `auth` + `dns` using Namecheap's XML API over
HTTPS.

### Requirements and credentials

1. Enable API access in Namecheap: **Profile → Tools → Namecheap API Access**.
   Namecheap only grants API access to eligible accounts (roughly 20+ domains,
   or a $50 balance, or $50 lifetime/recent spend).
2. Whitelist the **public IPv4** of the machine running railgate. Namecheap
   rejects IPv6 and non-whitelisted addresses.
3. Run any operation that needs DNS, for example
   `railgate domain add '*.tunnels.example.com' --dns namecheap`. The plugin
   prompts for the API user, API key (hidden) and the whitelisted `ClientIp`,
   validates with `domains.getList`, and saves credentials.

Environment variables take precedence over the saved file:

| Variable | Meaning |
|---|---|
| `NAMECHEAP_API_USER` | API user (usually the account name) |
| `NAMECHEAP_API_KEY` | API key (secret) |
| `NAMECHEAP_USERNAME` | `UserName`; defaults to the API user |
| `NAMECHEAP_CLIENT_IP` | whitelisted public IPv4 sent as `ClientIp` |
| `NAMECHEAP_SANDBOX` | `1`/`true` for the sandbox endpoint |
| `RAILGATE_NAMECHEAP_API_BASE` | endpoint override (tests) |
| `RAILGATE_NAMECHEAP_IP_ECHO` | public-IP echo URL override (tests) |

Without complete environment credentials the plugin reads
`$XDG_CONFIG_HOME/railgate/namecheap-auth.json` (default
`~/.config/railgate/namecheap-auth.json`, mode `0600`). `auth/logout` deletes
it. Missing or invalid credentials return `-32001`.

### Safety model

Namecheap's `domains.dns.setHosts` **replaces the entire host list**, so every
write is read-merge-write:

1. `getHosts` for the zone.
2. Refuse unless the response is `Status="OK"`, includes a
   `DomainDNSGetHostsResult`, reports `IsUsingOurDNS="true"`, and every host
   parses with a `Name`, `Type`, `Address`, `TTL` (and `MXPref` for `MX`/`MXE`).
   Unsupported record types, inactive records (`IsActive="false"`), out-of-range
   TTLs, unknown email types, or a different domain abort before any write.
3. Merge only the requested `(type, name)` records, preserving order and every
   other record's hostname, type, address, priority and TTL.
4. Send the complete list as a form POST.
5. Require `IsSuccess="true"`; do not re-read the zone afterwards.

Consequences:

- If the domain does not use Namecheap DNS (custom nameservers, Cloudflare,
  etc.), the plugin refuses rather than overwriting.
- Concurrent writers can race: `setHosts` is last-write-wins. Do not edit the
  zone in the Namecheap dashboard while railgate writes.
- Deletes match `(type, name)` and remove all duplicates of that pair.
- `A`, `AAAA`, `CNAME` and `TXT` upserts are supported (TTL 60–60000, default
  300). `MX`/`MXE` upserts are refused because the protocol record has no
  priority; deleting an `MX` preserves its `MXPref`. `NS` cannot be
  added/removed.

## Write your own plugin

Plugins can be written in any language that can speak JSON-RPC over stdio. The
repository includes a Rust SDK (`railgate-plugin`) and an example at
`crates/railgate-plugin/examples/railgate-echo.rs`.

A minimal Rust DNS plugin:

```toml
# Cargo.toml
[package]
name = "railgate-mydns"
version = "0.1.0"
edition = "2021"

[[bin]]
name = "railgate-mydns"
path = "src/main.rs"

[dependencies]
railgate-plugin = { path = "../railgate/crates/railgate-plugin" }
tokio = { version = "1", features = ["full"] }
serde_json = "1"
anyhow = "1"
```

```rust
use railgate_plugin::sdk::{self, async_trait, HostHandle, Plugin};
use railgate_plugin::types::*;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};

struct MyDns {
    authed: AtomicBool,
}

#[async_trait]
impl Plugin for MyDns {
    fn info(&self) -> InitializeResult {
        InitializeResult {
            name: "mydns".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            display_name: "My DNS".into(),
            capabilities: vec![Capability::Auth, Capability::Dns],
            uri_schemes: vec![],
        }
    }

    fn handles(&self, method: &str) -> bool {
        matches!(
            method,
            methods::AUTH_LOGIN
                | methods::AUTH_LOGOUT
                | methods::AUTH_WHOAMI
                | methods::DNS_ZONES
                | methods::DNS_RECORDS_LIST
                | methods::DNS_RECORDS_UPSERT
                | methods::DNS_RECORDS_DELETE
        )
    }

    async fn handle(
        &self,
        method: &str,
        _params: Value,
        host: &HostHandle,
    ) -> Result<Value, RpcError> {
        match method {
            methods::AUTH_LOGIN => {
                let answer = host
                    .prompt(UiPromptParams {
                        message: "API token".into(),
                        placeholder: None,
                        default: None,
                        secret: true,
                    })
                    .await?;
                self.authed.store(true, Ordering::SeqCst);
                Ok(json!({ "account": answer.value }))
            }
            methods::AUTH_LOGOUT => {
                self.authed.store(false, Ordering::SeqCst);
                Ok(json!({}))
            }
            methods::AUTH_WHOAMI => {
                if self.authed.load(Ordering::SeqCst) {
                    Ok(json!({ "account": "mydns" }))
                } else {
                    Err(RpcError::new(NOT_AUTHENTICATED, "not authenticated"))
                }
            }
            methods::DNS_ZONES => Ok(json!({
                "zones": [{ "id": "example.com", "name": "example.com" }]
            })),
            other => Err(RpcError::method_not_found(other)),
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    sdk::serve(MyDns {
        authed: AtomicBool::new(false),
    })
    .await
}
```

Build it, name the binary `railgate-mydns`, make it executable, put it in
`~/.config/railgate/plugins/` or `$RAILGATE_PLUGIN_DIR`, and run
`railgate plugin list` to confirm. A DNS plugin only needs to be selected
explicitly with `--dns mydns` or chosen in the interactive prompt.

The example keeps its login state in memory, so it prompts on every command. A
real plugin should persist the credential (mode `0600`) so the next process can
answer `auth/whoami` without prompting again.

Rules that matter:

- **stdout belongs to JSON-RPC.** Never `println!`, `print!`, `dbg!`, or spawn a
  child that inherits stdout from a Rust plugin. Use `host.log(...)` or
  `eprintln!` for diagnostics. One JSON object per line, no pretty-printing.
- Plugins never read stdin for user input; use `host.prompt`, `host.confirm`,
  `host.select` so the host can render the terminal UI.
- Answer `initialize` with the capability list the host should enforce. The
  SDK answers it from `Plugin::info`.
- Answer `shutdown` and exit 0. The SDK does this for you.
- Credentials belong to the plugin. Store them where it makes sense (mode
  `0600`) and return `-32001` when they are missing or unusable. The core only
  stores the provider name and an opaque `provider_ref`.

### Minimal transcript

The comments label the direction. Ids are independent per direction. Lines are
newline-delimited; whitespace is shown for readability only.

```jsonc
// host → plugin
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol":1,"host_version":"0.7.0-alpha.1"}}
// plugin → host
{"jsonrpc":"2.0","id":1,"result":{"name":"mydns","version":"0.1.0","display_name":"My DNS","capabilities":["auth","dns"],"uri_schemes":[]}}

// host → plugin: is there a usable session?
{"jsonrpc":"2.0","id":2,"method":"auth/whoami","params":{}}
// plugin → host
{"jsonrpc":"2.0","id":2,"error":{"code":-32001,"message":"not authenticated"}}

// host → plugin: log in (the host then retries auth/whoami)
{"jsonrpc":"2.0","id":3,"method":"auth/login","params":{}}
// plugin → host: ask the user for a secret
{"jsonrpc":"2.0","id":1,"method":"ui/prompt","params":{"message":"API token","secret":true}}
// host → plugin
{"jsonrpc":"2.0","id":1,"result":{"value":"token-from-user"}}
// plugin → host
{"jsonrpc":"2.0","id":3,"result":{"account":"token-from-user"}}

// host → plugin: retry the auth check
{"jsonrpc":"2.0","id":4,"method":"auth/whoami","params":{}}
// plugin → host
{"jsonrpc":"2.0","id":4,"result":{"account":"mydns"}}

// host → plugin
{"jsonrpc":"2.0","id":5,"method":"dns/zones","params":{}}
// plugin → host
{"jsonrpc":"2.0","id":5,"result":{"zones":[{"id":"example.com","name":"example.com"}]}}

// host → plugin
{"jsonrpc":"2.0","id":6,"method":"shutdown","params":{}}
// plugin → host, then exit 0
{"jsonrpc":"2.0","id":6,"result":{}}
```

Notifications (`ui/log`, `ui/progress`, `ui/progress_done`) have no `id` and get
no response. Requests with an unknown method should return `-32601`; unknown
params are `-32602`; provider failures that a user can act on are `-32000` with
a clear message.
