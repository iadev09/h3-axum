use std::{
    collections::HashMap,
    error::Error,
    fmt, io,
    num::NonZeroUsize,
    ops::Deref,
    pin::Pin,
    sync::{Arc, Mutex},
};

use axum::{Router, body::Body, extract::FromRequestParts};
use bytes::Bytes;
use futures_util::{StreamExt, stream::FuturesUnordered};
use http::{Method, Request, StatusCode, request::Parts};
use tokio::{
    sync::{Mutex as AsyncMutex, Semaphore, mpsc, oneshot},
    task::JoinSet,
};
use tower::{ServiceExt, util::Oneshot};

use super::{QuinnH3Connection, bridge, h3, h3_quinn, h3_webtransport};
use crate::BoxError;
use h3::{
    error::StreamError,
    ext::Protocol,
    quic::{RecvStream, SendStream},
    webtransport::SessionId,
};
use h3_webtransport::server::{AcceptedBi, IncomingStream, WebTransportConnection};

type NativeSession = h3_webtransport::server::WebTransportSession<h3_quinn::Connection, Bytes>;
type RequestStream = h3::server::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>;
type SessionReply = oneshot::Sender<Result<WebTransportSession, StreamError>>;

// This is a wire code, so use the h3 traits when rejecting a stream.
const WT_BUFFERED_STREAM_REJECTED: u64 = 0x3994bd84;

/// An incoming stream belonging to one forked WebTransport session.
pub enum WebTransportStream {
    /// A stream on which both sides can send and receive.
    Bidirectional(h3_webtransport::stream::BidiStream<h3_quinn::BidiStream<Bytes>, Bytes>),
    /// The receive half of a peer-initiated unidirectional stream.
    Unidirectional(h3_webtransport::stream::RecvStream<h3_quinn::RecvStream, Bytes>),
}

/// One accepted CONNECT session. Outgoing streams and session closure use
/// the fork's native session API.
pub struct WebTransportSession {
    native: NativeSession,
    streams: AsyncMutex<mpsc::Receiver<WebTransportStream>>,
    datagrams: AsyncMutex<mpsc::Receiver<Bytes>>,
}

impl Deref for WebTransportSession {
    type Target = NativeSession;

    fn deref(&self) -> &Self::Target {
        &self.native
    }
}

impl WebTransportSession {
    /// Receive the next peer-initiated stream for this session, or `None` on closure.
    pub async fn accept_stream(&self) -> Option<WebTransportStream> {
        let mut streams = self.streams.lock().await;
        tokio::select! {
            biased;
            _ = self.closed() => None,
            stream = streams.recv() => stream,
        }
    }

    /// Receive a datagram payload for this session, or `None` on closure.
    pub async fn read_datagram(&self) -> Option<Bytes> {
        let mut datagrams = self.datagrams.lock().await;
        tokio::select! {
            biased;
            _ = self.closed() => None,
            payload = datagrams.recv() => payload,
        }
    }
}

/// Extractor for a WebTransport CONNECT routed by the forked connection driver.
#[derive(Clone)]
pub struct WebTransportUpgrade {
    claim: Arc<Mutex<Option<oneshot::Sender<SessionReply>>>>,
}

impl WebTransportUpgrade {
    /// Accept the session while the connection driver continues serving other work.
    ///
    /// Await this from the handler. Returning without accepting sends the
    /// handler's HTTP response. After acceptance, the handler owns the session.
    pub async fn accept(self) -> Result<WebTransportSession, WebTransportUpgradeError> {
        let claim = self
            .claim
            .lock()
            .map_err(|_| WebTransportUpgradeError::DriverClosed)?
            .take()
            .ok_or(WebTransportUpgradeError::AlreadyClaimed)?;
        let (reply, session) = oneshot::channel();
        claim
            .send(reply)
            .map_err(|_| WebTransportUpgradeError::DriverClosed)?;
        session
            .await
            .map_err(|_| WebTransportUpgradeError::DriverClosed)?
            .map_err(WebTransportUpgradeError::Handshake)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for WebTransportUpgrade {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, StatusCode> {
        parts
            .extensions
            .get::<Self>()
            .cloned()
            .ok_or(StatusCode::BAD_REQUEST)
    }
}

/// Why a forked WebTransport CONNECT could not be accepted.
#[derive(Debug)]
pub enum WebTransportUpgradeError {
    /// The handler has already claimed this request.
    AlreadyClaimed,
    /// The request or its connection driver ended before the handshake completed.
    DriverClosed,
    /// The HTTP/3 session handshake failed.
    Handshake(StreamError),
}

impl fmt::Display for WebTransportUpgradeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyClaimed => f.write_str("WebTransport request already claimed"),
            Self::DriverClosed => f.write_str("WebTransport request ended before acceptance"),
            Self::Handshake(error) => write!(f, "WebTransport handshake failed: {error}"),
        }
    }
}

impl Error for WebTransportUpgradeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Handshake(error) => Some(error),
            _ => None,
        }
    }
}

struct ClaimedUpgrade {
    request: Request<()>,
    stream: RequestStream,
    reply: SessionReply,
    response: Pin<Box<Oneshot<Router, Request<Body>>>>,
}

async fn route_upgrade(
    app: Router,
    request: Request<()>,
    stream: RequestStream,
) -> Option<ClaimedUpgrade> {
    let (claim, mut claimed) = oneshot::channel();
    let upgrade = WebTransportUpgrade {
        claim: Arc::new(Mutex::new(Some(claim))),
    };
    let mut routed = request.clone().map(|()| Body::empty());
    routed.extensions_mut().insert(upgrade);
    let mut response = Box::pin(app.oneshot(routed));

    tokio::select! {
        biased;
        Ok(reply) = &mut claimed => Some(ClaimedUpgrade { request, stream, reply, response }),
        Ok(response) = &mut response => {
            drop(claimed);
            let (send_stream, _) = stream.split();
            let _ = bridge::send_axum_response(send_stream, response).await;
            None
        }
    }
}

struct SessionRoute {
    streams: mpsc::Sender<WebTransportStream>,
    datagrams: mpsc::Sender<Bytes>,
}

/// Drive HTTP/3 and forked WebTransport sessions on one connection.
///
/// Configure WebTransport, extended CONNECT, datagrams, and the advertised
/// session limit on the HTTP/3 builder. `incoming_capacity` bounds each session's
/// stream and datagram queues. Incoming streams before a claim or beyond that
/// limit are rejected. Datagram payloads without queue space are discarded.
pub async fn serve_webtransport_connection_with_axum(
    app: Router,
    connection: QuinnH3Connection,
    incoming_capacity: NonZeroUsize,
) -> Result<(), BoxError> {
    let capacity = incoming_capacity.get();
    if capacity > Semaphore::MAX_PERMITS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "WebTransport queue capacity is too large",
        )
        .into());
    }
    let mut connection = WebTransportConnection::new(connection);
    let mut datagrams = connection.datagram_reader();
    let mut resolving = FuturesUnordered::new();
    let mut routing = FuturesUnordered::new();
    let mut retired = FuturesUnordered::new();
    let mut tasks = JoinSet::new();
    let mut sessions = HashMap::<SessionId, SessionRoute>::new();
    let mut accepting = true;

    while accepting || !resolving.is_empty() || !routing.is_empty() {
        tokio::select! {
            Some(result) = tasks.join_next() => result?,
            Some(id) = retired.next() => { sessions.remove(&id); }
            Some(claim) = routing.next() => {
                let Some(claim) = claim else { continue };
                let ClaimedUpgrade { request, stream, reply, response } = claim;
                let id = SessionId::from(stream.send_id());
                let (streams, incoming_streams) = mpsc::channel(capacity);
                let (datagrams, incoming_datagrams) = mpsc::channel(capacity);
                let receiver_lifetime = streams.clone();
                retired.push(async move {
                    receiver_lifetime.closed().await;
                    id
                });
                sessions.insert(id, SessionRoute { streams, datagrams });
                // Register the queues before the acceptance future sends 200.
                let handshake = connection.accept_session(request, stream);
                tasks.spawn(async move {
                    let result = handshake.await.map(|native| WebTransportSession {
                        native,
                        streams: AsyncMutex::new(incoming_streams),
                        datagrams: AsyncMutex::new(incoming_datagrams),
                    });
                    if reply.send(result).is_ok() {
                        let _ = response.await;
                    }
                });
            }
            Some(resolved) = resolving.next() => {
                match resolved {
                    Ok(AcceptedBi::Request(head, stream)) if head.method() == Method::CONNECT
                        && head.extensions().get::<Protocol>() == Some(&Protocol::WEB_TRANSPORT) => {
                        routing.push(route_upgrade(app.clone(), head, stream));
                    }
                    Ok(AcceptedBi::Request(head, stream)) => {
                        let app = app.clone();
                        tasks.spawn(async move {
                            let _ = bridge::serve_resolved_h3_with_axum::<h3_quinn::Connection>(app, head, stream).await;
                        });
                    }
                    Ok(AcceptedBi::BidiStream(id, stream)) => {
                        route_stream(&sessions, id, WebTransportStream::Bidirectional(stream));
                    }
                    Err(_) => {} // Connection errors are reported by the driver.
                }
            }
            incoming = connection.accept(), if accepting => {
                match incoming {
                    Ok(Some(IncomingStream::Bidirectional(resolver))) => resolving.push(resolver.resolve()),
                    Ok(Some(IncomingStream::Unidirectional(id, stream))) => {
                        route_stream(&sessions, id, WebTransportStream::Unidirectional(stream));
                    }
                    Ok(None) => accepting = false,
                    Err(error) if error.is_h3_no_error() => accepting = false,
                    Err(error) => return Err(error.into()),
                }
            }
            datagram = datagrams.read_datagram(), if accepting => {
                match datagram {
                    Ok(datagram) => {
                        if let Some(session) = sessions.get(&SessionId::from(datagram.stream_id())) {
                            let _ = session.datagrams.try_send(datagram.into_payload());
                        }
                    }
                    Err(error) if error.is_h3_no_error() => accepting = false,
                    Err(error) => return Err(error.into()),
                }
            }
        }
    }

    drop(retired);
    drop(sessions);
    while let Some(result) = tasks.join_next().await {
        result?;
    }
    Ok(())
}

fn route_stream(
    sessions: &HashMap<SessionId, SessionRoute>,
    id: SessionId,
    stream: WebTransportStream,
) {
    let stream = match sessions.get(&id) {
        Some(session) => match session.streams.try_send(stream) {
            Ok(()) => return,
            Err(error) => error.into_inner(),
        },
        None => stream,
    };
    match stream {
        WebTransportStream::Bidirectional(mut stream) => {
            SendStream::<Bytes>::reset(&mut stream, WT_BUFFERED_STREAM_REJECTED);
            RecvStream::stop_sending(&mut stream, WT_BUFFERED_STREAM_REJECTED);
        }
        WebTransportStream::Unidirectional(mut stream) => {
            RecvStream::stop_sending(&mut stream, WT_BUFFERED_STREAM_REJECTED);
        }
    }
}
