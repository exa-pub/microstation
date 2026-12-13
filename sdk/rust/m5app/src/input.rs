//! Touch and keys. Boards differ: check `sys::caps()` (`touch`, `keys`) and never make a key the
//! only way to do something on a touch board or the other way round.

use crate::raw;

/// A hardware key (the Core2 has three below the screen; other boards have fewer or none).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Key {
    A,
    B,
    C,
}

/// An input event.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {
    TouchDown { x: i32, y: i32 },
    TouchMove { x: i32, y: i32 },
    TouchUp { x: i32, y: i32 },
    KeyDown(Key),
    KeyUp(Key),
}

#[repr(C)]
#[derive(Default)]
struct RawEvent {
    kind: u8,
    key: u8,
    x: i16,
    y: i16,
    _reserved: u16,
}

fn decode(e: &RawEvent) -> Option<Event> {
    let (x, y) = (e.x as i32, e.y as i32);
    let key = match e.key {
        0 => Key::A,
        1 => Key::B,
        _ => Key::C,
    };
    Some(match e.kind {
        1 => Event::TouchDown { x, y },
        2 => Event::TouchMove { x, y },
        3 => Event::TouchUp { x, y },
        4 => Event::KeyDown(key),
        5 => Event::KeyUp(key),
        _ => return None,
    })
}

/// Next queued event, without waiting.
pub fn poll() -> Option<Event> {
    let mut e = RawEvent::default();
    if unsafe { raw::poll_event(&mut e as *mut RawEvent as *mut u8) } > 0 {
        decode(&e)
    } else {
        None
    }
}

/// Waits up to `timeout_ms` for an event (negative: forever). `None` on timeout.
pub fn wait(timeout_ms: i32) -> Option<Event> {
    let mut e = RawEvent::default();
    if unsafe { raw::wait_event(timeout_ms, &mut e as *mut RawEvent as *mut u8) } > 0 {
        decode(&e)
    } else {
        None
    }
}

/// Current touch position while the screen is touched.
pub fn touch() -> Option<(i32, i32)> {
    let mut p = [0i16; 2];
    if unsafe { raw::touch(p.as_mut_ptr() as *mut u8) } > 0 {
        Some((p[0] as i32, p[1] as i32))
    } else {
        None
    }
}

/// `true` while the key is held.
pub fn key_down(key: Key) -> bool {
    let held = unsafe { raw::keys() };
    held & (1 << key as i32) != 0
}
