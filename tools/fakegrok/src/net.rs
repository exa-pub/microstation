//! Listeners and the transport-level fault layer.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::task::{ready, Context, Poll};
use std::time::Duration;

use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto;
use rustls::ServerConfig;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;

use crate::http::{handle, ListenerInfo};
use crate::state::Inner;

/// Where in the stack a [`Chop`] sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer {
    /// Above TLS (or directly on the socket of the plain listener): limits how much plaintext
    /// goes out per write, i.e. the size of TLS records and of what the client's HTTP parser
    /// gets at once.
    Plain,
    /// Below TLS: limits the size of TCP writes, splitting TLS records across segments.
    Tcp,
}

/// Passes reads through and splits writes into pieces of at most the configured size, with an
/// optional pause after each piece. The limits are read on every write, so they apply to
/// connections that are already open.
pub struct Chop<S> {
    stream: S,
    inner: Arc<Inner>,
    layer: Layer,
    pause: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<S> Chop<S> {
    pub fn new(stream: S, inner: Arc<Inner>, layer: Layer) -> Self {
        Self { stream, inner, layer, pause: None }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Chop<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Chop<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        if let Some(pause) = &mut self.pause {
            ready!(pause.as_mut().poll(cx));
            self.pause = None;
        }
        let limit = match self.layer {
            Layer::Plain => self.inner.net.write_chunk.load(Ordering::Relaxed),
            Layer::Tcp => self.inner.net.tcp_chunk.load(Ordering::Relaxed),
        };
        let take = if limit == 0 { buf.len() } else { buf.len().min(limit) };
        let written = ready!(Pin::new(&mut self.stream).poll_write(cx, &buf[..take]));
        if limit != 0 {
            let ms = self.inner.net.chunk_delay_ms.load(Ordering::Relaxed);
            if ms > 0 {
                self.pause = Some(Box::pin(tokio::time::sleep(Duration::from_millis(ms))));
            }
        }
        Poll::Ready(written)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

async fn serve_connection<S>(inner: Arc<Inner>, info: Arc<ListenerInfo>, peer: SocketAddr, stream: S)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = service_fn(move |req| handle(inner.clone(), info.clone(), peer, req));
    let builder = auto::Builder::new(TokioExecutor::new());
    // Errors here are client disconnects and injected faults; the request log has the details.
    let _ = builder.serve_connection_with_upgrades(TokioIo::new(stream), service).await;
}

/// Accepts connections until the task is aborted; aborting it also ends its connections.
pub async fn serve(inner: Arc<Inner>, listener: TcpListener, info: Arc<ListenerInfo>, tls: Option<Arc<ServerConfig>>) {
    let acceptor = tls.map(TlsAcceptor::from);
    let mut connections = JoinSet::new();
    loop {
        let (stream, peer) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(v) => v,
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    continue;
                }
            },
            // Reap finished connections so the set does not grow without bound.
            Some(_) = connections.join_next(), if !connections.is_empty() => continue,
        };
        let _ = stream.set_nodelay(true);
        let (inner, info, acceptor) = (inner.clone(), info.clone(), acceptor.clone());
        connections.spawn(async move {
            let stream: Chop<TcpStream> = Chop::new(stream, inner.clone(), Layer::Tcp);
            match acceptor {
                Some(acceptor) => match acceptor.accept(stream).await {
                    Ok(tls) => serve_connection(inner.clone(), info, peer, Chop::new(tls, inner, Layer::Plain)).await,
                    Err(e) => {
                        if inner.verbose {
                            eprintln!("fakegrok: [{}] TLS handshake with {peer} failed: {e}", info.name);
                        }
                        let now = inner.now_ms();
                        let mut st = inner.st();
                        st.tls_failures.push((now, format!("{peer}: {e}")));
                        if st.tls_failures.len() > 200 {
                            st.tls_failures.remove(0);
                        }
                    }
                },
                None => serve_connection(inner.clone(), info, peer, Chop::new(stream, inner, Layer::Plain)).await,
            }
        });
    }
}
