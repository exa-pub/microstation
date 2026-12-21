//! The radio's station interface, the same functions on either back end: the chip's own radio
//! (esp-radio, feature `esp-radio`: the ESP32 and ESP32-S3) or an ESP32-C6 behind ESP-Hosted
//! (`esphost`, feature `hosted`: the ESP32-P4). A received frame stays where the back end put
//! it (the MAC's descriptor, the SDIO read's buffer) until it is dropped.
use core::task::Context;

#[cfg(feature = "esp-radio")]
pub use esp_radio::wifi::{
    Interface, RxFrame, sta_can_send, sta_rx_held, sta_rx_pop, sta_rx_register_waker, sta_send,
    sta_tx_register_waker,
};
#[cfg(feature = "hosted")]
pub use esphost::{
    Interface, RxFrame, sta_can_send, sta_rx_held, sta_rx_pop, sta_rx_register_waker, sta_send,
    sta_tx_register_waker,
};

/// Is the station associated? `cx` is woken when that changes.
#[cfg(feature = "esp-radio")]
#[inline(always)]
pub fn link_up(iface: &mut Interface, cx: &mut Context<'_>) -> bool {
    embassy_net_driver::Driver::link_state(iface, cx) == embassy_net_driver::LinkState::Up
}

/// Is the station associated? `cx` is woken when that changes.
#[cfg(feature = "hosted")]
#[inline(always)]
pub fn link_up(iface: &mut Interface, cx: &mut Context<'_>) -> bool {
    iface.link_up(cx)
}
