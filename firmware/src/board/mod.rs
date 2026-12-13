//! Boards. One cargo feature and one module per board; everything chip- or board-specific lives
//! below this directory (pins, power sequencing, panel, touch, audio wiring, RTC).
//!
//! A board module exports:
//!
//! * `CAPS: station::platform::BoardCaps` — what the portable core learns about the hardware;
//! * `early_init()` — the first statement on every core (before any interrupt can fire);
//! * `init(peripherals) -> Board` — bring-up on the PRO core: power, panel, buses. `Board` holds
//!   the board's implementations of the `station::platform` device traits
//!   (`Display`, `Input` source, `AudioIn`, `AudioOut`, `Power`, the RTC half of `Clock`) and
//!   the chip peripherals the generic platform code needs (`WIFI`, `FLASH`, second core, …);
//! * `crash_screen(text)` — best-effort picture from the panic handler;
//! * `Frontend` — the type of its screens (`uimodel::Frontend`), from its own UI crate in
//!   `boards/<id>/ui`.
//!
//! The generic platform code (`crate::platform`: settings store, clock, flash, updates; `crate::net`:
//! WiFi, sockets + TLS) is the same for every board. Boards draw through `crate::fb`.

#[cfg(feature = "board-core2-v13")]
mod core2_v13;
#[cfg(feature = "board-core2-v13")]
pub use core2_v13::*;

#[cfg(feature = "board-epaper-1in54-v2")]
mod epaper_1in54_v2;
#[cfg(feature = "board-epaper-1in54-v2")]
pub use epaper_1in54_v2::*;

#[cfg(not(any(feature = "board-core2-v13", feature = "board-epaper-1in54-v2")))]
compile_error!("select a board: --features board-core2-v13 or board-epaper-1in54-v2");

#[cfg(all(feature = "board-core2-v13", feature = "board-epaper-1in54-v2"))]
compile_error!("select exactly one board feature");
