//! Host test kit (feature `testkit`): virtual time and an in-memory platform.
//!
//! ```ignore
//! let world = World::new(Board::CORE2_V13);
//! let svc = world.service(Config::default());
//! let station = Station::new(&world, svc.clone());
//! run_with(&svc, station.run(), async {
//!     station.report();
//!     svc.launch("/apps/clock.wasm", "");
//!     sleep_ms(3000).await;
//!     world.picture()       // apprt::testhost::Framebuffer: to_png(), pixels
//! });
//! ```
//!
//! Enabling the feature links this module's `embassy-time` driver: do not combine it with
//! another one (`embassy-time/std`) in the same binary.

pub mod time;
mod world;

pub use apprt::testhost::Framebuffer;
pub use world::*;
