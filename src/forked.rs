//! Serve an Axum router over HTTP/3 using the `h3-forked` family.

use bytes::Bytes;
use futures_util::{StreamExt, stream::FuturesUnordered};
use tokio::task::JoinSet;

use crate::BoxError;

/// The HTTP/3 implementation used by this module.
pub use fork_h3 as h3;
/// The Quinn adapter for this module's HTTP/3 implementation.
pub use fork_h3_quinn as h3_quinn;
/// The WebTransport implementation used by the forked connection driver.
#[cfg(feature = "forked-webtransport")]
pub use fork_h3_webtransport as h3_webtransport;

#[cfg(feature = "forked-webtransport")]
mod webtransport;
#[cfg(feature = "forked-webtransport")]
pub use webtransport::{
    WebTransportSession, WebTransportStream, WebTransportUpgrade, WebTransportUpgradeError,
    serve_webtransport_connection_with_axum,
};

use self::h3 as h3_backend;

// Compile the same HTTP bridge against the fork's distinct H3 types.
#[allow(clippy::duplicate_mod, reason = "each bridge uses its own H3 types")]
#[path = "bridge.rs"]
mod bridge;

/// An HTTP/3 server connection backed by the fork's Quinn adapter.
pub type QuinnH3Connection = h3::server::Connection<h3_quinn::Connection, Bytes>;

/// Resolve one forked HTTP/3 request and serve it through an Axum router.
pub async fn serve_h3_with_axum<Q>(
    app: axum::Router,
    resolver: h3::server::RequestResolver<Q, Bytes>,
) -> Result<(), BoxError>
where
    Q: h3::quic::Connection<Bytes>,
    Q::BidiStream: h3::quic::BidiStream<Bytes>,
    <Q::BidiStream as h3::quic::BidiStream<Bytes>>::RecvStream: Send + Unpin + 'static,
{
    let (head, stream) = resolver.resolve_request().await?;
    bridge::serve_resolved_h3_with_axum::<Q>(app, head, stream).await
}

/// Drive one forked HTTP/3 connection and serve its requests through an Axum router.
///
/// Request heads resolve independently. Each request gets its own task with a
/// streaming body. The caller supplies the accepted connection and owns its
/// TLS and QUIC configuration.
pub async fn serve_h3_connection_with_axum(
    app: axum::Router,
    mut connection: QuinnH3Connection,
) -> Result<(), BoxError> {
    let mut resolving = FuturesUnordered::new();
    let mut requests = JoinSet::new();
    let mut accepting = true;

    while accepting || !resolving.is_empty() {
        tokio::select! {
            Some(result) = requests.join_next() => result?,
            Some(resolved) = resolving.next() => {
                // H3 reports connection failures through accept. Errors local
                // to a request leave other streams on this connection usable.
                if let Ok((head, stream)) = resolved {
                    let app = app.clone();
                    requests.spawn(async move {
                        let _ = bridge::serve_resolved_h3_with_axum::<h3_quinn::Connection>(
                            app, head, stream,
                        ).await;
                    });
                }
            }
            accepted = connection.accept(), if accepting => {
                match accepted {
                    Ok(Some(resolver)) => resolving.push(resolver.resolve_request()),
                    Ok(None) => accepting = false,
                    Err(error) if error.is_h3_no_error() => accepting = false,
                    Err(error) => return Err(Box::new(error)),
                }
            }
        }
    }

    while let Some(result) = requests.join_next().await {
        result?;
    }

    Ok(())
}
