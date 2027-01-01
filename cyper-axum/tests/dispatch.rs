use std::{
    convert::Infallible,
    future::{Future, IntoFuture, pending, ready},
    io,
    net::{Ipv4Addr, SocketAddr},
    rc::Rc,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use axum::{Router, body::Body, extract::Request, response::Response, routing::get};
use compio::{
    dispatcher::Dispatcher,
    net::{SocketWithState, TcpListener, TcpStream},
    runtime::fd::PollFd,
    time::timeout,
};
use cyper_axum::{DispatchListener, IncomingStream, Listener, ListenerExt, TapIo, dispatch};
use futures_channel::oneshot;
use futures_util::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt,
    future::{Either, select},
    io::BufReader,
    join, pin_mut, poll,
};
use tower::service_fn;

const TIMEOUT: Duration = Duration::from_secs(5);
type Socket = PollFd<SocketWithState>;

fn pool() -> Dispatcher {
    Dispatcher::builder()
        .worker_threads(1.try_into().unwrap())
        .build()
        .unwrap()
}

async fn tcp_listener() -> TcpListener {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap()
}

async fn tcp_client(addr: SocketAddr) -> (BufReader<Socket>, SocketAddr) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let peer = stream.local_addr().unwrap();
    let io = stream.into_poll_fd().unwrap();
    io.set_nonblocking(true).unwrap();
    (BufReader::new(io), peer)
}

async fn send(io: &mut (impl AsyncWrite + Unpin), path: &str) {
    io.write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
        .await
        .unwrap();
}

async fn response(io: &mut BufReader<impl AsyncRead + Unpin>) -> String {
    let mut line = String::new();
    io.read_line(&mut line).await.unwrap();
    assert_eq!(line, "HTTP/1.1 200 OK\r\n");
    let mut len = None;
    loop {
        line.clear();
        assert_ne!(io.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.strip_prefix("content-length: ") {
            len = Some(value.trim().parse().unwrap());
        }
    }
    let mut body = vec![0; len.unwrap()];
    io.read_exact(&mut body).await.unwrap();
    String::from_utf8(body).unwrap()
}

async fn drive<T>(
    server: &mut (impl Future<Output = io::Result<()>> + Unpin),
    client: impl Future<Output = T>,
) -> T {
    pin_mut!(client);
    match select(server, client).await {
        Either::Left((result, _)) => panic!("server ended before client: {result:?}"),
        Either::Right((result, _)) => result,
    }
}

#[compio::test]
async fn tcp_handoff_keeps_peer_metadata_and_connection_on_worker() {
    timeout(TIMEOUT, async {
        type Tapped = TapIo<TcpListener, fn(&mut Socket)>;
        let acceptor = thread::current().id();
        let listener: Tapped = tcp_listener().await.tap_io(|io| {
            assert!(io.tcp_nodelay().unwrap());
            io.set_tcp_nodelay(false).unwrap();
        });
        let make = service_fn(move |incoming: IncomingStream<'_, Tapped>| {
            let worker = thread::current().id();
            assert_ne!(worker, acceptor);
            let peer = Rc::new(incoming.remote_addr().to_string());
            ready(Ok::<_, Infallible>(service_fn(move |_: Request| {
                assert_eq!(thread::current().id(), worker);
                ready(Ok::<_, Infallible>(Response::new(Body::from(
                    peer.to_string(),
                ))))
            })))
        });
        let pool = Arc::new(pool());
        let server = dispatch(listener, make).with_pool(pool.clone());
        let addr = server.local_addr().unwrap();
        let mut server = server.into_future();
        let mut client = drive(&mut server, async {
            let (mut client, peer) = tcp_client(addr).await;
            for _ in 0..2 {
                send(client.get_mut(), "/").await;
                assert_eq!(response(&mut client).await, peer.to_string());
            }
            client
        })
        .await;

        drop(server);
        assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
        Arc::into_inner(pool).unwrap().join().await.unwrap();
    })
    .await
    .unwrap();
}

#[compio::test]
async fn graceful_shutdown_drains_requests_not_the_shared_pool() {
    timeout(TIMEOUT, async {
        let pool = Arc::new(pool());
        let (unrelated_tx, unrelated_rx) = oneshot::channel();
        let unrelated = pool
            .dispatch(async move || unrelated_rx.await.unwrap())
            .unwrap();
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let gate = Arc::new(Mutex::new(Some((started_tx, release_rx))));
        let app = Router::new().route("/", get(|| async { "fast" })).route(
            "/slow",
            get(move || {
                let (started, release) = gate.lock().unwrap().take().unwrap();
                async move {
                    started.send(()).unwrap();
                    release.await.unwrap();
                    "slow"
                }
            }),
        );
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server = dispatch(tcp_listener().await, app)
            .with_pool(pool.clone())
            .with_graceful_shutdown(async { shutdown_rx.await.unwrap() });
        let addr = server.local_addr().unwrap();
        let mut server = server.into_future();
        let mut slow = drive(&mut server, async {
            let (mut slow, _) = tcp_client(addr).await;
            send(slow.get_mut(), "/slow").await;
            started_rx.await.unwrap();

            let (mut fast, _) = tcp_client(addr).await;
            send(fast.get_mut(), "/").await;
            assert_eq!(response(&mut fast).await, "fast");
            slow
        })
        .await;

        shutdown_tx.send(()).unwrap();
        assert!(poll!(&mut server).is_pending());
        release_tx.send(()).unwrap();
        let (result, body) = join!(server, response(&mut slow));
        result.unwrap();
        assert_eq!(body, "slow");
        assert_eq!(slow.read(&mut [0]).await.unwrap(), 0);
        unrelated_tx.send("still running").unwrap();
        assert_eq!(unrelated.await.unwrap(), "still running");
        Arc::into_inner(pool).unwrap().join().await.unwrap();
    })
    .await
    .unwrap();
}

#[compio::test]
async fn graceful_shutdown_closes_queued_socket_without_waiting_for_worker() {
    timeout(TIMEOUT, async {
        let pool = Arc::new(
            Dispatcher::builder()
                .worker_threads(1.try_into().unwrap())
                .concurrent(false)
                .build()
                .unwrap(),
        );
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let unrelated = pool
            .dispatch(async move || {
                started_tx.send(()).unwrap();
                release_rx.await.unwrap();
            })
            .unwrap();
        started_rx.await.unwrap();

        let (accepted_tx, accepted_rx) = oneshot::channel();
        let mut accepted_tx = Some(accepted_tx);
        let listener = tcp_listener().await.tap_io(move |_| {
            accepted_tx.take().unwrap().send(()).unwrap();
        });
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server = dispatch(listener, Router::new())
            .with_pool(pool.clone())
            .with_graceful_shutdown(async { shutdown_rx.await.unwrap() });
        let addr = server.local_addr().unwrap();
        let mut server = server.into_future();

        let mut client = drive(&mut server, async {
            let (client, _) = tcp_client(addr).await;
            accepted_rx.await.unwrap();
            client
        })
        .await;

        shutdown_tx.send(()).unwrap();
        server.await.unwrap();
        assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
        release_tx.send(()).unwrap();
        unrelated.await.unwrap();
        Arc::into_inner(pool).unwrap().join().await.unwrap();
    })
    .await
    .unwrap();
}

#[compio::test]
async fn graceful_shutdown_closes_connection_waiting_for_make_service() {
    timeout(TIMEOUT, async {
        let (started_tx, started_rx) = oneshot::channel();
        let started = Arc::new(Mutex::new(Some(started_tx)));
        let make = service_fn(move |_: IncomingStream<'_, TcpListener>| {
            started.lock().unwrap().take().unwrap().send(()).unwrap();
            pending::<Result<Router, Infallible>>()
        });
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server = dispatch(tcp_listener().await, make)
            .with_graceful_shutdown(async { shutdown_rx.await.unwrap() })
            .with_pool(pool());
        let addr = server.local_addr().unwrap();
        let mut server = server.into_future();
        let mut client = drive(&mut server, async {
            let (client, _) = tcp_client(addr).await;
            started_rx.await.unwrap();
            client
        })
        .await;
        shutdown_tx.send(()).unwrap();
        server.await.unwrap();
        assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
    })
    .await
    .unwrap();
}

struct RejectFirst(TcpListener, bool);

impl Listener for RejectFirst {
    type Addr = SocketAddr;
    type Io = Socket;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (io, addr) = Listener::accept(&mut self.0).await;
        if !self.1 {
            io.set_tcp_nodelay(false).unwrap();
            self.1 = true;
        }
        (io, addr)
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

impl DispatchListener for RejectFirst {
    type Transfer = <TcpListener as DispatchListener>::Transfer;

    fn into_transfer(io: Self::Io) -> io::Result<Self::Transfer> {
        TcpListener::into_transfer(io)
    }

    fn from_transfer(transfer: Self::Transfer) -> io::Result<Self::Io> {
        let io = TcpListener::from_transfer(transfer)?;
        if !io.tcp_nodelay()? {
            return Err(io::Error::other("rejected connection"));
        }
        Ok(io)
    }
}

#[compio::test]
async fn socket_restore_error_does_not_stop_accepting() {
    timeout(TIMEOUT, async {
        let app = Router::new().route("/", get(|| async { "accepted" }));
        let server = dispatch(RejectFirst(tcp_listener().await, false), app).with_pool(pool());
        let addr = server.local_addr().unwrap();
        let mut server = server.into_future();
        drive(&mut server, async {
            let (mut rejected, _) = tcp_client(addr).await;
            assert_eq!(rejected.read(&mut [0]).await.unwrap(), 0);
            let (mut accepted, _) = tcp_client(addr).await;
            send(accepted.get_mut(), "/").await;
            assert_eq!(response(&mut accepted).await, "accepted");
        })
        .await;
    })
    .await
    .unwrap();
}

#[cfg(unix)]
#[compio::test]
async fn owned_pool_serves_unix_connections_and_shuts_down() {
    use compio::net::{UnixListener, UnixStream};

    timeout(TIMEOUT, async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.sock");
        let listener = UnixListener::bind(&path).await.unwrap();
        let app = Router::new().route("/", get(|| async { "unix" }));
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let mut server = dispatch(listener, app)
            .with_graceful_shutdown(async { shutdown_rx.await.unwrap() })
            .into_future();
        drive(&mut server, async {
            let client = UnixStream::connect(&path)
                .await
                .unwrap()
                .into_poll_fd()
                .unwrap();
            client.set_nonblocking(true).unwrap();
            let mut client = BufReader::new(client);
            send(client.get_mut(), "/").await;
            assert_eq!(response(&mut client).await, "unix");
        })
        .await;
        shutdown_tx.send(()).unwrap();
        server.await.unwrap();
    })
    .await
    .unwrap();
}
