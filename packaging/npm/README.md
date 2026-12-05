# railgate

`railgate` v2 is a self-hostable tunnel: run a relay with `railgate serve`, then
expose local HTTP/TCP services or reach private networks with the same binary.

This package is the **v2 native-binary wrapper**. It downloads nothing at
install time; the matching `@railgate/cli-<platform>-<arch>` package provides
the binary as an optional dependency. Node.js 20+ is required only to launch
it.

```sh
npx railgate --help
npx railgate setup        # deploys a relay to Railway (plugin bundled)
railgate http 3000
```

The `railgate-railway` hosting plugin is bundled and automatically exposed via
`RAILGATE_PLUGIN_DIR` when that variable is unset. Set `RAILGATE_PLUGIN_DIR` to
override it.

Supported platforms: linux x64/arm64 (musl static), macOS x64/arm64, Windows
x64.
