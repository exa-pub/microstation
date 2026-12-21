#![no_std]
#![doc = include_str!("../README.md")]

extern crate alloc;

mod frontend;
mod model;
mod screen;

pub use frontend::{AppAreas, Frontend};
pub use model::*;
pub use screen::{ColorClass, KeyNames, Keys, RefreshClass, ScreenDesc};
// The toolkit's value types the contract carries.
pub use uikit::avatar::{Avatar, AvatarColor, AvatarImage, AvatarShape, Pixels};
pub use uikit::geom::{Dirty, Rect};
pub use uikit::qr::Qr;
pub use uikit::strings::Lang;

/// Most items kept of a list (networks, bots, sessions); the rest is dropped.
pub const MAX_LIST_ITEMS: usize = 64;
/// Size of the chat transcript window in rows.
pub const MAX_CHAT_ROWS: usize = 32;
/// Most bytes kept of one transcript row; longer text is cut with `…`. A whole reply: the
/// longest row seen in 751 rows of real chats was a 36.9 kB body (JSON with its escapes), the
/// average 0.6 kB. The station keeps row texts in PSRAM (the window: 32 rows, 1 MiB at most).
pub const MAX_ROW_BYTES: usize = 32 * 1024;

/// The area of the screen owned by an app: the home app on
/// [`Route::Home`] or the foreground app on [`Route::App`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppSurface {
    /// The rectangle the app may draw into.
    pub rect: Rect,
    /// Incremented every time the UI painted inside the rectangle: the app
    /// must then repaint all of it. One counter for both owners.
    pub generation: u32,
    /// Which app the surface is for.
    pub owner: AppOwner,
}
