//! Stack high-water marks by painting.
const PATTERN: u32 = 0xA5A5_5A5A;

unsafe extern "C" {
    static _stack_start_cpu0: u32;
    static _stack_end_cpu0: u32;
}

/// (lowest address, highest address) of the main task's stack on core 0.
pub fn main_stack() -> (usize, usize) {
    (
        (&raw const _stack_end_cpu0) as usize,
        (&raw const _stack_start_cpu0) as usize,
    )
}

/// Fill the unused part of the calling thread's stack `[bottom, sp - margin)` with a pattern.
/// `skip` bytes at the bottom are left alone (esp-rtos keeps its stack guard word there).
///
/// # Safety
/// `bottom..` must be the stack the caller runs on.
// Never inlined: the marker below must sit in a frame of its own, under every live frame.
#[inline(never)]
pub unsafe fn paint(bottom: usize, skip: usize) {
    let marker = 0u32;
    let sp = (&raw const marker) as usize;
    let mut p = (bottom + skip + 3) & !3;
    while p + 256 < sp {
        unsafe { (p as *mut u32).write_volatile(PATTERN) };
        p += 4;
    }
}

/// Bytes of `[bottom + skip, top)` that have been written since `paint`.
pub fn used(bottom: usize, top: usize, skip: usize) -> usize {
    let mut p = (bottom + skip + 3) & !3;
    while p < top && unsafe { (p as *const u32).read_volatile() } == PATTERN {
        p += 4;
    }
    top - p
}
