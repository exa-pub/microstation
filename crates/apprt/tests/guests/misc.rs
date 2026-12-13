//! Small misbehaviours selected by the launch argument.
//@ mem=32k stack=4k
#![no_std]
#![no_main]
use m5app::prelude::*;

#[inline(never)]
fn dive(n: u32, pad: &mut [u8; 64]) -> u32 {
    pad[(n % 64) as usize] = n as u8;
    let mut next = [0u8; 64];
    core::hint::black_box(&mut next);
    dive(core::hint::black_box(n + 1), &mut next) + pad[0] as u32
}

fn main() {
    let mut name_buf = [0u8; 32];
    match sys::arg(&mut name_buf) {
        // Allocate until the heap is exhausted: must end in a clean abort, not a host problem.
        "membomb" => {
            let mut hoard: Vec<Vec<u8>> = Vec::new();
            loop {
                hoard.push(vec![0xaa; 4096]);
            }
        }
        // The memory is fixed: growing must be refused.
        "grow" => {
            let before = core::arch::wasm32::memory_size(0);
            let r = core::arch::wasm32::memory_grow(0, 65536);
            log!("grow: size {} result {}", before, r as i32);
            sys::exit(if r == usize::MAX { 0 } else { 1 });
        }
        // Unbounded recursion with stack buffers: runs off the app's own stack.
        "recurse" => {
            let mut p = [0u8; 64];
            let r = dive(0, &mut p);
            core::hint::black_box(r);
        }
        "panic" => {
            let v: Vec<u32> = Vec::new();
            let i = core::hint::black_box(3);
            log!("{}", v[i]);
        }
        "wild" => unsafe {
            core::ptr::write_volatile(0x7fff_0000 as *mut u32, 1);
        },
        "badptr" => unsafe {
            m5app::raw::log(2, 0x00ff_0000 as *const u8, 16);
        },
        // Open handles and never close them; keep running until killed.
        "leak" => {
            for name in ["a", "b", "c"] {
                core::mem::forget(fs::File::create(name).unwrap());
            }
            core::mem::forget(http::request(http::Method::Get, "https://example.test/data", "", &[]).unwrap());
            audio::tone(440, 5000, 50);
            loop {
                gfx::frame();
            }
        }
        // Same, but return normally.
        "leak-exit" => {
            core::mem::forget(fs::File::create("a").unwrap());
            core::mem::forget(http::request(http::Method::Get, "https://example.test/data", "", &[]).unwrap());
        }
        "exit7" => sys::exit(7),
        "launch" => {
            let _ = sys::launch("clock", "tz=3");
        }
        // Heap sanity: allocate, free and reuse blocks of many sizes and alignments.
        "heap" => {
            let mut live: Vec<Vec<u64>> = Vec::new();
            let mut seed = 12345u32;
            for round in 0..400 {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let n = (seed >> 20) as usize % 40 + 1;
                live.push(vec![round as u64; n]);
                if live.len() > 12 {
                    let victim = (seed >> 8) as usize % live.len();
                    let v = live.swap_remove(victim);
                    if v.iter().any(|&x| x != v[0]) {
                        sys::abort("heap corrupted");
                    }
                }
            }
            let s: String = format!("{}-{}", live.len(), live.iter().map(|v| v.len()).sum::<usize>());
            let boxed = Box::new([7u8; 100]);
            log!("heap ok {} {}", s, boxed[99]);
        }
        other => {
            log!("misc: unknown test `{}`", other);
            sys::exit(2);
        }
    }
}
m5app::app!(main, name = "misc");
