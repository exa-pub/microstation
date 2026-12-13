//! Real sockets for the simulation: a blocking stream on its own I/O thread behind the
//! station's [`Connection`]. Reads are cancel-safe (bytes wait in a queue), so the protocol
//! client can drop and retry them as it does on the device. Use with real time
//! ([`crate::TimeMode::Real`]): a long-poll has no end virtual time could wait for.

use std::cell::Cell;
use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};
use std::time::Duration;

use station::platform::{Connection, Endpoint, Net, NetError, Security};

struct Inbox {
    data: VecDeque<u8>,
    closed: bool,
    waker: Option<Waker>,
}

/// A connection served by an I/O thread.
pub struct PumpConn {
    inbox: Arc<Mutex<Inbox>>,
    outbox: mpsc::Sender<Vec<u8>>,
    dropped: Arc<AtomicBool>,
    /// "The network is down" (see [`PumpConn::cut_by`]).
    down: Option<Rc<Cell<bool>>>,
    /// The network went down while this connection was open: it is gone for good.
    dead: bool,
}

impl PumpConn {
    /// Take over a blocking stream. **The stream's reads must time out** after a few
    /// milliseconds (`TcpStream::set_read_timeout`), so the thread can alternate between
    /// reading and writing.
    pub fn spawn<S: Read + Write + Send + 'static>(mut stream: S) -> Self {
        let inbox = Arc::new(Mutex::new(Inbox {
            data: VecDeque::new(),
            closed: false,
            waker: None,
        }));
        let dropped = Arc::new(AtomicBool::new(false));
        let (outbox, pending) = mpsc::channel::<Vec<u8>>();
        let (theirs, gone) = (inbox.clone(), dropped.clone());
        std::thread::spawn(move || {
            let mut buf = [0u8; 16 * 1024];
            let close = |why: bool| {
                let mut i = theirs.lock().unwrap();
                i.closed = why;
                if let Some(w) = i.waker.take() {
                    w.wake();
                }
            };
            loop {
                if gone.load(Ordering::Acquire) {
                    return;
                }
                while let Ok(out) = pending.try_recv() {
                    if stream
                        .write_all(&out)
                        .and_then(|()| stream.flush())
                        .is_err()
                    {
                        return close(true);
                    }
                }
                match stream.read(&mut buf) {
                    Ok(0) => return close(true),
                    Ok(n) => {
                        let mut i = theirs.lock().unwrap();
                        i.data.extend(&buf[..n]);
                        if let Some(w) = i.waker.take() {
                            w.wake();
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                        ) => {}
                    Err(_) => return close(true),
                }
            }
        });
        Self {
            inbox,
            outbox,
            dropped,
            down: None,
            dead: false,
        }
    }

    /// Tie the connection to a "the network is down" flag: when the flag is set the
    /// connection breaks (reads and writes fail, the socket is closed) and stays broken, as
    /// the sockets of a device do when its WiFi link goes away.
    pub fn cut_by(mut self, down: Rc<Cell<bool>>) -> Self {
        self.down = Some(down);
        self
    }

    /// True once the network has gone down under this connection.
    fn cut(&mut self) -> bool {
        if !self.dead && self.down.as_ref().is_some_and(|d| d.get()) {
            self.dead = true;
            // the I/O thread closes the socket: the peer sees the connection end
            self.dropped.store(true, Ordering::Release);
        }
        self.dead
    }
}

impl Drop for PumpConn {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::Release);
    }
}

impl embedded_io_async::ErrorType for PumpConn {
    type Error = NetError;
}

impl embedded_io_async::Read for PumpConn {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
        loop {
            if self.cut() {
                return Err(NetError::Closed);
            }
            let inbox = &self.inbox;
            let data = std::future::poll_fn(|cx| {
                let mut i = inbox.lock().unwrap();
                if !i.data.is_empty() {
                    let n = buf.len().min(i.data.len());
                    for (b, v) in buf.iter_mut().zip(i.data.drain(..n)) {
                        *b = v;
                    }
                    Poll::Ready(Ok(n))
                } else if i.closed {
                    Poll::Ready(Ok(0))
                } else {
                    i.waker = Some(cx.waker().clone());
                    Poll::Pending
                }
            });
            if self.down.is_none() {
                return data.await;
            }
            // nobody wakes a reader when the network goes down: look at the flag now and then
            let look = embassy_time::Timer::after(embassy_time::Duration::from_millis(50));
            match embassy_futures::select::select(data, look).await {
                embassy_futures::select::Either::First(r) => return r,
                embassy_futures::select::Either::Second(()) => {}
            }
        }
    }
}

impl embedded_io_async::Write for PumpConn {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, NetError> {
        if self.cut() || self.inbox.lock().unwrap().closed {
            return Err(NetError::Closed);
        }
        self.outbox
            .send(buf.to_vec())
            .map_err(|_| NetError::Closed)?;
        Ok(buf.len())
    }

    async fn flush(&mut self) -> Result<(), NetError> {
        Ok(())
    }
}

impl grokvoice::RxOffload for PumpConn {}

impl Connection for PumpConn {
    async fn close(&mut self) {
        self.dropped.store(true, Ordering::Release);
    }
}

/// Open a TCP connection the way [`PumpConn`] needs it.
pub fn tcp_connect(host: &str, port: u16) -> Result<TcpStream, NetError> {
    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|_| NetError::Dns)?
        .next()
        .ok_or(NetError::Dns)?;
    let sock =
        TcpStream::connect_timeout(&addr, Duration::from_secs(10)).map_err(|e| match e.kind() {
            ErrorKind::TimedOut => NetError::Timeout,
            _ => NetError::Connect,
        })?;
    let _ = sock.set_nodelay(true);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(5)));
    Ok(sock)
}

/// Plain TCP through the host's sockets (TLS is the host simulator's business).
#[derive(Default)]
pub struct TcpNet {
    /// The network is "down": every connection is refused, and the open ones break.
    pub offline: Rc<Cell<bool>>,
    /// Called when a connection is about to be opened (a test notes what the station was
    /// doing at that moment).
    pub on_connect: Option<Rc<dyn Fn()>>,
}

impl Net for TcpNet {
    type Conn = PumpConn;

    async fn connect(&self, to: &Endpoint<'_>) -> Result<PumpConn, NetError> {
        if self.offline.get() {
            return Err(NetError::Offline);
        }
        if to.security != Security::Plain {
            return Err(NetError::Tls);
        }
        if let Some(note) = &self.on_connect {
            note();
        }
        let host = to.host.to_string();
        let port = to.port;
        let sock = crate::offload(move || tcp_connect(&host, port)).await?;
        Ok(PumpConn::spawn(sock).cut_by(self.offline.clone()))
    }
}
