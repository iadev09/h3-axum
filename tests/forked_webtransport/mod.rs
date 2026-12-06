use std::num::NonZeroUsize;

use axum::{
    Router,
    routing::{any, get},
};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use h3::{
    ext::Protocol,
    proto::{
        coding::Encode,
        frame::{Frame, SettingId, Settings},
        headers::Header,
        varint::VarInt,
    },
    stream::BidiStreamHeader,
    webtransport::SessionId,
};
use h3_axum::forked::{self, WebTransportStream, WebTransportUpgrade, h3, h3_quinn};
use http::{Request, StatusCode};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
};

use super::{TEST_DEADLINE, TestServer};

#[tokio::test]
async fn ordinary_http_and_two_webtransport_sessions_share_a_connection() {
    tokio::time::timeout(TEST_DEADLINE, async {
        let (closed_tx, mut closed_rx) = mpsc::channel(2);
        let app = Router::new()
            .route("/ready", get(|| async { "ready" }))
            .route(
                "/wt",
                any(move |upgrade: WebTransportUpgrade| {
                    let closed_tx = closed_tx.clone();
                    async move {
                        let session = upgrade.accept().await.expect("accept WebTransport session");
                        loop {
                            tokio::select! {
                                stream = session.accept_stream() => match stream {
                                    Some(WebTransportStream::Bidirectional(mut stream)) => {
                                        let mut payload = Vec::new();
                                        stream.read_to_end(&mut payload).await.unwrap();
                                        stream.write_all(&payload).await.unwrap();
                                        stream.shutdown().await.unwrap();
                                    }
                                    Some(WebTransportStream::Unidirectional(_)) => {}
                                    None => break,
                                },
                                payload = session.read_datagram() => match payload {
                                    Some(payload) => session.send_datagram(payload).unwrap(),
                                    None => break,
                                },
                            }
                        }
                        let close = session.closed().await.expect("receive session close");
                        closed_tx.send((session.session_id(), close)).await.unwrap();
                    }
                }),
            );
        let mut server = TestServer::with_quinn_connection(move |connection| async move {
            let connection = h3::server::builder()
                .enable_webtransport(true)
                .enable_extended_connect(true)
                .enable_datagram(true)
                .max_webtransport_sessions(2)
                .build(h3_quinn::Connection::new(connection))
                .await
                .unwrap();
            forked::serve_webtransport_connection_with_axum(
                app,
                connection,
                NonZeroUsize::new(4).unwrap(),
            )
            .await
            .expect("serve HTTP/3 and WebTransport");
        });
        let (_endpoint, peer) = server.connect_quinn().await;
        let mut control = peer.open_uni().await.unwrap();
        let mut settings = Settings::default();
        for setting in [
            SettingId::ENABLE_WEBTRANSPORT,
            SettingId::H3_DATAGRAM,
            SettingId::ENABLE_CONNECT_PROTOCOL,
        ] {
            settings.insert(setting, 1).unwrap();
        }
        let mut wire = BytesMut::new();
        wire.put_u8(0); // HTTP/3 control stream type.
        Frame::<Bytes>::Settings(settings).encode(&mut wire);
        control.write_all(&wire).await.unwrap();
        let mut critical_streams = Vec::new();
        let mut server_control = loop {
            let mut stream = peer.accept_uni().await.unwrap();
            if read_varint(&mut stream).await == 0 {
                break stream;
            }
            critical_streams.push(stream);
        };
        assert_eq!(read_varint(&mut server_control).await, 4);
        let size = read_varint(&mut server_control).await as usize;
        let mut settings = vec![0; size];
        server_control.read_exact(&mut settings).await.unwrap();

        let ((mut first, mut first_recv), (mut second, _second_recv)) =
            tokio::join!(connect_session(&peer), connect_session(&peer),);
        let first_id = SessionId::try_from(u64::from(first.id())).unwrap();
        let second_id = SessionId::try_from(u64::from(second.id())).unwrap();
        assert_ne!(first_id, second_id);
        tokio::join!(
            echo_stream(&peer, first_id, b"first session"),
            echo_stream(&peer, second_id, b"second session"),
            ordinary_request(&peer),
        );

        // HTTP Datagrams carry the quarter CONNECT stream ID on the wire.
        let mut datagram = BytesMut::new();
        VarInt::from_u64(u64::from(second_id) / 4)
            .unwrap()
            .encode(&mut datagram);
        datagram.extend_from_slice(b"second datagram");
        let datagram = datagram.freeze();
        peer.send_datagram(datagram.clone()).unwrap();
        assert_eq!(peer.read_datagram().await.unwrap(), datagram);

        send_close(&mut first, 7, b"first done").await;
        let (id, close) = closed_rx.recv().await.unwrap();
        assert_eq!(id, first_id);
        assert_eq!((close.code, close.reason.as_str()), (7, "first done"));
        first_recv
            .read_to_end(256)
            .await
            .expect("first CONNECT ends");
        tokio::join!(
            echo_stream(&peer, second_id, b"still open"),
            ordinary_request(&peer)
        );

        send_close(&mut second, 0, b"second done").await;
        let (id, _) = closed_rx.recv().await.unwrap();
        assert_eq!(id, second_id);
        peer.close(
            h3::error::Code::H3_NO_ERROR.value().try_into().unwrap(),
            b"done",
        );
        (&mut server.task).await.expect("server task joins");
    })
    .await
    .expect("forked WebTransport test reached its declared deadline");
}

async fn connect_session(peer: &quinn::Connection) -> (quinn::SendStream, quinn::RecvStream) {
    let (mut send, mut recv) = peer.open_bi().await.unwrap();
    let mut request = Request::connect("https://localhost/wt").body(()).unwrap();
    request.extensions_mut().insert(Protocol::WEB_TRANSPORT);
    send.write_all(&request_head(request)).await.unwrap();
    assert_eq!(response_status(&mut recv).await, StatusCode::OK);
    (send, recv)
}

async fn ordinary_request(peer: &quinn::Connection) {
    let (mut send, mut recv) = peer.open_bi().await.unwrap();
    send.write_all(&request_head(
        Request::get("https://localhost/ready").body(()).unwrap(),
    ))
    .await
    .unwrap();
    send.finish().unwrap();
    assert_eq!(response_status(&mut recv).await, StatusCode::OK);
    let wire = recv.read_to_end(1024).await.unwrap();
    let mut wire = wire.as_slice();
    let mut body = Vec::new();
    while wire.has_remaining() {
        let kind = VarInt::decode(&mut wire).unwrap().into_inner();
        let size = VarInt::decode(&mut wire).unwrap().into_inner() as usize;
        let payload = wire.copy_to_bytes(size);
        if kind == 0 {
            body.extend_from_slice(&payload);
        }
    }
    assert_eq!(body, b"ready");
}

async fn echo_stream(peer: &quinn::Connection, id: SessionId, payload: &[u8]) {
    let (mut send, mut recv) = peer.open_bi().await.unwrap();
    let mut wire = BytesMut::new();
    BidiStreamHeader::WebTransportBidi(id).encode(&mut wire);
    wire.extend_from_slice(payload);
    send.write_all(&wire).await.unwrap();
    send.finish().unwrap();
    assert_eq!(recv.read_to_end(128).await.unwrap(), payload);
}

fn request_head(request: Request<()>) -> BytesMut {
    let (parts, ()) = request.into_parts();
    let headers =
        Header::request(parts.method, parts.uri, parts.headers, parts.extensions).unwrap();
    let mut encoded = BytesMut::new();
    h3::qpack::encode_stateless(&mut encoded, headers).unwrap();
    let encoded = encoded.freeze();
    let mut wire = BytesMut::new();
    Frame::<Bytes>::Headers(encoded.clone()).encode(&mut wire);
    wire.extend_from_slice(&encoded);
    wire
}

async fn response_status(recv: &mut quinn::RecvStream) -> StatusCode {
    loop {
        let kind = read_varint(recv).await;
        let size = read_varint(recv).await as usize;
        let mut payload = vec![0; size];
        recv.read_exact(&mut payload).await.unwrap();
        if kind == 1 {
            let decoded = h3::qpack::decode_stateless(&mut payload.as_slice(), 1024).unwrap();
            return Header::try_from(decoded.fields)
                .unwrap()
                .into_response_parts()
                .unwrap()
                .0;
        }
    }
}

async fn read_varint(recv: &mut quinn::RecvStream) -> u64 {
    let mut value = [0; 8];
    recv.read_exact(&mut value[..1]).await.unwrap();
    let size = 1 << (value[0] >> 6);
    recv.read_exact(&mut value[1..size]).await.unwrap();
    VarInt::decode(&mut &value[..size]).unwrap().into_inner()
}

async fn send_close(send: &mut quinn::SendStream, code: u32, reason: &[u8]) {
    let mut capsule = BytesMut::new();
    VarInt::from_u32(0x2843).encode(&mut capsule); // CLOSE_WEBTRANSPORT_SESSION.
    VarInt::from_u64((4 + reason.len()) as u64)
        .unwrap()
        .encode(&mut capsule);
    capsule.put_u32(code);
    capsule.extend_from_slice(reason);
    let capsule = capsule.freeze();
    let mut data = BytesMut::new();
    Frame::Data(capsule.clone()).encode(&mut data);
    data.extend_from_slice(&capsule);
    send.write_all(&data).await.unwrap();
    send.finish().unwrap();
}
