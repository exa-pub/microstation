#![no_std]
#![doc = include_str!("../README.md")]

extern crate alloc;

pub mod avatar;
pub mod canvas;
pub mod color;
pub mod font;
pub mod geom;
pub mod icons;
pub mod qr;
pub mod strings;
pub mod text;
pub mod util;

pub use avatar::{Avatar, AvatarColor, AvatarImage, AvatarShape, Pixels};
pub use canvas::TextRun;
pub use color::{Color, Theme, DARK, PAPER};
pub use geom::{Dirty, Rect};
