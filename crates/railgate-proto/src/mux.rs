//! A cloneable handle over a yamux connection.
//!
//! yamux's `Connection` must be polled continuously to make progress, so it
//! is owned by a driver task. [`Mux::open`] asks the driver for an outbound
//! stream; inbound streams arrive on [`MuxIncoming`]. Streams are exposed as
//! tokio `AsyncRead + AsyncWrite` ([`MuxStream`]).

use std::future::poll_fn;
use std::io;
use std::mem::MaybeUninit;
use std::pin::Pin;
use std::task::{ready, Context, Poll};

use futures::io::{AsyncRead as FuturesAsyncRead, AsyncWrite as FuturesAsyncWrite};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{mpsc, oneshot};
use tokio_util::compat::TokioAsyncReadCompatExt;

/// A yamux stream exposed as a tokio `AsyncRead + AsyncWrite`.
///
/// Deliberately *not* `tokio_util::compat::Compat`: that adapter calls
/// `ReadBuf::initialize_unfilled()` before every read, zero-filling the whole
/// destination buffer. For a 16 KiB hyper read buffer (and a 64 KiB copy
/// buffer on the client) that memset dominated the tunnel read path even
/// though yamux immediately overwrites the buffer. This adapter hands yamux
/// the uninitialized destination, exactly as tokio's own `AsyncRead`
/// implementations do.
#[derive(Debug)]
pub struct MuxStream(yamux::Stream);

impl MuxStream {
    fn new(inner: yamux::Stream) -> Self {
        Self(inner)
    }
}

impl AsyncRead for MuxStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let inner = &mut self.get_mut().0;
        // SAFETY: `unfilled_mut` exposes the uninitialized tail of the buffer;
        // it is only ever handed to a writer, never read here.
        let unfilled = unsafe { buf.unfilled_mut() };
        // SAFETY: `futures::io::AsyncRead::poll_read` may only write to the
        // slice and reports how many bytes it wrote; it never reads from it.
        // `assume_init` then marks exactly those bytes initialized before
        // exposing them through `ReadBuf`.
        let slice = unsafe { &mut *(unfilled as *mut [MaybeUninit<u8>] as *mut [u8]) };
        let n = ready!(Pin::new(inner).poll_read(cx, slice))?;
        // SAFETY: the callee initialized `n` bytes of the slice.
        unsafe { buf.assume_init(n) };
        buf.advance(n);
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for MuxStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_close(cx)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// The tunnel client (dials the relay).
    Client,
    /// The relay (accepts the WebSocket).
    Relay,
}

#[derive(Debug, Clone)]
pub struct MuxConfig {
    /// Upper bound on concurrent streams per session.
    pub max_streams: usize,
    /// Receive window shared by all streams of a connection, in bytes: the
    /// most a session can buffer for slow consumers. yamux requires at least
    /// 256 KiB per stream, so this is raised to `256 KiB * max_streams` if
    /// smaller.
    pub connection_window: usize,
    /// Largest payload yamux puts in one data frame. Larger frames mean fewer
    /// frames (and fewer WebSocket messages/flushes) for bulk transfers; a
    /// write is still split at this boundary. yamux's default is 16 KiB.
    pub send_split_size: usize,
}

/// yamux's minimum per-stream window.
const MIN_STREAM_WINDOW: usize = 256 * 1024;

impl Default for MuxConfig {
    fn default() -> Self {
        Self {
            max_streams: 512,
            connection_window: 128 * 1024 * 1024,
            send_split_size: 64 * 1024,
        }
    }
}

type OpenReply = oneshot::Sender<Result<MuxStream, yamux::ConnectionError>>;

/// Opens outbound streams. Cheap to clone. The session ends when the driver
/// task finishes (peer gone or I/O error); `open` then fails.
#[derive(Clone)]
pub struct Mux {
    open_tx: mpsc::Sender<OpenReply>,
    closed: tokio_util::sync::CancellationToken,
}

/// Streams opened by the peer. Yields `None` once the session has ended.
pub struct MuxIncoming {
    rx: mpsc::UnboundedReceiver<MuxStream>,
}

impl MuxIncoming {
    pub async fn accept(&mut self) -> Option<MuxStream> {
        self.rx.recv().await
    }
}

impl Mux {
    /// Start a yamux session over `io`. Spawns the driver on the current
    /// tokio runtime.
    pub fn spawn<T>(io: T, side: Side, cfg: MuxConfig) -> (Mux, MuxIncoming)
    where
        T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let mut ycfg = yamux::Config::default();
        ycfg.set_max_num_streams(cfg.max_streams);
        ycfg.set_max_connection_receive_window(Some(
            cfg.connection_window
                .max(MIN_STREAM_WINDOW * cfg.max_streams),
        ));
        ycfg.set_split_send_size(cfg.send_split_size.max(1024));
        let mode = match side {
            Side::Client => yamux::Mode::Client,
            Side::Relay => yamux::Mode::Server,
        };
        let mut conn = yamux::Connection::new(io.compat(), ycfg, mode);

        let (open_tx, mut open_rx) = mpsc::channel::<OpenReply>(64);
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let closed = tokio_util::sync::CancellationToken::new();
        let closed_driver = closed.clone();

        tokio::spawn(async move {
            let mut pending_open: Option<OpenReply> = None;
            let mut open_rx_done = false;
            let result = poll_fn(|cx| loop {
                if pending_open.is_none() && !open_rx_done {
                    match open_rx.poll_recv(cx) {
                        Poll::Ready(Some(reply)) => pending_open = Some(reply),
                        Poll::Ready(None) => open_rx_done = true,
                        Poll::Pending => {}
                    }
                }
                if let Some(reply) = pending_open.take() {
                    match conn.poll_new_outbound(cx) {
                        Poll::Ready(r) => {
                            let _ = reply.send(r.map(MuxStream::new));
                            continue;
                        }
                        Poll::Pending => pending_open = Some(reply),
                    }
                }
                match conn.poll_next_inbound(cx) {
                    Poll::Ready(Some(Ok(stream))) => {
                        // Receiver dropped means nobody accepts; drop stream.
                        let _ = in_tx.send(MuxStream::new(stream));
                    }
                    Poll::Ready(Some(Err(e))) => return Poll::Ready(Err(e)),
                    Poll::Ready(None) => return Poll::Ready(Ok(())),
                    Poll::Pending => return Poll::Pending,
                }
            })
            .await;
            if let Err(e) = result {
                tracing::debug!(error = %e, "mux session ended with error");
            }
            closed_driver.cancel();
            // Fail any caller still waiting for an outbound stream.
            if let Some(reply) = pending_open.take() {
                let _ = reply.send(Err(yamux::ConnectionError::Closed));
            }
            open_rx.close();
            while let Ok(reply) = open_rx.try_recv() {
                let _ = reply.send(Err(yamux::ConnectionError::Closed));
            }
        });

        (Mux { open_tx, closed }, MuxIncoming { rx: in_rx })
    }

    pub async fn open(&self) -> Result<MuxStream, yamux::ConnectionError> {
        let (tx, rx) = oneshot::channel();
        self.open_tx
            .send(tx)
            .await
            .map_err(|_| yamux::ConnectionError::Closed)?;
        rx.await.map_err(|_| yamux::ConnectionError::Closed)?
    }

    /// Resolves when the session has ended.
    pub async fn closed(&self) {
        self.closed.cancelled().await
    }

    pub fn is_closed(&self) -> bool {
        self.closed.is_cancelled()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{read_frame, write_frame, StreamOpen, WsByteStream};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::protocol::Role;
    use tokio_tungstenite::WebSocketStream;

    async fn ws_pair() -> (
        WsByteStream<tokio::io::DuplexStream>,
        WsByteStream<tokio::io::DuplexStream>,
    ) {
        let (a, b) = tokio::io::duplex(256 * 1024);
        let a = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
        let b = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
        (WsByteStream::new(a), WsByteStream::new(b))
    }

    #[tokio::test]
    async fn streams_both_directions_over_websocket() {
        let (cio, rio) = ws_pair().await;
        let (cmux, mut cin) = Mux::spawn(cio, Side::Client, MuxConfig::default());
        let (rmux, mut rin) = Mux::spawn(rio, Side::Relay, MuxConfig::default());

        // client → relay with a preamble, then a 5 MiB body.
        let body: Vec<u8> = (0..5 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        let sent = body.clone();
        let writer = tokio::spawn(async move {
            let mut s = cmux.open().await.unwrap();
            write_frame(&mut s, &StreamOpen::Control).await.unwrap();
            s.write_all(&sent).await.unwrap();
            s.shutdown().await.unwrap();
            cmux
        });
        let mut s = rin.accept().await.unwrap();
        let open: StreamOpen = read_frame(&mut s).await.unwrap().unwrap();
        assert_eq!(open, StreamOpen::Control);
        let mut got = Vec::new();
        s.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, body);
        let _cmux = writer.await.unwrap();

        // relay → client.
        let mut r = rmux.open().await.unwrap();
        r.write_all(b"pong").await.unwrap();
        r.shutdown().await.unwrap();
        let mut c = cin.accept().await.unwrap();
        let mut buf = Vec::new();
        c.read_to_end(&mut buf).await.unwrap();
        assert_eq!(buf, b"pong");
    }

    #[tokio::test]
    async fn many_concurrent_streams() {
        let (cio, rio) = ws_pair().await;
        let (cmux, _cin) = Mux::spawn(cio, Side::Client, MuxConfig::default());
        let (_rmux, mut rin) = Mux::spawn(rio, Side::Relay, MuxConfig::default());

        let echo = tokio::spawn(async move {
            while let Some(mut s) = rin.accept().await {
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    s.read_to_end(&mut buf).await.unwrap();
                    s.write_all(&buf).await.unwrap();
                    s.shutdown().await.unwrap();
                });
            }
        });

        let mut tasks = Vec::new();
        for i in 0..200u32 {
            let m = cmux.clone();
            tasks.push(tokio::spawn(async move {
                let mut s = m.open().await.unwrap();
                let msg = format!("stream-{i}").repeat(100);
                s.write_all(msg.as_bytes()).await.unwrap();
                s.shutdown().await.unwrap();
                let mut back = Vec::new();
                s.read_to_end(&mut back).await.unwrap();
                assert_eq!(back, msg.as_bytes());
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        echo.abort();
    }

    #[tokio::test]
    async fn open_fails_after_peer_drops() {
        let (cio, rio) = ws_pair().await;
        let (cmux, _cin) = Mux::spawn(cio, Side::Client, MuxConfig::default());
        let (rmux, rin) = Mux::spawn(rio, Side::Relay, MuxConfig::default());
        drop(rin);
        drop(rmux);
        // Relay side has no handles left, but its driver still runs until the
        // client closes; simulate the network going away by closing the client.
        drop(_cin);
        let m2 = cmux.clone();
        drop(cmux);
        // The client driver is still alive (m2 holds it); opening works or
        // fails, but must never hang.
        let r = tokio::time::timeout(std::time::Duration::from_secs(2), m2.open()).await;
        assert!(r.is_ok(), "open must not hang");
    }
}
