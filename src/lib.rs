//! # h3-axum
//!
//! Transport your Axum router over HTTP/3.
//!
//! Use your existing Axum handlers, extractors, and middleware with HTTP/3/QUIC
//! without changing your application code.
//!
//! ## Quick Start
//!
//! ```ignore
//! use h3_axum::serve_h3_with_axum;
//!
//! // Your normal Axum router (unchanged!)
//! let app = Router::new()
//!     .route("/", get(handler));
//!
//! // Serve it over H3 (one line)
//! serve_h3_with_axum(app, resolver).await?;
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod bridge;
mod connection;
#[cfg(feature = "forked")]
pub mod forked;
#[cfg(feature = "webtransport")]
mod webtransport;

use std::error::Error;

use bytes::Bytes;
use h3 as h3_backend;

#[cfg(feature = "webtransport")]
use bridge::send_axum_response;
use bridge::serve_resolved_h3_with_axum;

pub use connection::serve_h3_connection_with_axum;
#[cfg(feature = "webtransport")]
pub use webtransport::{WebTransportSession, WebTransportUpgrade, WebTransportUpgradeError};

/// Boxed error type
pub type BoxError = Box<dyn Error + Send + Sync + 'static>;

/// Check if an H3 connection error represents a graceful close.
///
/// HTTP/3 and QUIC have multiple ways to signal graceful connection closure.
/// This function identifies them to avoid logging benign closes as errors.
///
/// # Example
///
/// ```ignore
/// match h3_conn.accept().await {
///     Err(e) if is_graceful_h3_close(&e) => {
///         tracing::debug!("Connection closed gracefully");
///     }
///     Err(e) => {
///         tracing::error!("Connection error: {:?}", e);
///     }
///     // ...
/// }
/// ```
pub fn is_graceful_h3_close(err: &h3::error::ConnectionError) -> bool {
    // h3 0.0.8 maps transport-level QUIC ConnectionClosed errors to
    // Undefined, so its typed predicate cannot yet recognize that graceful
    // close. Keep the compatibility inspection until hyperium/h3#336 is part
    // of a published h3 release.
    let err_debug = format!("{err:?}");

    if err_debug.contains("NO_ERROR")
        || err_debug.contains("ApplicationClose: 0x0")
        || err_debug.contains("ApplicationClose(0x0)")
        || err_debug.contains("ConnectionClosed")
    {
        return true;
    }

    let mut source: &(dyn Error + 'static) = err;
    while let Some(error) = source.source() {
        let source_debug = format!("{error:?}");
        if source_debug.contains("NO_ERROR") || source_debug.contains("ApplicationClose") {
            return true;
        }
        source = error;
    }

    false
}

/// Serve an Axum Router over an H3 request.
///
/// This is the main function that bridges your existing Axum Router to HTTP/3.
/// It handles the H3 protocol details so your service doesn't have to.
///
/// # Example
///
/// ```ignore
/// use axum::{Router, routing::get};
/// use h3_axum::serve_h3_with_axum;
///
/// let app = Router::new()
///     .route("/", get(|| async { "Hello H3!" }));
///
/// // When you get an H3 request:
/// serve_h3_with_axum(app, resolver).await?;
/// ```
pub async fn serve_h3_with_axum<Q>(
    app: axum::Router,
    resolver: h3::server::RequestResolver<Q, Bytes>,
) -> Result<(), BoxError>
where
    Q: h3::quic::Connection<Bytes>,
    Q::BidiStream: h3::quic::BidiStream<Bytes>,
    <Q::BidiStream as h3::quic::BidiStream<Bytes>>::RecvStream: Send + Unpin + 'static,
{
    // Resolve the H3 request
    let (request_head, stream) = resolver.resolve_request().await?;
    serve_resolved_h3_with_axum::<Q>(app, request_head, stream).await
}
