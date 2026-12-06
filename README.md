# h3-axum

Direct `h3` to Axum. No listener or TLS policy hidden in the middle.

## Usage

```rust
let app = Router::new()
    .route("/users", get(list_users));

let h3_conn = h3::server::builder()
    .build(h3_quinn::Connection::new(conn))
    .await?;

h3_axum::serve_h3_with_axum(app, resolver).await?;
```

## What h3-axum Provides

The crate adapts one resolved HTTP/3 request stream to an Axum `Router`:

```rust
// Bridge h3 to Axum
h3_axum::serve_h3_with_axum(app, resolver).await?;

// Distinguish graceful closes from errors
if h3_axum::is_graceful_h3_close(&err) { /* ... */ }
```

For callers that want the crate to drive a complete Quinn-backed connection,
the connection-level API dispatches every request through the same router:

```rust
h3_axum::serve_h3_connection_with_axum(app, h3_conn).await?;
```

The bridge preserves the HTTP message rather than collecting it into one
buffer:

- request data is exposed to Axum as a streaming body;
- a handler may start its response before the request body is complete;
- response data is forwarded frame by frame, including long-lived SSE bodies;
- request and response trailers are preserved; and
- QUIC flow control remains the source of backpressure in both directions.

Connection acceptance, TLS and QUIC configuration, task ownership, graceful
shutdown, and application policy remain with the caller. In particular,
applications decide whether a request is safe to process as 0-RTT data.

## HTTP/3 with the `forked` feature

The `0.4.0` development release adds an opt-in HTTP/3 adapter for the
[h3-forked 0.0.5 family](https://crates.io/crates/h3-forked/0.0.5). The fork
includes receive buffer limits, field validation, and stream handling fixes.
The crate-root API continues to use upstream `h3` types. The forked adapter
uses the types exported by `h3_axum::forked`, and the existing `webtransport`
feature serves WebTransport through the upstream API.

Once `0.4.0` is available, enable the feature explicitly.

```toml
h3-axum = { version = "0.4", features = ["forked"] }
```

Pass the same Axum router and an accepted Quinn connection to the forked
adapter. The application owns the listener and TLS configuration.

```rust
use h3_axum::forked::{self, h3, h3_quinn};

async fn serve(
    app: axum::Router,
    conn: h3_quinn::quinn::Connection,
) -> Result<(), h3_axum::BoxError> {
    let h3_conn = h3::server::builder()
        .build(h3_quinn::Connection::new(conn))
        .await?;
    forked::serve_h3_connection_with_axum(app, h3_conn).await
}
```

For a single forked request resolver, use `forked::serve_h3_with_axum`.

## WebTransport with the `forked-webtransport` feature

The `forked-webtransport` feature includes `forked` and uses the
[fork's independent WebTransport sessions](https://github.com/iadev09/h3/tree/forked).
The connection driver routes HTTP/3 requests and multiple WebTransport
sessions through the same Axum router. Each `forked::WebTransportUpgrade`
gives the handler ownership of its own session.

```toml
h3-axum = { version = "0.4", features = ["forked-webtransport"] }
```

Enable WebTransport, extended CONNECT, and datagrams on the forked H3 server
builder and set its advertised session limit. Pass the resulting connection to
`forked::serve_webtransport_connection_with_axum` with a positive per-session
queue capacity.

```rust
use std::num::NonZeroUsize;

use axum::{Router, routing::any};
use h3_axum::forked::{self, WebTransportUpgrade, h3, h3_quinn};

async fn serve(conn: h3_quinn::quinn::Connection) -> Result<(), h3_axum::BoxError> {
    let app = Router::new().route(
        "/session",
        any(|upgrade: WebTransportUpgrade| async move {
            if let Ok(session) = upgrade.accept().await {
                let _ = session.closed().await;
            }
        }),
    );
    let connection = h3::server::builder()
        .enable_webtransport(true)
        .enable_extended_connect(true)
        .enable_datagram(true)
        .max_webtransport_sessions(2)
        .build(h3_quinn::Connection::new(conn))
        .await?;
    forked::serve_webtransport_connection_with_axum(app, connection, NonZeroUsize::new(8).unwrap())
        .await
}
```

Use `session.accept_stream()` and `session.read_datagram()` for incoming work.
The session also exposes the fork's native outgoing streams, datagram sending,
close capsules, and stream error mapping. A full stream queue rejects the
incoming stream, and a full datagram queue drops the incoming datagram.
Upstream WebTransport continues to use the crate-root API.

## WebTransport

WebTransport is opt-in because it adds the `h3-webtransport` and H3 datagram
dependencies:

```toml
h3-axum = { version = "0.3", features = ["webtransport"] }
```

The connection driver recognizes a WebTransport extended CONNECT request and
sends it through the same Axum router as ordinary HTTP/3 requests. The handler
claims the connection with the `WebTransportUpgrade` extractor:

```rust
use axum::{Router, routing::{any, get}};
use h3_axum::WebTransportUpgrade;

let app = Router::new()
    .route("/health", get(|| async { "ok" }))
    // `WebTransportUpgrade` rejects ordinary requests, so this route still
    // handles only a WebTransport extended CONNECT.
    .route("/session", any(webtransport));

async fn webtransport(upgrade: WebTransportUpgrade) {
    let session = upgrade.accept().await.expect("accept WebTransport session");

    // Own and drive `session` here until this WebTransport session ends.
    // For example: session.accept_bi().await, accept_uni(), or datagrams.
    run_session(session).await;
}

let mut builder = h3::server::builder();
builder
    .enable_webtransport(true)
    .enable_extended_connect(true)
    .enable_datagram(true)
    .max_webtransport_sessions(1);

let connection = builder
    .build(h3_quinn::Connection::new(quinn_connection))
    .await?;
h3_axum::serve_h3_connection_with_axum(app, connection).await?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

`accept()` must be awaited before the handler returns. A successful claim
transfers the complete HTTP/3 connection to the WebTransport session; the
handler's Axum response is therefore not sent. If a matching route chooses not
to call `accept()`, its normal Axum response is sent and the connection driver
continues accepting HTTP/3 requests. Listener ownership, TLS, QUIC transport
configuration and the WebTransport session loop remain application policy.

## Example

Complete working server in [`examples/server.rs`](examples/server.rs):

- Axum Router with extractors (Path, Query, Json)
- Quinn + h3 setup with TLS
- Connection lifecycle and graceful shutdown
- Error handling

Run it:

```bash
cargo run --example server

# Test:
curl --http3-only -k https://localhost:4433/
curl --http3-only -k https://localhost:4433/users/123
```

## License

MIT or Apache-2.0
