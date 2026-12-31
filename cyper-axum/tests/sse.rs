use std::{
    convert::Infallible,
    io::{Read, Write},
    net::{Ipv4Addr, TcpStream},
    time::Duration,
};

use axum::{Router, routing::get};
use compio::net::TcpListener;
use cyper_axum::sse::{Event, KeepAlive, Sse};
use futures_util::stream::{self, Stream, StreamExt};

async fn handler() -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let stream =
        stream::once(async { Ok(Event::default().data("hello")) }).chain(stream::pending());
    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_millis(50))
            .text("ping"),
    )
}

// Regression test for https://github.com/compio-rs/cyper/issues/72
#[compio::test]
async fn keep_alive_does_not_panic() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0u16))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    compio::runtime::spawn(async move {
        cyper_axum::serve(listener, Router::new().route("/sse", get(handler)))
            .await
            .unwrap();
    })
    .detach();

    let received = compio::runtime::spawn_blocking(move || {
        let mut client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client
            .write_all(b"GET /sse HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut received = Vec::new();
        let mut buf = [0u8; 1024];
        while received.windows(6).filter(|w| w == b": ping").count() < 2 {
            let n = client.read(&mut buf).unwrap();
            assert!(n > 0, "connection closed early");
            received.extend_from_slice(&buf[..n]);
        }
        String::from_utf8(received).unwrap()
    })
    .await
    .unwrap();

    assert!(received.starts_with("HTTP/1.1 200 OK"));
    assert!(received.contains("text/event-stream"));
    assert!(received.contains("data: hello"));
}
