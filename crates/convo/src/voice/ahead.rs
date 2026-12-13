//! The voice host's connection, opened while the backend's part of a call's set-up runs.
//!
//! The mint names the realtime socket, but the host is known before (the desktop dials only
//! `wss://api.x.ai/…`). On the station the TLS handshake to it is ~0.8 s of the chip's time
//! and the backend's part (harness session, mint) ~0.8 s of waiting for the network: done
//! side by side, the handshake is mostly gone from the set-up. Nothing about the connection
//! changes: the same connector, host name and certificate checks; a connection the mint does
//! not point to is closed unused.
use core::future::Future;
use core::pin::pin;

use embassy_futures::select::{select, Either};
use grokvoice::{Connector, Url};

/// Runs `setup` and, if `origin` is given, opens a connection to it at the same time. The
/// connection is waited for only if `setup` succeeds (a call needs it next anyway).
pub(crate) async fn with_line<S, E, V: Connector>(
    setup: impl Future<Output = Result<S, E>>,
    net: &mut V,
    origin: Option<&str>,
) -> (Result<S, E>, Option<V::Stream>) {
    let Some(url) = origin.and_then(Url::parse) else {
        return (setup.await, None);
    };
    let target = url.target(&[]);
    let line = async {
        net.connect(&target)
            .await
            .map_err(|e| log::info!("convo: call: no line to the voice host ahead: {e:?}"))
            .ok()
    };
    let (mut setup, mut line) = (pin!(setup), pin!(line));
    match select(setup.as_mut(), line.as_mut()).await {
        Either::First(Err(e)) => (Err(e), None),
        Either::First(ok) => (ok, line.await),
        Either::Second(early) => (setup.await, early),
    }
}

/// `early` if it was opened to the host and port that `websocket_url` names.
pub(crate) fn for_url<St>(
    early: Option<St>,
    origin: Option<&str>,
    websocket_url: &str,
) -> Option<St> {
    let early = early?;
    let (a, b) = (origin.and_then(Url::parse)?, Url::parse(websocket_url)?);
    if (a.tls, a.host, a.port) == (b.tls, b.host, b.port) {
        Some(early)
    } else {
        log::info!(
            "convo: call: the mint names another voice host: the line opened ahead is closed"
        );
        None
    }
}
