//! The stream of a client, which can be looked at while a statement runs.

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Waker, ready};
use std::time::{Duration, Instant};

use bytes::{Buf, BytesMut};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::codec::write_parameter_status;

/// How much is read ahead. What a client sends after that hides that it hangs up.
const MAX_AHEAD: usize = 64 * 1024;
const FIRST_PAUSE: Duration = Duration::from_millis(100);
const LONGEST_PAUSE: Duration = Duration::from_secs(60);

pub(crate) struct ClientStream<S>(Arc<Mutex<Inner<S>>>);

struct Inner<S> {
    stream: S,
    /// Read by `look`, but not by the connection yet.
    ahead: BytesMut,
    /// What the client was not sent yet of the last probe.
    probe: BytesMut,
    next_probe: Option<Instant>,
    pause: Duration,
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> ClientStream<S> {
    pub fn new(stream: S) -> Self {
        Self(Arc::new(Mutex::new(Inner {
            stream,
            ahead: BytesMut::new(),
            probe: BytesMut::new(),
            next_probe: None,
            pause: FIRST_PAUSE,
        })))
    }

    /// For `Interrupt::watch_client`. May only be called between two messages to the client.
    pub fn watch(&self) -> impl Fn() -> Option<Duration> + Send + Sync + 'static {
        let inner: Weak<Mutex<Inner<S>>> = Arc::downgrade(&self.0);
        move || {
            let inner = inner.upgrade()?;
            // If it is taken, another thread of the same statement is looking.
            let Ok(mut inner) = inner.try_lock() else {
                return Some(LONGEST_PAUSE);
            };
            inner.look()
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Inner<S> {
    /// When to look again, or `None` if the client is gone.
    ///
    /// The end of what a client sends does not tell whether it still reads. Only sending something
    /// does: the system of a client that is gone refuses it, and then the next write fails.
    fn look(&mut self) -> Option<Duration> {
        let mut cx = Context::from_waker(Waker::noop());
        let mut chunk = [0; 4096];
        loop {
            if self.ahead.len() >= MAX_AHEAD {
                return Some(LONGEST_PAUSE);
            }
            let mut buf = ReadBuf::new(&mut chunk);
            match Pin::new(&mut self.stream).poll_read(&mut cx, &mut buf) {
                Poll::Pending => return Some(LONGEST_PAUSE),
                Poll::Ready(Ok(())) if buf.filled().is_empty() => break,
                Poll::Ready(Ok(())) => self.ahead.extend_from_slice(buf.filled()),
                // TLS without a goodbye.
                Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::UnexpectedEof => break,
                Poll::Ready(Err(_)) => return None,
            }
        }
        let now = Instant::now();
        if let Some(wait) = self
            .next_probe
            .and_then(|at| at.checked_duration_since(now))
        {
            return Some(wait);
        }
        if self.probe.is_empty() {
            // Clients expect this at any time, and it says nothing new.
            write_parameter_status(&mut self.probe, "server_encoding", "UTF8");
        }
        if let Poll::Ready(Err(_)) = self.poll_probe(&mut cx) {
            return None;
        }
        if let Poll::Ready(Err(_)) = Pin::new(&mut self.stream).poll_flush(&mut cx) {
            return None;
        }
        let pause = self.pause;
        self.next_probe = Some(now + pause);
        self.pause = (pause * 2).min(LONGEST_PAUSE);
        Some(pause)
    }

    /// Send the rest of the probe.
    fn poll_probe(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while !self.probe.is_empty() {
            match ready!(Pin::new(&mut self.stream).poll_write(cx, &self.probe))? {
                0 => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                n => self.probe.advance(n),
            }
        }
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for ClientStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let mut inner = self.0.lock().unwrap();
        if inner.ahead.is_empty() {
            return Pin::new(&mut inner.stream).poll_read(cx, buf);
        }
        let n = inner.ahead.len().min(buf.remaining());
        buf.put_slice(&inner.ahead[..n]);
        inner.ahead.advance(n);
        if inner.ahead.is_empty() {
            inner.ahead = BytesMut::new();
        }
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for ClientStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut inner = self.0.lock().unwrap();
        ready!(inner.poll_probe(cx))?;
        Pin::new(&mut inner.stream).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut inner = self.0.lock().unwrap();
        ready!(inner.poll_probe(cx))?;
        Pin::new(&mut inner.stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut inner = self.0.lock().unwrap();
        ready!(inner.poll_probe(cx))?;
        Pin::new(&mut inner.stream).poll_shutdown(cx)
    }
}
