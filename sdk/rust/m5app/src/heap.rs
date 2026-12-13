//! Global allocator: a first-fit free list over the fixed heap between the linker symbols
//! `__heap_base` and `__heap_end` (the app's memory size is fixed at build time, see the
//! `//@ mem=` build option). Freed blocks are merged with their neighbours.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ptr::null_mut;

extern "C" {
    static __heap_base: u8;
    static __heap_end: u8;
}

const UNIT: usize = 8;
const HEADER: usize = 8;

#[repr(C)]
struct Free {
    size: usize,
    next: *mut Free,
}

struct Heap {
    /// Address-ordered list of free blocks.
    head: UnsafeCell<*mut Free>,
    init: UnsafeCell<bool>,
}

// The guest is single-threaded.
unsafe impl Sync for Heap {}

#[global_allocator]
static HEAP: Heap = Heap {
    head: UnsafeCell::new(null_mut()),
    init: UnsafeCell::new(false),
};

impl Heap {
    unsafe fn init(&self) {
        *self.init.get() = true;
        let base = (core::ptr::addr_of!(__heap_base) as usize + UNIT - 1) & !(UNIT - 1);
        let end = core::ptr::addr_of!(__heap_end) as usize & !(UNIT - 1);
        if end >= base + 2 * UNIT {
            let first = base as *mut Free;
            (*first).size = end - base;
            (*first).next = null_mut();
            *self.head.get() = first;
        }
    }

    /// Allocates a block of `need` bytes (a multiple of `UNIT`, header included).
    unsafe fn take(&self, need: usize) -> *mut u8 {
        let mut link: *mut *mut Free = self.head.get();
        loop {
            let cur = *link;
            if cur.is_null() {
                return null_mut();
            }
            let size = (*cur).size;
            if size >= need {
                if size - need >= 2 * UNIT {
                    let rest = (cur as usize + need) as *mut Free;
                    (*rest).size = size - need;
                    (*rest).next = (*cur).next;
                    *link = rest;
                    (*cur).size = need;
                } else {
                    *link = (*cur).next;
                }
                return cur as *mut u8;
            }
            link = core::ptr::addr_of_mut!((*cur).next);
        }
    }

    unsafe fn give(&self, block: *mut Free) {
        let mut link: *mut *mut Free = self.head.get();
        let mut prev: *mut Free = null_mut();
        while !(*link).is_null() && (*link as usize) < block as usize {
            prev = *link;
            link = core::ptr::addr_of_mut!((*prev).next);
        }
        let next = *link;
        (*block).next = next;
        *link = block;
        if !next.is_null() && block as usize + (*block).size == next as usize {
            (*block).size += (*next).size;
            (*block).next = (*next).next;
        }
        if !prev.is_null() && prev as usize + (*prev).size == block as usize {
            (*prev).size += (*block).size;
            (*prev).next = (*block).next;
        }
    }
}

unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if !*self.init.get() {
            self.init();
        }
        let align = layout.align();
        // Over-aligned requests get room to slide the payload and remember the block start.
        let extra = if align > UNIT { align } else { 0 };
        let Some(need) = layout
            .size()
            .checked_add(HEADER + extra + UNIT - 1)
            .map(|n| n & !(UNIT - 1))
        else {
            return null_mut();
        };
        let block = self.take(need.max(2 * UNIT));
        if block.is_null() {
            return null_mut();
        }
        let payload = block as usize + HEADER;
        if extra == 0 {
            return payload as *mut u8;
        }
        let aligned = (payload + UNIT + align - 1) & !(align - 1);
        *((aligned - core::mem::size_of::<usize>()) as *mut usize) = block as usize;
        aligned as *mut u8
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let block = if layout.align() > UNIT {
            *((ptr as usize - core::mem::size_of::<usize>()) as *const usize)
        } else {
            ptr as usize - HEADER
        };
        self.give(block as *mut Free);
    }
}
