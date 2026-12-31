//! Server-Sent Events (SSE) support for cyper-axum.
//!
//! [`axum::response::Sse::keep_alive`] relies on `tokio::time` and panics when
//! called outside a tokio runtime. This module provides [`Sse`] and
//! [`KeepAlive`] as drop-in replacements whose keep-alive timer is driven by
//! [`compio::time`].
//!
//! Parts of the API and documentation here are adapted from
//! `axum::response::sse`, MIT licensed, Copyright (c) 2019 axum Contributors.
//!
//! # Example
//!
//! ```
//! use std::{convert::Infallible, time::Duration};
//!
//! use axum::{Router, routing::get};
//! use cyper_axum::sse::{Event, KeepAlive, Sse};
//! use futures_util::stream::{self, Stream};
//!
//! async fn sse_handler() -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
//!     let stream = stream::once(async { Ok(Event::default().data("hi!")) });
//!
//!     Sse::new(stream).keep_alive(
//!         KeepAlive::new()
//!             .interval(Duration::from_secs(1))
//!             .text("keep-alive-text"),
//!     )
//! }
//!
//! let app: Router = Router::new().route("/sse", get(sse_handler));
//! ```

use std::{
    fmt,
    future::Future,
    pin::Pin,
    task::{Context, Poll, ready},
    time::Duration,
};

#[doc(no_inline)]
pub use axum::response::sse::Event;
use axum::{BoxError, response::IntoResponse};
use axum_core::response::Response;
use compio::time::Sleep;
use futures_util::{Stream, TryStream};
use pin_project_lite::pin_project;
use send_wrapper::SendWrapper;

/// An SSE response.
#[derive(Clone)]
#[must_use]
pub struct Sse<S> {
    stream: S,
}

impl<S> Sse<S> {
    /// Create a new [`Sse`] response that will respond with the given stream of
    /// [`Event`]s.
    pub fn new(stream: S) -> Self
    where
        S: TryStream<Ok = Event> + Send + 'static,
        S::Error: Into<BoxError>,
    {
        Sse { stream }
    }

    /// Configure the interval between keep-alive messages.
    ///
    /// Defaults to no keep-alive messages.
    pub fn keep_alive(self, keep_alive: KeepAlive) -> Sse<KeepAliveStream<S>> {
        Sse {
            stream: KeepAliveStream::new(keep_alive, self.stream),
        }
    }
}

impl<S> fmt::Debug for Sse<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sse")
            .field("stream", &format_args!("{}", std::any::type_name::<S>()))
            .finish()
    }
}

impl<S, E> IntoResponse for Sse<S>
where
    S: Stream<Item = Result<Event, E>> + Send + 'static,
    E: Into<BoxError>,
{
    fn into_response(self) -> Response {
        axum::response::Sse::new(self.stream).into_response()
    }
}

/// Configure the interval between keep-alive messages, the content
/// of each message, and the associated stream.
#[derive(Debug, Clone)]
#[must_use]
pub struct KeepAlive {
    event: Event,
    max_interval: Duration,
}

impl KeepAlive {
    /// Create a new `KeepAlive`.
    pub fn new() -> Self {
        Self {
            event: Event::DEFAULT_KEEP_ALIVE,
            max_interval: Duration::from_secs(15),
        }
    }

    /// Customize the interval between keep-alive messages.
    ///
    /// Default is 15 seconds.
    pub fn interval(mut self, time: Duration) -> Self {
        self.max_interval = time;
        self
    }

    /// Customize the text of the keep-alive message.
    ///
    /// Default is an empty comment.
    ///
    /// # Panics
    ///
    /// Panics if `text` contains any newline or carriage returns, as they are
    /// not allowed in SSE comments.
    pub fn text<I>(self, text: I) -> Self
    where
        I: AsRef<str>,
    {
        self.event(Event::default().comment(text))
    }

    /// Customize the event of the keep-alive message.
    ///
    /// Default is an empty comment.
    pub fn event(mut self, event: Event) -> Self {
        self.event = event;
        self
    }
}

impl Default for KeepAlive {
    fn default() -> Self {
        Self::new()
    }
}

pin_project! {
    /// A wrapper around a stream that produces keep-alive events.
    ///
    /// The timer is created lazily on the first poll, so the stream must be
    /// polled on a thread running a compio runtime.
    pub struct KeepAliveStream<S> {
        // compio timers are `!Send`; the SSE body is polled and dropped on the
        // runtime thread that serves the connection.
        alive_timer: Option<SendWrapper<Sleep>>,
        #[pin]
        inner: S,
        keep_alive: KeepAlive,
    }
}

impl<S> fmt::Debug for KeepAliveStream<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeepAliveStream")
            .field("keep_alive", &self.keep_alive)
            .finish_non_exhaustive()
    }
}

impl<S> KeepAliveStream<S> {
    fn new(keep_alive: KeepAlive, inner: S) -> Self {
        Self {
            alive_timer: None,
            inner,
            keep_alive,
        }
    }
}

fn new_timer(interval: Duration) -> SendWrapper<Sleep> {
    SendWrapper::new(compio::time::sleep(interval))
}

impl<S, E> Stream for KeepAliveStream<S>
where
    S: Stream<Item = Result<Event, E>>,
{
    type Item = Result<Event, E>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.project();
        let interval = this.keep_alive.max_interval;

        match this.inner.poll_next(cx) {
            Poll::Ready(Some(Ok(event))) => {
                *this.alive_timer = Some(new_timer(interval));
                Poll::Ready(Some(Ok(event)))
            }
            Poll::Ready(Some(Err(error))) => Poll::Ready(Some(Err(error))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => {
                let timer = this.alive_timer.get_or_insert_with(|| new_timer(interval));
                ready!(Pin::new(&mut **timer).poll(cx));

                *this.alive_timer = Some(new_timer(interval));
                Poll::Ready(Some(Ok(this.keep_alive.event.clone())))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{convert::Infallible, time::Instant};

    use futures_util::{StreamExt, stream};

    use super::*;

    #[compio::test]
    async fn keep_alive_on_compio() {
        let interval = Duration::from_millis(50);
        let inner = stream::pending::<Result<Event, Infallible>>();
        let mut stream = std::pin::pin!(KeepAliveStream::new(
            KeepAlive::new().interval(interval),
            inner,
        ));

        let start = Instant::now();
        for _ in 0..3 {
            assert!(stream.next().await.unwrap().is_ok());
        }
        assert!(start.elapsed() >= interval * 3);
    }

    #[compio::test]
    async fn events_reset_timer() {
        let interval = Duration::from_millis(200);
        let inner = stream::iter([Ok::<_, Infallible>(Event::default().data("a"))])
            .chain(stream::pending());
        let mut stream = std::pin::pin!(KeepAliveStream::new(
            KeepAlive::new().interval(interval),
            inner,
        ));

        assert!(stream.next().await.unwrap().is_ok());
        let start = Instant::now();
        assert!(stream.next().await.unwrap().is_ok());
        assert!(start.elapsed() >= interval);
    }
}
