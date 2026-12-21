//! The slave's control: RPC requests one at a time, their responses, its events.
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

use embassy_sync::{
    blocking_mutex::raw::CriticalSectionRawMutex, channel::Channel, mutex::Mutex, signal::Signal,
};
use embassy_time::{Duration, with_timeout};
use esphosted::{
    frame::Iface,
    rpc::{self, Event, Msg, Request},
    serial,
};

type Cs = CriticalSectionRawMutex;

/// A response: the whole `Rpc` message, decoded on demand.
pub struct Response(Vec<u8>);

impl Response {
    pub fn msg(&self) -> Msg<'_> {
        // (checked when it came in)
        rpc::decode(&self.0).unwrap_or(Msg {
            kind: 0,
            id: 0,
            uid: 0,
            body: &[],
        })
    }
}

/// Why a call has no answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The slave answered with this `esp_err_t`.
    Status(i32),
    /// No answer in [`ANSWER`]: the slave or the bus is gone.
    NoAnswer,
}

/// How long a slave may take for an answer: a blocking scan of every channel takes about 2.5 s
/// on a C6. A call that takes longer has failed (the station sees a driver error), it is not
/// tried again.
pub const ANSWER: Duration = Duration::from_secs(10);

static ONE: Mutex<Cs, ()> = Mutex::new(());
static UID: AtomicU32 = AtomicU32::new(0);
pub(crate) static RESPONSE: Signal<Cs, Response> = Signal::new();

/// What the slave reported, as the WiFi driver needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlaveEvent {
    /// Associated with `bssid` on `channel`.
    Connected {
        bssid: [u8; 6],
        channel: u8,
    },
    /// Not associated (any more): `wifi_err_reason_t`.
    Disconnected {
        reason: u16,
    },
    ScanDone,
    /// The slave started again (after a reset of its own): its WiFi is not set up.
    Restarted,
}

pub(crate) static EVENTS: Channel<Cs, SlaveEvent, 8> = Channel::new();

/// The next event of the slave.
pub async fn next_event() -> SlaveEvent {
    EVENTS.receive().await
}

/// An event that is already in, if any.
pub fn try_next_event() -> Option<SlaveEvent> {
    EVENTS.try_receive().ok()
}

/// Events dropped because nobody read them.
pub static EVENTS_LOST: AtomicU32 = AtomicU32::new(0);

/// One request and its response (`Err(Status)` when the slave says it failed).
pub async fn call(req: &Request<'_>) -> Result<Response, Error> {
    let _one = ONE.lock().await;
    let uid = UID.fetch_add(1, Relaxed).wrapping_add(1);
    let mut msg = Vec::with_capacity(256);
    req.encode(uid, &mut msg);
    RESPONSE.reset();
    crate::tx::send_control(Iface::Serial, 0, 0, |p| {
        let n = serial::REQUEST_HEAD + msg.len();
        p[serial::REQUEST_HEAD..n].copy_from_slice(&msg);
        serial::request_head(p, msg.len());
        n
    })
    .await;
    let want = rpc::id::response(req.id());
    let r = with_timeout(ANSWER, async {
        loop {
            let r = RESPONSE.wait().await;
            let m = r.msg();
            if m.id == want && m.uid == uid {
                return r;
            }
            log::warn!(
                "esphost: response {} uid {} while waiting for {want} uid {uid}",
                m.id,
                m.uid
            );
        }
    })
    .await
    .map_err(|_| {
        // (the slave may have restarted: the link looks at the card)
        crate::link::CHECK.signal(());
        Error::NoAnswer
    })?;
    match r.msg().status() {
        Ok(0) => Ok(r),
        Ok(e) => Err(Error::Status(e)),
        Err(_) => Err(Error::Status(-1)),
    }
}

/// The slave started again: the link is down until the driver has set it up.
pub(crate) fn restarted() {
    crate::set_link(false);
    if EVENTS.try_send(SlaveEvent::Restarted).is_err() {
        EVENTS_LOST.fetch_add(1, Relaxed);
    }
}

/// A whole SERIAL message from the slave: a response for [`call`], an event for the driver.
pub(crate) fn received(data: &[u8]) {
    let Ok((ep, body)) = serial::parse(data) else {
        log::warn!("esphost: a control message without its endpoint");
        return;
    };
    let Ok(m) = rpc::decode(body) else {
        log::warn!("esphost: a malformed RPC message");
        return;
    };
    match (ep, m.kind) {
        (serial::Endpoint::Response, rpc::RESPONSE) => RESPONSE.signal(Response(body.to_vec())),
        (_, rpc::EVENT) => {
            let ev = match m.event() {
                Ok(Event::StaConnected { bssid, channel, .. }) => {
                    crate::set_link(true);
                    SlaveEvent::Connected { bssid, channel }
                }
                Ok(Event::StaDisconnected { reason, .. }) => {
                    crate::set_link(false);
                    SlaveEvent::Disconnected { reason }
                }
                Ok(Event::ScanDone { .. }) => SlaveEvent::ScanDone,
                // (every start: the link's start-up event says it first)
                Ok(Event::Init | Event::Heartbeat(_) | Event::NoArgs(_) | Event::Other(_)) => {
                    return;
                }
                Err(_) => {
                    log::warn!("esphost: a malformed event {}", m.id);
                    return;
                }
            };
            if EVENTS.try_send(ev).is_err() {
                EVENTS_LOST.fetch_add(1, Relaxed);
            }
        }
        _ => log::warn!("esphost: message {} of kind {} on {ep:?}", m.id, m.kind),
    }
}
