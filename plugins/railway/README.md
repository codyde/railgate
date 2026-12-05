# railgate-railway

Railway hosting-provider plugin for railgate v2. It is a standalone Node
executable that speaks the railgate plugin protocol (JSON-RPC 2.0, one object
per line) over stdin/stdout. The core owns UX and never gives the plugin a TTY;
the plugin asks the host to log, prompt, confirm, select, show progress, and
open URLs. stderr is passed through to the user.

## Build

```sh
npm run build --workspace @railgate/railway
# -> plugins/railway/dist/railgate-railway  (CJS, shebang, 0755)
```

From the repository root, `npm run build` builds the workspace packages and then
this bundle. Tests mock `fetch`; they never contact Railway and never run a real
OAuth or deploy flow.

## Credentials

The OAuth PKCE flow stores tokens at the same path the v1 CLI used:

```
$XDG_CONFIG_HOME/railgate/railway-auth.json
# or ~/.config/railgate/railway-auth.json
```

Existing Railgate users therefore stay logged in. `auth/login` asks the host to
open the Railway authorization URL via `ui/open_url`; if the host cannot open a
browser, the URL is logged so it can be pasted manually. Background methods
never start a browser: without stored credentials they return JSON-RPC
`-32001`.

## Methods

| Method | Params | Result | Notes |
|---|---|---|---|
| `initialize` | `{protocol, host_version}` | `{name:"railway", version, display_name:"Railway", capabilities, uri_schemes:["railway"]}` | capabilities: `auth`, `deploy`, `domains`, `tcp_endpoints`, `targets` |
| `auth/login` | `{}` | `{account?}` | OAuth PKCE through `ui/open_url` |
| `auth/logout` | `{}` | `{}` | deletes the stored auth file |
| `auth/whoami` | `{}` | `{account?}` | `-32001` when there is no usable session |
| `deploy/apply` | `{name?, token, settings?}` | `{relay:{url, base_domain, protocol:"https", wildcard_tls:false}, provider_ref:{projectId, environmentId, serviceId, serviceDomain}}` | OAuth if needed; creates a project, deploys the railgate template with `RAILGATE_TOKEN`, attaches `/data`, discovers the public domain, waits for `/_railgate/whoami` |
| `deploy/status` | `{provider_ref}` | `{state:"running"\|"deploying"\|"failed"\|"missing", url?, detail?}` | state mapping is documented below |
| `deploy/upgrade` | `{provider_ref, version?, image?}` | `{}` | with `image`: `serviceInstanceUpdate(input:{source:{image}})` then `serviceInstanceDeployV2` (new deployment); without it: `serviceInstanceRedeploy` (old snapshot) |
| `deploy/destroy` | `{provider_ref}` | `{}` | asks `ui/confirm`, default **false**, then `projectDelete` |
| `domains/add` | `{provider_ref, domain}` | `{domain, records:[{type,name,value}], state}` | normalizes a bare domain to a wildcard; `records` are FQDNs and include the ownership-verification TXT record |
| `domains/status` | `{provider_ref, domain?}` | `{domain?, state, records?, detail?}` | once verified, sets `BASE_DOMAIN`/`PROTOCOL` and redeploys; returns `active` on the next poll |
| `domains/remove` | `{provider_ref, domain?}` | `{domain?, state}` | asks `ui/confirm`, default false; removes the domain and resets `BASE_DOMAIN`/`PROTOCOL` |
| `tcp/allocate` | `{provider_ref, internal_port}` | `{public_addr:"<domain>:<proxy-port>"}` | `tcpProxyCreate` |
| `tcp/release` | `{provider_ref, public_addr}` | `{}` | finds the proxy by address/id, then `tcpProxyDelete` |
| `targets/list` | `{provider_ref}` | `{targets:[{name, uri, address}]}` | uri is `railway://<project>/<env>/<service>`; address is the private DNS host |
| `targets/resolve` | `{provider_ref, uri}` | `{address:"<host>:<port>"}` | accepts `railway://service:port` or `railway://project/env/service:port` |
| `shutdown` | `{}` | `{}` | replies, flushes, exits 0 |

Errors: `-32001` not authenticated, `-32000` provider error (user-facing
message), `-32601` unknown method, `-32602` invalid params.

### Targets and private networking

`targets/list` asks Railway for the environment's private networks and each
service's `privateNetworkEndpoint`, then returns
`<endpoint-dns-name>.<network-dns-name>.internal` (normally
`<service>.railway.internal`). If private networking is still initializing, it
falls back to the documented `<service-name>.railway.internal` convention
(lowercased, non-alphanumerics replaced with `-`). This fallback is a
convention, not an API guarantee.

## GraphQL verification

Verified against Railway's public GraphQL documentation and the schema shipped
with Railway CLI v5.45.5:

- `me`, `projectCreate`, `templateDeployV2`, `workflowStatus`
- `project(id).services`, `domains(...).serviceDomains`,
  `domains(...).customDomains`
- `volumeCreate`
- `customDomainCreate`, `customDomain`, `customDomainDelete`
- `variableCollectionUpsert`, `variableDelete`, `variables`
- `serviceInstanceRedeploy`, `projectDelete`
- `serviceInstance.latestDeployment`
- `privateNetworks`, `privateNetworkEndpoint`
- `tcpProxyCreate`, `tcpProxies`, `tcpProxyDelete`

Runtime behaviors that are **not** verified end-to-end (no live Railway account
is used in this repository's tests):

- `tcpProxyCreate` is present in the schema but deprecated upstream in favour
  of staged changes. The mutation and input shape are verified; live behaviour
  may change.
- `deploy/status` maps Railway deployment statuses (`SUCCESS`, `BUILDING`,
  `CRASHED`, …) onto `running`/`deploying`/`failed`/`missing`. The GraphQL
  fields are verified; the mapping is this plugin's policy.
- `deploy/upgrade` with no `image` uses `serviceInstanceRedeploy`, which
  redeploys the latest deployment using its existing commit/image. With an
  `image`, it updates the service instance source and calls
  `serviceInstanceDeployV2` so the new deployment actually pulls that image.
  The GraphQL shape is verified against Railway's public schema/docs; see the
  comment in `src/deploy.ts`.
- `deploy/apply`'s `settings` parameter is accepted for protocol compatibility
  but currently ignored.
- The `<service>.railway.internal` fallback described above.
