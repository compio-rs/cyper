use std::{
    collections::HashMap,
    convert::Infallible,
    fmt::{self, Debug},
    future::{Future, IntoFuture, Pending, pending},
    io,
    marker::PhantomData,
    sync::{Arc, Mutex},
};

use axum_core::{extract::Request, response::Response};
use compio::{
    buf::IntoInner,
    dispatcher::Dispatcher,
    driver::SharedFd,
    net::{SocketWithState, TcpListener, UnixListener},
    runtime::fd::PollFd,
};
use compio_log::*;
use futures_util::{FutureExt, pin_mut, select_biased};
use send_wrapper::SendWrapper;
use tokio::sync::watch;
use tower_service::Service;

use super::{
    IncomingStream, Listener, ServeFuture, TapIo, make_connection_service, serve_connection,
};

/// A listener whose accepted connections can be handed to a dispatcher worker.
///
/// The listener stays on the accepting runtime. Only the transfer value and the
/// peer address cross threads. The worker reconstructs the IO before calling
/// [`Listener::into_hyper_stream`].
pub trait DispatchListener: Listener {
    /// The owned value sent to the worker in place of the accepted IO.
    type Transfer: Send + 'static;

    /// Converts accepted IO into a value that can move to another thread.
    fn into_transfer(io: Self::Io) -> io::Result<Self::Transfer>;

    /// Reconstructs the accepted IO on the worker runtime.
    fn from_transfer(transfer: Self::Transfer) -> io::Result<Self::Io>;
}

impl DispatchListener for TcpListener {
    type Transfer = SharedFd<SocketWithState>;

    fn into_transfer(io: Self::Io) -> io::Result<Self::Transfer> {
        Ok(io.into_inner())
    }

    fn from_transfer(transfer: Self::Transfer) -> io::Result<Self::Io> {
        PollFd::from_shared_fd(transfer)
    }
}

impl DispatchListener for UnixListener {
    type Transfer = SharedFd<SocketWithState>;

    fn into_transfer(io: Self::Io) -> io::Result<Self::Transfer> {
        Ok(io.into_inner())
    }

    fn from_transfer(transfer: Self::Transfer) -> io::Result<Self::Io> {
        PollFd::from_shared_fd(transfer)
    }
}

impl<L, F> DispatchListener for TapIo<L, F>
where
    L: DispatchListener,
    F: FnMut(&mut L::Io) + 'static,
{
    type Transfer = L::Transfer;

    fn into_transfer(io: Self::Io) -> io::Result<Self::Transfer> {
        L::into_transfer(io)
    }

    fn from_transfer(transfer: Self::Transfer) -> io::Result<Self::Io> {
        L::from_transfer(transfer)
    }
}

/// Accept connections on the current runtime and serve them on a dispatcher.
///
/// The entire connection stays on one worker. The worker calls a clone of
/// `make_service` for that connection, so state shared between connections
/// must be shared by its clones. The connection service and its futures need
/// not be `Send`.
///
/// Supports the same HTTP protocols as [`crate::serve`]. TCP and Unix listeners
/// work directly or with [`crate::ListenerExt::tap_io`], which runs on the
/// accepting runtime.
///
/// Unless [`Dispatch::with_pool`] is used, awaiting the server starts a pool
/// with the default Compio dispatcher settings. Pool creation or submission
/// errors end the server. A socket handoff error closes only that connection.
///
/// Dropping the server future stops accepting and notifies its dispatched
/// connections without waiting for them. Use
/// [`Dispatch::with_graceful_shutdown`] to wait for the connections to finish.
///
/// # Example
///
/// ```
/// use axum::{Router, routing::get};
///
/// # async {
/// let router = Router::new().route("/", get(|| async { "Hello, World!" }));
/// let listener = compio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
/// cyper_axum::dispatch(listener, router).await.unwrap();
/// # };
/// ```
pub fn dispatch<L, M, S>(listener: L, make_service: M) -> Dispatch<L, M, S>
where
    L: DispatchListener,
    L::Addr: Debug + Send + 'static,
    M: for<'a> Service<IncomingStream<'a, L>, Error = Infallible, Response = S>
        + Clone
        + Send
        + 'static,
    S: Service<Request, Response = Response, Error = Infallible> + Clone + 'static,
{
    Dispatch {
        listener,
        make_service,
        pool: None,
        signal: pending(),
        marker: PhantomData,
    }
}

/// Server builder returned by [`dispatch()`].
#[must_use = "the server must be awaited to serve connections"]
pub struct Dispatch<L, M, S, F = Pending<()>> {
    listener: L,
    make_service: M,
    pool: Option<Arc<Dispatcher>>,
    signal: F,
    marker: PhantomData<S>,
}

impl<L, M, S, F> Dispatch<L, M, S, F> {
    /// Uses a caller-supplied pool instead of creating a default pool.
    ///
    /// The server does not join a supplied pool. Retain an [`Arc`] to keep the
    /// pool alive after the server stops.
    pub fn with_pool(mut self, pool: impl Into<Arc<Dispatcher>>) -> Self {
        self.pool = Some(pool.into());
        self
    }

    /// Stops accepting when `signal` completes and waits for this server's
    /// active HTTP connections to shut down gracefully.
    ///
    /// Queued connections and connections still waiting for their make-service
    /// are closed. Unrelated jobs on a supplied pool are unaffected.
    pub fn with_graceful_shutdown<G>(self, signal: G) -> Dispatch<L, M, S, G>
    where
        G: Future<Output = ()> + 'static,
    {
        Dispatch {
            listener: self.listener,
            make_service: self.make_service,
            pool: self.pool,
            signal,
            marker: PhantomData,
        }
    }
}

impl<L: Listener, M, S, F> Dispatch<L, M, S, F> {
    /// Returns the local address this server is bound to.
    pub fn local_addr(&self) -> io::Result<L::Addr> {
        self.listener.local_addr()
    }
}

impl<L: Debug, M: Debug, S, F> Debug for Dispatch<L, M, S, F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Dispatch")
            .field("listener", &self.listener)
            .field("make_service", &self.make_service)
            .finish_non_exhaustive()
    }
}

impl<L, M, S, F> IntoFuture for Dispatch<L, M, S, F>
where
    L: DispatchListener,
    L::Addr: Debug + Send + 'static,
    M: for<'a> Service<IncomingStream<'a, L>, Error = Infallible, Response = S>
        + Clone
        + Send
        + 'static,
    S: Service<Request, Response = Response, Error = Infallible> + Clone + 'static,
    F: Future<Output = ()> + 'static,
{
    type IntoFuture = ServeFuture;
    type Output = io::Result<()>;

    fn into_future(self) -> Self::IntoFuture {
        ServeFuture(Box::pin(SendWrapper::new(async move {
            let Self {
                listener,
                make_service,
                pool,
                signal,
                ..
            } = self;

            match pool {
                Some(pool) => accept(listener, make_service, signal, &pool).await,
                None => {
                    let pool = Dispatcher::new()?;
                    accept(listener, make_service, signal, &pool).await?;
                    pool.join().await
                }
            }
        })))
    }
}

async fn accept<L, M, S>(
    mut listener: L,
    make_service: M,
    signal: impl Future<Output = ()>,
    pool: &Dispatcher,
) -> io::Result<()>
where
    L: DispatchListener,
    L::Addr: Debug + Send + 'static,
    M: for<'a> Service<IncomingStream<'a, L>, Error = Infallible, Response = S>
        + Clone
        + Send
        + 'static,
    S: Service<Request, Response = Response, Error = Infallible> + Clone + 'static,
{
    let signal = signal.fuse();
    pin_mut!(signal);

    let (shutdown_tx, shutdown_rx) = watch::channel(());
    let (close_tx, close_rx) = watch::channel(());
    let mut handoffs = Handoffs::new(close_rx);
    let result = loop {
        let (io, remote_addr) = select_biased! {
            _ = &mut signal => break Ok(()),
            conn = listener.accept().fuse() => conn,
        };
        let transfer = match L::into_transfer(io) {
            Ok(transfer) => transfer,
            Err(_err) => {
                error!("failed to hand off connection {remote_addr:?}: {_err}");
                continue;
            }
        };

        let shutdown = shutdown_rx.clone();
        let claim = handoffs.enqueue((transfer, remote_addr, make_service.clone()));
        if pool
            .dispatch(async move || {
                if let Some(((transfer, remote_addr, make_service), close)) = claim() {
                    run_connection::<L, _, _>(transfer, remote_addr, make_service, shutdown).await;
                    drop(close);
                }
            })
            .is_err()
        {
            break Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "dispatcher has no workers",
            ));
        }
    };

    drop(listener);
    drop(shutdown_tx);
    drop(handoffs);
    close_tx.closed().await;
    result
}

// Retain queued sockets until a worker claims them. A shared pool can leave
// jobs queued behind unrelated work, even after the server stops accepting.
struct Handoffs<T> {
    pending: Arc<Mutex<Option<PendingJobs<T>>>>,
    next: u64,
}

struct PendingJobs<T> {
    sockets: HashMap<u64, T>,
    close: watch::Receiver<()>,
}

impl<T: Send + 'static> Handoffs<T> {
    fn new(close: watch::Receiver<()>) -> Self {
        Self {
            pending: Arc::new(Mutex::new(Some(PendingJobs {
                sockets: HashMap::new(),
                close,
            }))),
            next: 0,
        }
    }

    fn enqueue(
        &mut self,
        socket: T,
    ) -> impl FnOnce() -> Option<(T, watch::Receiver<()>)> + Send + 'static {
        let key = self.next;
        self.next += 1;
        self.pending
            .lock()
            .unwrap()
            .as_mut()
            .expect("server is accepting connections")
            .sockets
            .insert(key, socket);

        let pending = self.pending.clone();
        move || {
            let mut pending = pending.lock().unwrap();
            let jobs = pending.as_mut()?;
            let socket = jobs.sockets.remove(&key).expect("job has not been claimed");
            // Register the running job before shutdown can take the queue.
            Some((socket, jobs.close.clone()))
        }
    }
}

impl<T> Drop for Handoffs<T> {
    fn drop(&mut self) {
        let jobs = self.pending.lock().unwrap().take();
        drop(jobs);
    }
}

async fn run_connection<L, M, S>(
    transfer: L::Transfer,
    remote_addr: L::Addr,
    mut make_service: M,
    mut shutdown: watch::Receiver<()>,
) where
    L: DispatchListener,
    L::Addr: Debug,
    M: for<'a> Service<IncomingStream<'a, L>, Error = Infallible, Response = S>,
    S: Service<Request, Response = Response, Error = Infallible> + Clone + 'static,
{
    if shutdown.has_changed().is_err() {
        return;
    }
    let io = match L::from_transfer(transfer) {
        Ok(io) => L::into_hyper_stream(io),
        Err(_err) => {
            error!("failed to restore connection {remote_addr:?}: {_err}");
            return;
        }
    };
    let shutdown = async move {
        let _ = shutdown.changed().await;
    }
    .fuse();
    pin_mut!(shutdown);
    let service = select_biased! {
        _ = &mut shutdown => return,
        service = make_connection_service(&mut make_service, IncomingStream::<L> {
            io: &io,
            remote_addr,
        }).fuse() => service,
    };
    serve_connection(io, service, shutdown).await;
}
