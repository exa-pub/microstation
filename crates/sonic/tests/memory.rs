//! The receiver's heap footprint must stay small (ESP32) and `push` must not allocate.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static CALLS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(l.size(), SeqCst) + l.size();
        PEAK.fetch_max(live, SeqCst);
        CALLS.fetch_add(1, SeqCst);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), SeqCst);
        unsafe { System.dealloc(p, l) }
    }
}

#[global_allocator]
static A: Counting = Counting;

#[test]
fn receiver_memory_budget() {
    // one test only in this file: the counters are global
    let payload = [0x5au8; 105];
    let chime = sonic::Modem::Chime.modulate_i16(&payload, 16_000).unwrap();
    let classic = sonic::Modem::Classic.modulate_i16(&payload, 16_000).unwrap();
    let key = sonic::DeviceKey::from_secret_bytes([3; 32]);

    let before = LIVE.load(SeqCst);
    let mut session = sonic::DeviceSession::with_key(key, b"some network").unwrap();
    let heap = LIVE.load(SeqCst) - before;
    let inline = std::mem::size_of::<sonic::DeviceSession>();
    println!("DeviceSession: {heap} bytes on the heap + {inline} bytes inline (both receivers)");
    // the chime's receiver ~31 KB, the classic one ~28 KB (each alone had a 32 KB budget)
    assert!(heap + inline < 64 * 1024, "receivers use {} bytes", heap + inline);
    assert!(inline < 2048, "struct itself is {inline} bytes (it lives on a small task stack while being built)");

    let calls = CALLS.load(SeqCst);
    let peak = PEAK.load(SeqCst);
    let mut frames = 0;
    for chunk in chime.chunks(160).chain(classic.chunks(160)) {
        // (not a valid encrypted frame: demodulates, then fails authentication)
        frames += session.push(chunk).is_some() as usize;
    }
    assert_eq!(frames, 0);
    assert_eq!(session.status().frames_ok, 2);
    assert_eq!(session.auth_failures(), 2);
    assert_eq!(CALLS.load(SeqCst), calls, "push() must not allocate");
    assert_eq!(PEAK.load(SeqCst), peak);
}
