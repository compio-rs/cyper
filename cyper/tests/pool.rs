use std::{
    net::{Ipv4Addr, SocketAddr},
    time::{Duration, Instant},
};

use compio::{
    io::{AsyncRead, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{sleep, timeout},
};
use cyper::Client;
use futures_util::{StreamExt, future::join, stream::FuturesUnordered};

const IDLE_TIMEOUT: Duration = Duration::from_millis(250);
const WINDOW: Duration = Duration::from_secs(3);

async fn listen() -> (TcpListener, SocketAddr) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    (listener, addr)
}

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

// These tests only send GET requests without a body. EOF between requests
// means the client closed the connection.
async fn read_request(mut socket: &TcpStream) -> bool {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let (n, bytes) = socket.read(Vec::with_capacity(1024)).await.unwrap();
        if n == 0 {
            assert!(head.is_empty(), "incomplete request headers");
            return false;
        }
        head.extend_from_slice(&bytes[..n]);
        assert!(head.len() <= 16 * 1024, "unexpectedly large headers");
    }
    true
}

async fn respond(mut socket: &TcpStream) {
    socket
        .write_all("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
        .await
        .0
        .unwrap();
}

async fn serve_request(socket: &TcpStream) -> bool {
    let received = read_request(socket).await;
    if received {
        respond(socket).await;
    }
    received
}

async fn check_idle_eviction(client: Client, idle: Duration, window: Duration) {
    let (listener, addr) = listen().await;
    let server = async {
        let (socket, _) = listener.accept().await.unwrap();
        assert!(read_request(&socket).await);
        let started = Instant::now();
        respond(&socket).await;
        assert!(!read_request(&socket).await, "expected EOF");
        started.elapsed()
    };

    // Keep the client alive without checking the connection out again.
    let (elapsed, ()) = timeout(window, join(server, get(&client, addr)))
        .await
        .expect("no EOF within the observation window");
    assert!(elapsed >= idle, "connection closed too early");
    drop(client);
}

#[compio::test]
#[ignore = "waits for the default 90-second idle timeout"]
async fn default_idle_timeout() {
    let client = Client::builder().no_proxy().build().unwrap();
    check_idle_eviction(client, Duration::from_secs(90), Duration::from_secs(210)).await;
}

#[compio::test]
async fn idle_connection_closes_without_another_request() {
    let client = Client::builder()
        .no_proxy()
        .pool_idle_timeout(IDLE_TIMEOUT)
        .build()
        .unwrap();
    check_idle_eviction(client, IDLE_TIMEOUT, WINDOW).await;
}

async fn check_reuse(client: Client, idle: Duration) {
    let (listener, addr) = listen().await;
    let server = async {
        let (socket, _) = listener.accept().await.unwrap();
        for _ in 0..2 {
            assert!(serve_request(&socket).await);
        }
        assert!(!read_request(&socket).await, "expected EOF");
    };
    let requests = async move {
        let other = client.clone();
        get(&client, addr).await;
        drop(client);
        sleep(idle).await;
        get(&other, addr).await;
    };

    timeout(Duration::from_secs(5), join(server, requests))
        .await
        .unwrap();
}

#[compio::test]
async fn clones_reuse_the_connection_until_the_last_client_is_dropped() {
    let client = Client::builder().no_proxy().build().unwrap();
    check_reuse(client, Duration::ZERO).await;
}

#[compio::test]
async fn disabling_idle_expiration_preserves_reuse() {
    let client = Client::builder()
        .no_proxy()
        .pool_idle_timeout(IDLE_TIMEOUT)
        .pool_idle_timeout(None)
        .build()
        .unwrap();
    check_reuse(client, WINDOW).await;
}

#[compio::test]
async fn zero_idle_limit_disables_pooling() {
    let (listener, addr) = listen().await;
    let client = Client::builder()
        .no_proxy()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap();
    let server = async {
        for _ in 0..2 {
            let (socket, _) = listener.accept().await.unwrap();
            assert!(serve_request(&socket).await);
            assert!(!read_request(&socket).await, "expected EOF");
        }
    };
    let requests = async {
        get(&client, addr).await;
        get(&client, addr).await;
    };
    timeout(WINDOW, join(server, requests)).await.unwrap();
}

#[compio::test]
async fn idle_limit_applies_separately_to_each_port() {
    async fn fill_pool(client: &Client) -> (SocketAddr, TcpStream, TcpStream) {
        let (listener, addr) = listen().await;
        let server = async {
            let (first, _) = listener.accept().await.unwrap();
            let (second, _) = listener.accept().await.unwrap();
            // Keep both requests in flight until both connections are in use.
            assert!(read_request(&first).await);
            assert!(read_request(&second).await);
            join(respond(&first), respond(&second)).await;
            (addr, first, second)
        };
        join(server, join(get(client, addr), get(client, addr)))
            .await
            .0
    }

    let client = Client::builder()
        .no_proxy()
        .pool_max_idle_per_host(1)
        .build()
        .unwrap();
    timeout(WINDOW, async {
        let (a, b) = join(fill_pool(&client), fill_pool(&client)).await;
        for (addr, first, second) in [a, b] {
            // One socket must close before another request, and the other
            // must serve that request without a new connection.
            let mut idle =
                FuturesUnordered::from_iter([serve_request(&first), serve_request(&second)]);
            assert_eq!(idle.next().await, Some(false));
            let (reused, ()) = join(idle.next(), get(&client, addr)).await;
            assert_eq!(reused, Some(true));
        }
    })
    .await
    .unwrap();
}
