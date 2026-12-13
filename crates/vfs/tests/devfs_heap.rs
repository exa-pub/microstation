//! Heap use of the backends, measured with a counting allocator.
//!
//! The numbers are those of the test host (64-bit pointers); on the 32-bit
//! target the bookkeeping parts are smaller, the data buffers are the same.
//! Run with `--nocapture` to see the table. The assertions are loose upper
//! bounds that catch a regression (e.g. somebody buffering a whole frame).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::rc::Rc;

use async_trait::async_trait;
use futures_executor::block_on;
use vfs::devfs::mock::MockNodes;
use vfs::{
    DevConfig, DevFs, DeviceNodes, FileSystem, InputEvent, MemFs, OpenFlags, OverlayFs, ProcFs,
    Result, RomFile, RomFs,
};

/// Output devices that keep nothing (the mock records what it is given,
/// which would be counted as heap of the filesystem).
struct Sink;

#[async_trait(?Send)]
impl DeviceNodes for Sink {
    fn screen_size(&self) -> (u16, u16) {
        (320, 240)
    }
    fn screen_read(&self, _x: u16, _y: u16, out: &mut [u16]) {
        out.fill(0);
    }
    fn speaker_start(&self, _rate: u32) -> Result<()> {
        Ok(())
    }
    async fn speaker_write(&self, _samples: &[i16]) -> Result<()> {
        Ok(())
    }
    async fn input(&self, _event: InputEvent) -> Result<()> {
        Ok(())
    }
    async fn set_backlight(&self, _percent: u8) -> Result<()> {
        Ok(())
    }
}

thread_local! {
    static LIVE: Cell<usize> = const { Cell::new(0) };
    static PEAK: Cell<usize> = const { Cell::new(0) };
}

struct Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = LIVE.try_with(|live| {
            live.set(live.get() + layout.size());
            let _ = PEAK.try_with(|peak| peak.set(peak.get().max(live.get())));
        });
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let _ = LIVE.try_with(|live| live.set(live.get().saturating_sub(layout.size())));
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

fn live() -> usize {
    LIVE.with(|l| l.get())
}

/// Start a peak measurement at the current level.
fn reset_peak() -> usize {
    let now = live();
    PEAK.with(|p| p.set(now));
    now
}

fn peak_above(base: usize) -> usize {
    PEAK.with(|p| p.get()).saturating_sub(base)
}

struct Usage {
    /// Heap held while the node is open and idle.
    open: usize,
    /// Highest heap use at any moment of open + transfer + close.
    peak: usize,
}

/// Open `path`, move all its data in `chunk`-byte calls, close.
async fn measure(fs: &dyn FileSystem, path: &str, input: Option<&[u8]>, chunk: usize) -> Usage {
    let mut buf = vec![0u8; chunk];
    let base = reset_peak();
    let flags = if input.is_some() {
        OpenFlags::CREATE_TRUNC
    } else {
        OpenFlags::READ
    };
    let fh = fs.open(path, flags).await.unwrap();
    let open = live() - base;
    match input {
        Some(data) => {
            for piece in data.chunks(chunk) {
                let mut off = 0;
                while off < piece.len() {
                    off += fs.write(fh, &piece[off..]).await.unwrap();
                }
            }
        }
        None => {
            // Bounded: /dev/zero and /dev/random never end.
            let mut total = 0;
            while total < 300_000 {
                let n = fs.read(fh, &mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                total += n;
            }
        }
    }
    fs.close(fh).await.unwrap();
    let peak = peak_above(base);
    assert_eq!(live(), base, "{path}: heap not returned after close");
    Usage { open, peak }
}

static BIG: [u8; 5000] = [0x5A; 5000];
static ROM: [RomFile; 2] = [
    RomFile {
        path: "/README.md",
        data: b"# Station\n",
    },
    RomFile {
        path: "/apps/clock/main.wasm",
        data: &BIG,
    },
];

#[test]
fn heap_per_open_node() {
    block_on(async {
        let mock = Rc::new(MockNodes::new());
        let dev = DevFs::new(
            mock.clone(),
            DevConfig {
                mic_default_ms: 1_000,
                ..DevConfig::default()
            },
        );
        let proc = ProcFs::new(mock.clone());
        let out = DevFs::new(Rc::new(Sink), DevConfig::default());
        // Let the handle tables reach their working size first.
        for _ in 0..2 {
            for fs in [&dev, &out] {
                let a = fs.open("/null", OpenFlags::READ).await.unwrap();
                let b = fs.open("/null", OpenFlags::READ).await.unwrap();
                fs.release(a);
                fs.release(b);
            }
            let a = proc.open("/uptime", OpenFlags::READ).await.unwrap();
            let b = proc.open("/uptime", OpenFlags::READ).await.unwrap();
            proc.release(a);
            proc.release(b);
        }

        let mut wav = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0\x80\x3e\0\0\0\xfa\0\0\x04\0\x10\0data\0\x7d\0\0".to_vec();
        wav.resize(44 + 32_000, 7);
        println!("heap bytes (64-bit host): held while open / peak during open+transfer+close");
        let report = |name: &str, u: Usage, max_open: usize, max_peak: usize| {
            println!("  {name:<28} {:>6} / {:>6}", u.open, u.peak);
            assert!(
                u.open <= max_open,
                "{name}: {} bytes held while open",
                u.open
            );
            assert!(u.peak <= max_peak, "{name}: peak {} bytes", u.peak);
        };
        report(
            "/dev/screen.bmp",
            measure(&dev, "/screen.bmp", None, 512).await,
            0,
            768,
        );
        report(
            "/dev/screen.raw",
            measure(&dev, "/screen.raw", None, 512).await,
            0,
            768,
        );
        report(
            "/dev/screen.png",
            measure(&dev, "/screen.png", None, 512).await,
            3_000,
            3_400,
        );
        report(
            "/dev/mic.wav (record)",
            measure(&dev, "/mic.wav", None, 512).await,
            0,
            1_024,
        );
        report(
            "/dev/mic.wav (set seconds)",
            measure(&dev, "/mic.wav", Some(b"3\n"), 512).await,
            0,
            768,
        );
        report(
            "/dev/speaker (stereo wav)",
            measure(&out, "/speaker", Some(&wav), 512).await,
            0,
            1_024,
        );
        report(
            "/dev/touch",
            measure(&out, "/touch", Some(b"1 2\n3 4 5 6 7\n"), 512).await,
            0,
            768,
        );
        report(
            "/dev/keys",
            measure(&out, "/keys", Some(b"a b c 100\n"), 512).await,
            0,
            768,
        );
        report(
            "/dev/backlight (write)",
            measure(&out, "/backlight", Some(b"50\n"), 512).await,
            0,
            768,
        );
        report(
            "/dev/backlight (read)",
            measure(&dev, "/backlight", None, 512).await,
            0,
            768,
        );
        report("/dev/zero", measure(&dev, "/zero", None, 512).await, 0, 768);
        report(
            "/dev/random",
            measure(&dev, "/random", None, 512).await,
            0,
            768,
        );
        report(
            "/proc/meminfo",
            measure(&proc, "/meminfo", None, 512).await,
            256,
            768,
        );

        let rom = Rc::new(RomFs::new(&ROM));
        let flash = Rc::new(MemFs::new(1 << 20));
        let overlay = OverlayFs::new(flash.clone(), rom.clone());
        // Let these handle tables reach their working size, too.
        let warm = flash.open("/warm", OpenFlags::CREATE_TRUNC).await.unwrap();
        let warm2 = flash.open("/warm", OpenFlags::READ).await.unwrap();
        flash.release(warm);
        flash.release(warm2);
        flash.remove("/warm").await.unwrap();
        for fs in [&*rom as &dyn FileSystem, &overlay] {
            let a = fs.open("/README.md", OpenFlags::READ).await.unwrap();
            let b = fs.open("/README.md", OpenFlags::READ).await.unwrap();
            let c = fs.opendir("/").await.unwrap();
            fs.release(a);
            fs.release(b);
            fs.release(c);
        }
        report(
            "romfs file",
            measure(&*rom, "/apps/clock/main.wasm", None, 512).await,
            0,
            256,
        );
        report(
            "overlay: ROM file (read)",
            measure(&overlay, "/apps/clock/main.wasm", None, 512).await,
            0,
            768,
        );
        // Directory handles: the ROM side holds nothing, the overlay holds
        // the path for the merge.
        let base = reset_peak();
        let d = rom.opendir("/apps/clock").await.unwrap();
        let held = live() - base;
        while rom.readdir(d).await.unwrap().is_some() {}
        rom.close(d).await.unwrap();
        println!(
            "  {:<28} {:>6} / {:>6}",
            "romfs directory",
            held,
            peak_above(base)
        );
        assert_eq!(held, 0);
        let base = reset_peak();
        let d = overlay.opendir("/apps/clock").await.unwrap();
        let held = live() - base;
        while overlay.readdir(d).await.unwrap().is_some() {}
        overlay.close(d).await.unwrap();
        println!(
            "  {:<28} {:>6} / {:>6}",
            "overlay directory",
            held,
            peak_above(base)
        );
        assert!(held <= 64, "{held}");
        assert_eq!(live(), base);

        // Copy-up of a 5000-byte ROM file: the transient heap on top of what
        // the upper filesystem stores for the copy.
        let base = reset_peak();
        let stored_before = flash.used_bytes();
        let fh = overlay
            .open("/apps/clock/main.wasm", OpenFlags::CREATE_APPEND)
            .await
            .unwrap();
        let stored = flash.used_bytes() - stored_before;
        let transient = peak_above(base).saturating_sub(live() - base);
        overlay.close(fh).await.unwrap();
        println!(
            "  {:<28} {:>6} transient on top of {} bytes stored in the upper layer",
            "overlay: copy-up", transient, stored
        );
        assert!(transient <= 2_048, "{transient}");
        assert!(peak_above(base) <= stored + 4_096);
    });
}
