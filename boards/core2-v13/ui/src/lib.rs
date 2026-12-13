#![no_std]
#![doc = include_str!("../README.md")]

extern crate alloc;

mod frontend;
pub mod layout;
mod screens;
mod ui;
mod widgets;

pub use screens::signin::signin_qr;
pub use screens::wifi::sonic_qr;
pub use ui::Ui;
