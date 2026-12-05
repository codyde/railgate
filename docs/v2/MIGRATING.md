# Coming from railgate 0.6

railgate 0.7 is the Rust binary in this repository. There is no protocol-v2
compatibility layer: the relay only accepts `/_railgate/v3/connect`, and the
0.7 client only speaks protocol 3. Upgrade the relay and every client together.

What still carries over:

- The relay reads the v0.6 config shape (`relayUrl`, `token`, `railway: {…}`)
  and migrates it in memory. Unknown fields are preserved.
- `railgate setup --manual` accepts an existing 0.7 relay URL and token.
- The v0.6.0 git tag remains the benchmark baseline; see `bench/README.md`.

What does not:

- Old relays and old CLIs are unsupported. A `/_tunnel/connect` request gets
  426 with a pointer to the new endpoint.
- v2 config files written by this CLI are not understood by a 0.6 binary.
- Provider/deploy behavior changed; use the current `railgate setup` flow.
