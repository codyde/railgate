# railgate-namecheap

Namecheap DNS plugin for railgate v2 (`auth` + `dns` capabilities, plugin
protocol v1). It talks to the Namecheap XML API over HTTPS (rustls) and speaks
JSON-RPC on stdin/stdout via `railgate_plugin::sdk`.

## Setup

1. In Namecheap: **Profile → Tools → Namecheap API Access**, enable API access
   and copy the API key. Namecheap only grants API access to eligible accounts
   (roughly: 20+ domains, or $50 balance, or $50 recent/lifetime spend).
2. Whitelist the **public IPv4** address of the machine that runs railgate.
   Namecheap rejects IPv6 and non-whitelisted addresses (error `1011150`, often
   surfaced misleadingly as `1011102`).
3. Run `railgate auth login namecheap`. The plugin asks for the API user, API
   key (hidden), and the whitelisted `ClientIp`. If the IP field is left empty
   it offers to detect the public IPv4 via an echo service — only after you
   confirm. It validates the credentials with `domains.getList` before saving.

Credentials resolve from the environment first; if `NAMECHEAP_API_USER` and
`NAMECHEAP_API_KEY` are both set, the file is ignored.

| Variable | Meaning |
|---|---|
| `NAMECHEAP_API_USER` | API user (usually the account name) |
| `NAMECHEAP_API_KEY` | API key (secret) |
| `NAMECHEAP_USERNAME` | `UserName`; defaults to the API user |
| `NAMECHEAP_CLIENT_IP` | whitelisted public IPv4 sent as `ClientIp` |
| `NAMECHEAP_SANDBOX` | `1`/`true` for `api.sandbox.namecheap.com` |
| `RAILGATE_NAMECHEAP_API_BASE` | override the endpoint URL (tests) |
| `RAILGATE_NAMECHEAP_IP_ECHO` | override the public-IP echo URL (tests) |

Without complete env credentials the plugin reads
`$XDG_CONFIG_HOME/railgate/namecheap-auth.json` (falling back to
`$HOME/.config/railgate/`), written with mode `0600`. `auth/logout` removes it.
Missing or invalid credentials return `-32001`.

Sandbox access must be requested separately from Namecheap and uses different
credentials than production.

## Methods

| Method | Behaviour |
|---|---|
| `auth/login` | prompts (key hidden), validates with `domains.getList`, saves 0600 file |
| `auth/whoami` | returns the stored account name (no network call) |
| `auth/logout` | deletes the stored credentials |
| `dns/zones` | `domains.getList`, following `Paging` (100/page); `{id,name}` = registered domain |
| `dns/records/list` | `domains.dns.getHosts`, optional FQDN filter |
| `dns/records/upsert` | read-merge-write, matched on `type`+`name`; appends or updates value/TTL |
| `dns/records/delete` | read-merge-write, removes every record matching `type`+`name` |

Record names in the protocol are fully qualified (`*.tunnels.example.com`);
Namecheap's relative `HostName` (`*.tunnels`, `@` for apex) is converted in both
directions. The zone is the registered domain, so multi-part public suffixes
(`example.co.uk`) are handled by stripping a known suffix instead of splitting
at the last dot. The suffix list covers common ccTLD registries; an unknown
multi-label suffix falls back to the last label and the API will reject the
call rather than write the wrong zone.

Upserts accept `A`, `AAAA`, `CNAME` and `TXT` (TTL default `300`, range
`60..=60000`). `TXT` values are sent unquoted. `MX`/`MXE` upserts are refused
because the protocol record has no priority field; deleting an `MX` is allowed
and its `MXPref` is preserved. `NS` cannot be added/removed.

## `setHosts` safety design

Namecheap's `domains.dns.setHosts` **replaces the entire host list**. Every
write is therefore:

1. `getHosts` for the zone.
2. Refuse unless the response is `Status="OK"`, has a
   `DomainDNSGetHostsResult`, reports `IsUsingOurDNS="true"`, and every host
   parsed with a `Name`, `Type`, `Address`, `TTL` (and `MXPref` for `MX`/`MXE`).
   Unsupported record types, inactive records (`IsActive="false"`), TTLs
   outside `60..=60000`, unknown `EmailType` values, or a different `Domain`
   all abort before any write.
3. Merge only the requested `type`+`name` records, preserving the order and
   exact `HostName`, `RecordType`, `Address`, `MXPref`, `TTL` of everything
   else.
4. Send the whole list as a POST form (`HostName1`, `RecordType1`, `Address1`,
   `TTL1`, `MXPref1`, …) with `EmailType` read from `getHosts`.
5. Refuse if `setHosts` does not answer `IsSuccess="true"`.

If the domain does not use Namecheap DNS (`IsUsingOurDNS="false"`, e.g. custom
nameservers or Cloudflare), the plugin refuses with a clear message.

## Errors

- `-32001` — not authenticated / IP not whitelisted / invalid API key
  (Namecheap numbers `1011100`, `1011101`, `1011102`, `1011105`, `1011150`).
- `-32000` — provider failure, message includes the Namecheap error number
  (e.g. `2019166`) and refuses-to-write explanations.
- `-32602` — invalid params: name outside the zone, unsupported type, bad TTL.

## Tests

```sh
export CARGO_TARGET_DIR=/path/to/target CARGO_BUILD_JOBS=4 TMPDIR=/path/to/tmp
cargo test -p railgate-namecheap
```

Unit tests cover XML parsing, error mapping and name conversion. Integration
tests spawn the built binary through `railgate_plugin::host::PluginProcess` and
point it at a local hyper mock (`RAILGATE_NAMECHEAP_API_BASE`); the binary is
never allowed to reach the real API. `PluginProcess::spawn` cannot set a child
environment, so those tests set env on the test process and serialize with a
mutex (they are `current_thread`). Scratch files (including the 0600 auth file
used by the login test) live under `TMPDIR`.

## Known limitations

- Concurrent writers can race: `setHosts` is last-write-wins. Do not edit the
  zone in the Namecheap dashboard while railgate writes.
- Deletes are matched on `type`+`name` and remove all duplicates of that pair.
- The plugin does not re-read the zone after `setHosts`; it trusts
  `IsSuccess="true"`.
- `auth/whoami` does not revalidate over the network.
- Deleting the last record in a zone sends a `setHosts` with no host params;
  if Namecheap rejects an empty list the API error is surfaced.
