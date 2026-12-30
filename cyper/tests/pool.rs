use std::{
    net::{Ipv4Addr, SocketAddr},
    time::{Duration, Instant},
};

use compio::{
    io::{AsyncRead, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use cyper::Client;
use futures_util::future::join;

async fn get(client: &Client, addr: SocketAddr) {
    let response = client
        .get(format!("http://{addr}/"))
        .unwrap()
        .send()
        .await
        .unwrap();
    assert_eq!(response.version(), http::Version::HTTP_11);
    assert_eq!(&response.bytes().await.unwrap()[..], b"OK");
}

async fn read_request(mut socket: &TcpStream) {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let (n, bytes) = socket.read(Vec::with_capacity(1024)).await.unwrap();
        assert!(n > 0, "client closed before sending headers");
        head.extend_from_slice(&bytes[..n]);
        assert!(head.len() <= 16 * 1024, "unexpectedly large headers");
    }
}

async fn respond(mut socket: &TcpStream) {
    socket
        .write_all("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
        .await
        .0
        .unwrap();
}

async fn expect_eof(mut socket: &TcpStream) {
    let (n, _) = socket.read(Vec::with_capacity(1)).await.unwrap();
    assert_eq!(n, 0, "expected EOF");
}

#[compio::test]
#[ignore = "waits for the default 90-second idle timeout"]
async fn idle_connection_closes_without_another_request() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let client = Client::builder().no_proxy().build().unwrap();

    let server = async {
        let (socket, _) = listener.accept().await.unwrap();
        read_request(&socket).await;
        let started = Instant::now();
        respond(&socket).await;
        expect_eof(&socket).await;
        started.elapsed()
    };

    // Keep the client alive without checking the connection out again.
    let (elapsed, ()) = timeout(Duration::from_secs(210), join(server, get(&client, addr)))
        .await
        .expect("no EOF within the observation window");
    assert!(
        elapsed >= Duration::from_secs(90),
        "connection closed too early"
    );
    drop(client);
}

#[compio::test]
async fn clones_reuse_the_connection_until_the_last_client_is_dropped() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let client = Client::builder().no_proxy().build().unwrap();

    let server = async {
        let (socket, _) = listener.accept().await.unwrap();
        for _ in 0..2 {
            read_request(&socket).await;
            respond(&socket).await;
        }
        expect_eof(&socket).await;
    };
    let requests = async move {
        let other = client.clone();
        get(&client, addr).await;
        drop(client);
        get(&other, addr).await;
    };

    timeout(Duration::from_secs(5), join(server, requests))
        .await
        .unwrap();
}
