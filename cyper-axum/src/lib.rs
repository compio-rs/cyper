//! Adaptor for axum based on cyper.
//!
//! [`serve`] is a replacement for `axum::serve`. With the `dispatcher` feature,
//! `dispatch` serves connections on a Compio dispatcher pool.
//!
//! Most of the API and documentation below is adapted from `axum::serve`, MIT
//! licensed, Copyright (c) 2019 axum Contributors.

#![warn(missing_docs)]

#[cfg(feature = "dispatcher")]
mod dispatch;

#[cfg(feature = "ws")]
pub mod ws;

use std::{
    convert::Infallible,
    fmt::Debug,
    future::{Future, IntoFuture, poll_fn},
    io,
    marker::PhantomData,
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use axum::{Router, handler::HandlerService, routing::MethodRouter};
use axum_core::{body::Body, extract::Request, response::Response};
use compio::{
    net::{SocketWithState, TcpListener, UnixListener},
    runtime::fd::PollFd,
};
use compio_log::*;
use cyper_core::{CompioExecutor, CompioTimer, HyperStream};
#[cfg(feature = "dispatcher")]
pub use dispatch::{Dispatch, DispatchListener, dispatch};
use futures_util::{AsyncRead, AsyncWrite, FutureExt, pin_mut};
use hyper::body::Incoming;
use hyper_util::{server::conn::auto::Builder, service::TowerToHyperService};
use send_wrapper::SendWrapper;
// hyper crate also uses tokio channels. Use them here for consistency with
// axum.
use tokio::sync::watch;
use tower::ServiceExt as _;
use tower_service::Service;

/// Types that can listen for connections.
pub trait Listener: 'static {
    /// The listener's IO type.
    type Io: AsyncRead + AsyncWrite + Unpin + 'static;

    /// The listener's address type.
    type Addr;

    /// Accept a new incoming connection to this listener.
    ///
    /// If the underlying accept call can return an error, this function must
    /// take care of logging and retrying.
    fn accept(&mut self) -> impl Future<Output = (Self::Io, Self::Addr)>;

    /// Returns the local address that this listener is bound to.
    fn local_addr(&self) -> io::Result<Self::Addr>;

    /// Converts an accepted connection into an IO type used by hyper.
    fn into_hyper_stream(io: Self::Io) -> HyperStream<Self::Io> {
        HyperStream::new_plain(io)
    }
}

impl Listener for TcpListener {
    type Addr = SocketAddr;
    type Io = PollFd<SocketWithState>;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match Self::accept(self).await.and_then(|(io, addr)| {
                io.into_poll_fd()
                    .and_then(|io| io.set_nonblocking(true).map(|_| io))
                    .map(|poll_fd| (poll_fd, addr))
            }) {
                Ok(tup) => {
                    let _ = tup.0.set_tcp_nodelay(true);
                    return tup;
                }
                Err(e) => handle_accept_error(e).await,
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Self::local_addr(self)
    }
}

impl Listener for UnixListener {
    type Addr = socket2::SockAddr;
    type Io = PollFd<SocketWithState>;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match Self::accept(self).await.and_then(|(io, addr)| {
                io.into_poll_fd()
                    .and_then(|io| io.set_nonblocking(true).map(|_| io))
                    .map(|poll_fd| (poll_fd, addr))
            }) {
                Ok(tup) => return tup,
                Err(e) => handle_accept_error(e).await,
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Self::local_addr(self)
    }
}

/// Extensions to [`Listener`].
pub trait ListenerExt: Listener + Sized {
    /// Run a mutable closure on every accepted `Io`.
    ///
    /// # Example
    ///
    /// ```
    /// use axum::{Router, routing::get};
    /// use cyper_axum::ListenerExt;
    ///
    /// # async {
    /// let router = Router::new().route("/", get(|| async { "Hello, World!" }));
    ///
    /// let listener = compio::net::TcpListener::bind("0.0.0.0:3000")
    ///     .await
    ///     .unwrap()
    ///     .tap_io(|io| {
    ///         let _ = io.set_tcp_nodelay(false);
    ///     });
    /// cyper_axum::serve(listener, router).await.unwrap();
    /// # };
    /// ```
    fn tap_io<F>(self, tap_fn: F) -> TapIo<Self, F>
    where
        F: FnMut(&mut Self::Io) + 'static,
    {
        TapIo {
            listener: self,
            tap_fn,
        }
    }
}

impl<L: Listener> ListenerExt for L {}

/// Return type of [`ListenerExt::tap_io`].
///
/// See that method for details.
pub struct TapIo<L, F> {
    listener: L,
    tap_fn: F,
}

impl<L, F> Debug for TapIo<L, F>
where
    L: Listener + Debug,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TapIo")
            .field("listener", &self.listener)
            .finish_non_exhaustive()
    }
}

impl<L, F> Listener for TapIo<L, F>
where
    L: Listener,
    F: FnMut(&mut L::Io) + 'static,
{
    type Addr = L::Addr;
    type Io = L::Io;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (mut io, addr) = self.listener.accept().await;
        (self.tap_fn)(&mut io);
        (io, addr)
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.listener.local_addr()
    }

    fn into_hyper_stream(io: Self::Io) -> HyperStream<Self::Io> {
        L::into_hyper_stream(io)
    }
}

async fn handle_accept_error(e: io::Error) {
    if is_connection_error(&e) {
        return;
    }

    error!("accept error: {e}");

    compio::time::sleep(Duration::from_secs(1)).await;
}

fn is_connection_error(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

/// Serve the service with the supplied listener.
///
/// This method of running a service is intentionally simple and doesn't support
/// any configuration. Use hyper or hyper-util if you need configuration.
///
/// `TCP_NODELAY` is set on connections accepted from a [`TcpListener`]. Use
/// [`ListenerExt::tap_io`] to change that.
///
/// It supports both HTTP/1 as well as HTTP/2.
///
/// # Examples
///
/// Serving a [`Router`]:
///
/// ```
/// use axum::{Router, routing::get};
///
/// # async {
/// let router = Router::new().route("/", get(|| async { "Hello, World!" }));
///
/// let listener = compio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
/// cyper_axum::serve(listener, router).await.unwrap();
/// # };
/// ```
///
/// Serving a [`MethodRouter`]:
///
/// ```
/// use axum::routing::get;
///
/// # async {
/// let router = get(|| async { "Hello, World!" });
///
/// let listener = compio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
/// cyper_axum::serve(listener, router).await.unwrap();
/// # };
/// ```
///
/// Serving a [`Handler`]:
///
/// ```
/// use axum::handler::HandlerWithoutStateExt;
///
/// # async {
/// async fn handler() -> &'static str {
///     "Hello, World!"
/// }
///
/// let listener = compio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
/// cyper_axum::serve(listener, handler.into_make_service())
///     .await
///     .unwrap();
/// # };
/// ```
///
/// [`Router`]: axum::Router
/// [`MethodRouter`]: axum::routing::MethodRouter
/// [`Handler`]: axum::handler::Handler
pub fn serve<L, M, S>(listener: L, make_service: M) -> Serve<L, M, S>
where
    L: Listener,
    M: for<'a> Service<IncomingStream<'a, L>, Error = Infallible, Response = S>,
    S: Service<Request, Response = Response, Error = Infallible> + Clone + 'static,
{
    Serve {
        listener,
        make_service,
        _marker: PhantomData,
    }
}

/// Future returned by [`serve`].
#[must_use = "futures must be awaited or polled"]
pub struct Serve<L, M, S> {
    listener: L,
    make_service: M,
    _marker: PhantomData<S>,
}

impl<L, M, S> Serve<L, M, S> {
    /// Prepares a server to handle graceful shutdown when the provided future
    /// completes.
    ///
    /// # Example
    ///
    /// ```
    /// use axum::{Router, routing::get};
    ///
    /// # async {
    /// let router = Router::new().route("/", get(|| async { "Hello, World!" }));
    ///
    /// let listener = compio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    /// cyper_axum::serve(listener, router)
    ///     .with_graceful_shutdown(shutdown_signal())
    ///     .await
    ///     .unwrap();
    /// # };
    ///
    /// async fn shutdown_signal() {
    ///     // ...
    /// }
    /// ```
    pub fn with_graceful_shutdown<F>(self, signal: F) -> WithGracefulShutdown<L, M, S, F>
    where
        F: Future<Output = ()> + 'static,
    {
        WithGracefulShutdown {
            listener: self.listener,
            make_service: self.make_service,
            signal,
            _marker: PhantomData,
        }
    }
}

impl<L, M, S> Serve<L, M, S>
where
    L: Listener,
{
    /// Returns the local address this server is bound to.
    pub fn local_addr(&self) -> io::Result<L::Addr> {
        self.listener.local_addr()
    }
}

impl<L, M, S> Debug for Serve<L, M, S>
where
    L: Debug + 'static,
    M: Debug,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            listener,
            make_service,
            _marker: _,
        } = self;

        f.debug_struct("Serve")
            .field("listener", listener)
            .field("make_service", make_service)
            .finish()
    }
}

impl<L, M, S> IntoFuture for Serve<L, M, S>
where
    L: Listener,
    L::Addr: Debug,
    M: for<'a> Service<IncomingStream<'a, L>, Error = Infallible, Response = S> + 'static,
    S: Service<Request, Response = Response, Error = Infallible> + Clone + 'static,
{
    type IntoFuture = ServeFuture;
    type Output = io::Result<()>;

    fn into_future(self) -> Self::IntoFuture {
        ServeFuture(Box::pin(SendWrapper::new(async move {
            let Self {
                mut listener,
                mut make_service,
                _marker: _,
            } = self;

            let (_close_tx, close_rx) = watch::channel(());

            loop {
                let (io, remote_addr) = listener.accept().await;
                handle_connection(
                    &mut make_service,
                    std::future::pending(),
                    &close_rx,
                    io,
                    remote_addr,
                )
                .await;
            }
        })))
    }
}

/// Serve future with graceful shutdown enabled.
#[must_use = "futures must be awaited or polled"]
pub struct WithGracefulShutdown<L, M, S, F> {
    listener: L,
    make_service: M,
    signal: F,
    _marker: PhantomData<S>,
}

impl<L: Listener, M, S, F> WithGracefulShutdown<L, M, S, F> {
    /// Returns the local address this server is bound to.
    pub fn local_addr(&self) -> io::Result<L::Addr> {
        self.listener.local_addr()
    }
}

impl<L, M, S, F> Debug for WithGracefulShutdown<L, M, S, F>
where
    L: Debug + 'static,
    M: Debug,
    S: Debug,
    F: Debug,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            listener,
            make_service,
            signal,
            _marker: _,
        } = self;

        f.debug_struct("WithGracefulShutdown")
            .field("listener", listener)
            .field("make_service", make_service)
            .field("signal", signal)
            .finish()
    }
}

impl<L, M, S, F> IntoFuture for WithGracefulShutdown<L, M, S, F>
where
    L: Listener,
    L::Addr: Debug,
    M: for<'a> Service<IncomingStream<'a, L>, Error = Infallible, Response = S> + 'static,
    S: Service<Request, Response = Response, Error = Infallible> + Clone + 'static,
    F: Future<Output = ()> + 'static,
{
    type IntoFuture = ServeFuture;
    type Output = io::Result<()>;

    fn into_future(self) -> Self::IntoFuture {
        let Self {
            mut listener,
            mut make_service,
            signal,
            _marker: _,
        } = self;

        let (signal_tx, signal_rx) = watch::channel(());
        compio::runtime::spawn(async move {
            signal.await;
            trace!("received graceful shutdown signal. Telling tasks to shutdown");
            drop(signal_rx);
        })
        .detach();

        let (close_tx, close_rx) = watch::channel(());

        ServeFuture(Box::pin(SendWrapper::new(async move {
            loop {
                let (io, remote_addr) = futures_util::select! {
                    conn = listener.accept().fuse() => {
                        conn
                    }
                    _ = signal_tx.closed().fuse() => {
                        trace!("signal received, not accepting new connections");
                        break;
                    }
                };

                let signal_tx = signal_tx.clone();
                handle_connection(
                    &mut make_service,
                    async move { signal_tx.closed().await },
                    &close_rx,
                    io,
                    remote_addr,
                )
                .await;
            }

            drop(close_rx);
            drop(listener);

            trace!(
                "waiting for {} task(s) to finish",
                close_tx.receiver_count()
            );
            close_tx.closed().await;

            Ok(())
        })))
    }
}

async fn handle_connection<L, M, S>(
    make_service: &mut M,
    shutdown: impl Future<Output = ()> + 'static,
    close_rx: &watch::Receiver<()>,
    io: L::Io,
    remote_addr: L::Addr,
) where
    L: Listener,
    L::Addr: Debug,
    M: for<'a> Service<IncomingStream<'a, L>, Error = Infallible, Response = S> + 'static,
    S: Service<Request, Response = Response, Error = Infallible> + Clone + 'static,
{
    let io = L::into_hyper_stream(io);
    let service = make_connection_service(
        make_service,
        IncomingStream::<L> {
            io: &io,
            remote_addr,
        },
    )
    .await;
    let close_rx = close_rx.clone();

    compio::runtime::spawn(async move {
        serve_connection(io, service, shutdown).await;
        drop(close_rx);
    })
    .detach();
}

async fn make_connection_service<L, M, S>(
    make_service: &mut M,
    incoming: IncomingStream<'_, L>,
) -> S
where
    L: Listener,
    L::Addr: Debug,
    M: for<'a> Service<IncomingStream<'a, L>, Error = Infallible, Response = S>,
{
    trace!("connection {:?} accepted", incoming.remote_addr());

    poll_fn(|cx| make_service.poll_ready(cx))
        .await
        .unwrap_or_else(|err| match err {});

    make_service
        .call(incoming)
        .await
        .unwrap_or_else(|err| match err {})
}

async fn serve_connection<I, S>(io: HyperStream<I>, service: S, shutdown: impl Future<Output = ()>)
where
    I: AsyncRead + AsyncWrite + Unpin + 'static,
    S: Service<Request, Response = Response, Error = Infallible> + Clone + 'static,
{
    let tower_service = service.map_request(|req: Request<Incoming>| req.map(Body::new));
    let hyper_service = TowerToHyperService::new(tower_service);
    let mut builder = Builder::new(CompioExecutor);

    // Enable Hyper's default HTTP/1 request header timeout.
    builder.http1().timer(CompioTimer);

    // CONNECT protocol is needed for HTTP/2 WebSockets.
    #[cfg(feature = "http2")]
    builder.http2().enable_connect_protocol();

    let conn = builder.serve_connection_with_upgrades(io, ServiceSendWrapper::new(hyper_service));
    pin_mut!(conn);

    let signal_closed = shutdown.fuse();
    pin_mut!(signal_closed);

    loop {
        futures_util::select! {
            result = conn.as_mut().fuse() => {
                if let Err(_err) = result {
                    trace!("failed to serve connection: {_err:#}");
                }
                break;
            }
            _ = &mut signal_closed => {
                trace!("signal received in task, starting graceful shutdown");
                conn.as_mut().graceful_shutdown();
            }
        }
    }
}

#[doc(hidden)]
pub struct ServeFuture(futures_util::future::BoxFuture<'static, io::Result<()>>);

impl Future for ServeFuture {
    type Output = io::Result<()>;

    #[inline]
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.0.as_mut().poll(cx)
    }
}

impl std::fmt::Debug for ServeFuture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServeFuture").finish_non_exhaustive()
    }
}

/// An incoming stream.
///
/// Used with [`serve`].
#[derive(Debug)]
pub struct IncomingStream<'a, L: Listener> {
    io: &'a HyperStream<L::Io>,
    remote_addr: L::Addr,
}

impl<'a, L: Listener> IncomingStream<'a, L> {
    /// Get a reference to the underlying [`HyperStream`].
    pub fn io(&self) -> &'a HyperStream<L::Io> {
        self.io
    }

    /// Returns the remote address that this stream is bound to.
    pub fn remote_addr(&self) -> &L::Addr {
        &self.remote_addr
    }
}

impl<L, H, T, S> Service<IncomingStream<'_, L>> for HandlerService<H, T, S>
where
    L: Listener,
    H: Clone,
    S: Clone,
{
    type Error = Infallible;
    type Future = std::future::Ready<Result<Self::Response, Self::Error>>;
    type Response = Self;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _req: IncomingStream<'_, L>) -> Self::Future {
        std::future::ready(Ok(self.clone()))
    }
}

impl<L> Service<IncomingStream<'_, L>> for MethodRouter<()>
where
    L: Listener,
{
    type Error = Infallible;
    type Future = std::future::Ready<Result<Self::Response, Self::Error>>;
    type Response = Self;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _req: IncomingStream<'_, L>) -> Self::Future {
        std::future::ready(Ok(self.clone().with_state(())))
    }
}

impl<L> Service<IncomingStream<'_, L>> for Router<()>
where
    L: Listener,
{
    type Error = Infallible;
    type Future = std::future::Ready<Result<Self::Response, Self::Error>>;
    type Response = Self;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _req: IncomingStream<'_, L>) -> Self::Future {
        // call `Router::with_state` such that everything is turned into `Route`
        // eagerly rather than doing that per request
        std::future::ready(Ok(self.clone().with_state(())))
    }
}

struct ServiceSendWrapper<T>(SendWrapper<T>);

impl<T> ServiceSendWrapper<T> {
    pub fn new(v: T) -> Self {
        Self(SendWrapper::new(v))
    }
}

impl<R, T: hyper::service::Service<R>> hyper::service::Service<R> for ServiceSendWrapper<T> {
    type Error = T::Error;
    type Future = SendWrapper<T::Future>;
    type Response = T::Response;

    fn call(&self, req: R) -> Self::Future {
        SendWrapper::new(self.0.call(req))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{IoSlice, Read as _},
        net::Ipv4Addr,
        time::Duration,
    };

    use futures_util::AsyncWriteExt as _;

    use super::*;

    #[compio::test]
    async fn compat_tcp_vectored_write_and_half_close() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0u16))
            .await
            .unwrap();
        let mut client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let poll_fd = server.into_poll_fd().unwrap();
        poll_fd.set_nonblocking(true).unwrap();
        let mut stream = HyperStream::new_plain(poll_fd);

        assert!(hyper::rt::Write::is_write_vectored(&stream));
        let bufs = [IoSlice::new(b"hello "), IoSlice::new(b"world")];
        let written = stream.write_vectored(&bufs).await.unwrap();
        assert!(written > 0);
        stream.write_all(&b"hello world"[written..]).await.unwrap();
        stream.close().await.unwrap();

        let mut received = Vec::new();
        client.read_to_end(&mut received).unwrap();
        assert_eq!(received, b"hello world");
    }

    #[compio::test]
    async fn tcp_listener_sets_nodelay() {
        let mut listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0u16))
            .await
            .unwrap();
        let addr = Listener::local_addr(&listener).unwrap();
        let _client = std::net::TcpStream::connect(addr).unwrap();
        let (io, _) = Listener::accept(&mut listener).await;
        assert!(io.tcp_nodelay().unwrap());
    }

    #[compio::test]
    async fn tap_io_can_unset_nodelay() {
        let mut listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0u16))
            .await
            .unwrap()
            .tap_io(|io| io.set_tcp_nodelay(false).unwrap());
        let addr = listener.local_addr().unwrap();
        let _client = std::net::TcpStream::connect(addr).unwrap();
        let (io, _) = listener.accept().await;
        assert!(!io.tcp_nodelay().unwrap());
    }
}
