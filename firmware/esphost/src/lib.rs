//! The ESP32-P4's WiFi: an ESP32-C6 on SDIO that runs Espressif's ESP-Hosted slave.
//!
//! * [`run`]: the link task (the C6's reset, the card, the handshake, every frame);
//! * the station's frames, as the radio driver of the other chips offers them: [`sta_rx_pop`]
//!   and its [`RxFrame`] read in place, [`sta_send`], [`sta_can_send`], the wakers;
//! * [`ctl`]: the slave's RPC and its events;
//! * [`Interface`]: the MAC address and the link's state for the network task.
#![no_std]

extern crate alloc;

pub mod ctl;
/// The RPC messages (`esphosted`), for the driver's requests.
pub use esphosted::rpc;
mod link;
mod rx;
mod tx;

use core::{
    sync::atomic::{AtomicBool, Ordering::*},
    task::Context,
};

use critical_section::Mutex;
use embassy_sync::{
    blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal, waitqueue::WakerRegistration,
};

pub use link::{BUS_ERRORS, RESTARTS, run};
pub use rx::{
    DROPPED as RX_DROPPED, PEAK as RX_PEAK, QUEUE as RX_QUEUE, RxFrame, sta_rx_held, sta_rx_pop,
    sta_rx_register_waker,
};
pub use tx::{FULL as TX_FULL, sta_can_send, sta_send, sta_tx_register_waker};

static LINK_UP: AtomicBool = AtomicBool::new(false);
static LINK_WAKER: Mutex<core::cell::RefCell<WakerRegistration>> =
    Mutex::new(core::cell::RefCell::new(WakerRegistration::new()));
static STARTED: Signal<CriticalSectionRawMutex, bool> = Signal::new();
/// The slave's start-up events: one per start of the C6.
static STARTS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static MAC: Mutex<core::cell::Cell<[u8; 6]>> = Mutex::new(core::cell::Cell::new([0; 6]));

pub(crate) fn link_up() -> bool {
    LINK_UP.load(Acquire)
}

pub(crate) fn set_link(up: bool) {
    if LINK_UP.swap(up, AcqRel) != up {
        if !up {
            tx::flush_data();
        }
        critical_section::with(|cs| LINK_WAKER.borrow_ref_mut(cs).wake());
    }
}

pub(crate) fn set_started(up: bool) {
    STARTED.signal(up);
}

/// Waits until the slave has introduced itself (`true`: from then on [`ctl::call`] is
/// answered) or the link has given up (`false`: no card).
pub async fn started() -> bool {
    let up = STARTED.wait().await;
    STARTED.signal(up);
    up
}

/// How often the slave has introduced itself: a new value means it started again (and lost
/// its WiFi set-up).
pub fn starts() -> u32 {
    STARTS.load(Acquire)
}

/// The station's MAC address, once the driver has asked the slave for it.
pub fn set_mac(mac: [u8; 6]) {
    critical_section::with(|cs| MAC.borrow(cs).set(mac));
}

/// The station interface: its address and whether it is associated.
pub struct Interface;

impl Interface {
    pub fn mac_address(&self) -> [u8; 6] {
        critical_section::with(|cs| MAC.borrow(cs).get())
    }

    /// Associated with an access point? `cx` is woken when that changes.
    pub fn link_up(&mut self, cx: &mut Context<'_>) -> bool {
        critical_section::with(|cs| LINK_WAKER.borrow_ref_mut(cs).register(cx.waker()));
        link_up()
    }
}
