//! The generic platform modules the bring-up image needs (`src/platform/`).
#[path = "../platform/clock.rs"]
pub mod clock;
#[path = "../platform/flash.rs"]
pub mod flash;
#[path = "../platform/input.rs"]
pub mod input;
#[path = "../platform/kv.rs"]
pub mod kv;
#[path = "../platform/sys.rs"]
pub mod sys;

/// What `sys` takes from the updater (this image cannot update itself).
pub mod update {
    pub const FW_VERSION_TEXT: &str = env!("STATION_FW_VERSION");
}
