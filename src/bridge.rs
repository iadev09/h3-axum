use std::{
    pin::Pin,
    task::{Context, Poll},
};

use bytes::{Buf, Bytes};
use http::{Request, Response};
use http_body::{Body, Frame};

use super::h3_backend as h3;
use crate::BoxError;

/// An Axum request body backed directly by an HTTP/3 receive stream.
///
/// Keeping the request body on the QUIC stream preserves transport
/// backpressure and lets a handler start producing a response before the
/// request body has been fully received.
struct H3RequestBody<S>
where
    S: h3::quic::RecvStream,
{
    stream: h3::server::RequestStream<S, Bytes>,
    data_complete: bool,
    trailers_complete: bool,
}

impl<S> H3RequestBody<S>
where
    S: h3::quic::RecvStream,
{
    fn new(stream: h3::server::RequestStream<S, Bytes>) -> Self {
        Self {
            stream,
            data_complete: false,
            trailers_complete: false,
        }
    }
}

impl<S> Body for H3RequestBody<S>
where
    S: h3::quic::RecvStream + Unpin,
{
    type Data = Bytes;
    type Error = h3::error::StreamError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        if !self.data_complete {
            match self.stream.poll_recv_data(cx) {
                Poll::Ready(Ok(Some(mut chunk))) => {
                    let bytes = chunk.copy_to_bytes(chunk.remaining());
                    return Poll::Ready(Some(Ok(Frame::data(bytes))));
                }
                Poll::Ready(Ok(None)) => self.data_complete = true,
                Poll::Ready(Err(error)) => return Poll::Ready(Some(Err(error))),
                Poll::Pending => return Poll::Pending,
            }
        }

        if self.trailers_complete {
            return Poll::Ready(None);
        }

        match self.stream.poll_recv_trailers(cx) {
            Poll::Ready(Ok(Some(trailers))) => {
                self.trailers_complete = true;
                Poll::Ready(Some(Ok(Frame::trailers(trailers))))
            }
            Poll::Ready(Ok(None)) => {
                self.trailers_complete = true;
                Poll::Ready(None)
            }
            Poll::Ready(Err(error)) => {
                self.trailers_complete = true;
                Poll::Ready(Some(Err(error)))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

pub(crate) async fn serve_resolved_h3_with_axum<Q>(
    app: axum::Router,
    request_head: Request<()>,
    stream: h3::server::RequestStream<Q::BidiStream, Bytes>,
) -> Result<(), BoxError>
where
    Q: h3::quic::Connection<Bytes>,
    Q::BidiStream: h3::quic::BidiStream<Bytes>,
    <Q::BidiStream as h3::quic::BidiStream<Bytes>>::RecvStream: Send + Unpin + 'static,
{
    let (send_stream, recv_stream) = stream.split();

    // Build Axum request
    let (parts, _) = request_head.into_parts();
    let body = axum::body::Body::new(H3RequestBody::new(recv_stream));
    let axum_req = Request::from_parts(parts, body);

    // Call Axum router
    let axum_resp = tower::ServiceExt::oneshot(app, axum_req).await?;

    send_axum_response(send_stream, axum_resp).await
}

pub(crate) async fn send_axum_response<S>(
    mut send_stream: h3::server::RequestStream<S, Bytes>,
    axum_resp: Response<axum::body::Body>,
) -> Result<(), BoxError>
where
    S: h3::quic::SendStream<Bytes>,
{
    // Send response back over H3
    let (parts, axum_body) = axum_resp.into_parts();
    let head_only: Response<()> = Response::from_parts(parts, ());
    send_stream.send_response(head_only).await?;

    // Forward each body frame so streaming responses retain backpressure and
    // response trailers are not discarded.
    let mut body_stream = std::pin::pin!(axum_body);
    while let Some(frame_result) = http_body_util::BodyExt::frame(&mut body_stream).await {
        let frame = frame_result?;
        match frame.into_data() {
            Ok(chunk) if !chunk.is_empty() => send_stream.send_data(chunk).await?,
            Ok(_) => {}
            Err(frame) => {
                if let Ok(trailers) = frame.into_trailers() {
                    send_stream.send_trailers(trailers).await?;
                }
            }
        }
    }

    send_stream.finish().await?;

    Ok(())
}
