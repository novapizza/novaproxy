# hudsucker 0.24.1, patched for NovaProxy

This is hudsucker 0.24.1 from crates.io (MIT OR Apache-2.0, licences kept
alongside), with two additions. The workspace uses it through
`[patch.crates-io]` in the root `Cargo.toml`. Every change is marked with a
`NovaProxy patch` comment.

| Change | Where | Why |
|---|---|---|
| `HttpHandler::handle_tls_error` | `src/lib.rs`, called from `src/proxy/internal.rs` (`process_connect`) | Upstream only logged a failed client handshake. NovaProxy uses it to switch a host to passthrough when an app rejects the minted certificate (pinning, mTLS). |
| `HttpHandler::connect_tunnel` | `src/lib.rs`, called from `process_connect` (undecrypted tunnels) and `handle_websocket` | Upstream connected straight to the origin. NovaProxy opens these connections itself so they can go through an upstream (corporate) proxy. |

Both methods have defaults that behave exactly like upstream, so the rest of
the crate is unchanged.

To move to a newer hudsucker: copy the new release here, reapply the two
changes (search for `NovaProxy patch`), and run `cargo test -p nova-core`.

Only what is built is kept: upstream's examples (which include a sample CA
private key), benches and tests were removed, with their entries in
`Cargo.toml`.
