//! Measurements of the flash backend on the NOR simulator:
//!
//!     cargo run --release --example flash_metrics
//!
//! Prints mount cost, allocator scan cost, heap use, write amplification
//! and a comparison of configurations. The device counters (calls, bytes,
//! erases) are exact; times are *estimates* from the model in `Cost`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures_executor::block_on;
use vfs::flashfs::{FlashConfig, FlashFs};
use vfs::nor::{NorStats, RamNor};
use vfs::{FileSystem, NoClock, OpenFlags};

// ---- heap accounting ---------------------------------------------------

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        if !p.is_null() {
            let now = LIVE.fetch_add(l.size(), Ordering::Relaxed) + l.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), Ordering::Relaxed);
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = System.realloc(p, l, new);
        if !q.is_null() {
            LIVE.fetch_sub(l.size(), Ordering::Relaxed);
            let now = LIVE.fetch_add(new, Ordering::Relaxed) + new;
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        q
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

fn live() -> usize {
    LIVE.load(Ordering::Relaxed)
}

fn reset_peak() -> usize {
    let l = live();
    PEAK.store(l, Ordering::Relaxed);
    l
}

fn peak() -> usize {
    PEAK.load(Ordering::Relaxed)
}

// ---- time model --------------------------------------------------------

/// Estimated time of flash traffic on the ESP32 (W25Q-class SPI NOR at
/// 40 MHz, cache disabled around every call). Assumptions:
/// - read: 30 us per call + 0.05 us per byte (a 256-byte read: ~43 us),
/// - program: 60 us per call + 2.7 us per byte (a 256-byte page: ~0.75 ms),
/// - 4 KiB sector erase: 45 ms typical (data sheets allow up to 400 ms).
fn ms(s: &NorStats) -> f64 {
    let read = s.reads as f64 * 30.0 + s.read_bytes as f64 * 0.05;
    let prog = s.progs as f64 * 60.0 + s.prog_bytes as f64 * 2.7;
    let erase = s.erases as f64 * 45_000.0;
    (read + prog + erase) / 1000.0
}

fn read_ms(s: &NorStats) -> f64 {
    (s.reads as f64 * 30.0 + s.read_bytes as f64 * 0.05) / 1000.0
}

type Fs = FlashFs<RamNor>;

fn fresh(blocks: u32, cfg: FlashConfig) -> Fs {
    let mut dev = RamNor::new(4096, blocks);
    Fs::format(&mut dev, &cfg).unwrap();
    mount(dev, cfg)
}

fn mount(dev: RamNor, cfg: FlashConfig) -> Fs {
    match Fs::mount(dev, cfg, Rc::new(NoClock)) {
        Ok(fs) => fs,
        Err((e, _)) => panic!("mount: {e:?}"),
    }
}

fn stats(fs: &Fs) -> NorStats {
    fs.with_device(|d| d.stats())
}

async fn put(fs: &Fs, path: &str, data: &[u8], chunk: usize) {
    let fh = fs.open(path, OpenFlags::CREATE_TRUNC).await.unwrap();
    for c in data.chunks(chunk.max(1)) {
        let mut c = c;
        while !c.is_empty() {
            let n = fs.write(fh, c).await.unwrap();
            c = &c[n..];
        }
    }
    fs.close(fh).await.unwrap();
}

fn data(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

/// About `files` files in 10 directories, `bytes` in total.
async fn populate(fs: &Fs, files: usize, bytes: usize) {
    let per_file = bytes / files.max(1);
    for d in 0..10 {
        fs.mkdir(&format!("/dir{d}")).await.unwrap();
    }
    for i in 0..files {
        // Sizes from a tenth to about twice the average.
        let len = per_file / 10 + (per_file * 19 / 10) * ((i * 7919) % 100) / 100;
        put(
            fs,
            &format!("/dir{}/file{i:03}.dat", i % 10),
            &data(len, i as u8),
            4096,
        )
        .await;
    }
}

// ---- sections ----------------------------------------------------------

fn mount_cost(cfg: FlashConfig) {
    println!("\n## Mount cost and first allocation (config {cfg:?})\n");
    println!("| partition | content | mount reads | bytes | est. ms | 1st write reads | bytes | est. ms (read part) | gc() reads | est. ms | statvfs reads | est. ms |");
    println!("|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
    for mb in [1u32, 4, 8, 12] {
        let blocks = mb * 256;
        for fill in ["empty", "half full", "nearly full"] {
            let fs = fresh(blocks, cfg);
            let total = blocks as usize * 4096;
            // About 200 (400) files, fewer where they would not fit (a
            // file takes whole 4 KiB blocks).
            let fill = match fill {
                "empty" => String::from("empty"),
                "half full" => {
                    let files = 200.min(total / 2 / 12_000);
                    block_on(populate(&fs, files, total / 2));
                    format!("half full, {files} files")
                }
                _ => {
                    let files = 400.min(total / 24_000);
                    block_on(populate(&fs, files, total * 78 / 100));
                    let st = block_on(fs.statvfs()).unwrap();
                    format!(
                        "{}% full, {files} files",
                        100 - st.free_bytes * 100 / st.total_bytes
                    )
                }
            };
            let mut dev = fs.unmount();
            dev.reset_stats();
            let fs = mount(dev, cfg);
            let m = stats(&fs);
            // First allocation after mount: littlefs has to find free blocks.
            block_on(put(&fs, "/first-write", &data(300, 1), 300));
            let w = stats(&fs).since(&m);
            // The same work done ahead of time by gc(), on a fresh mount.
            let dev = fs.unmount();
            let fs = mount(dev, cfg);
            let s0 = stats(&fs);
            fs.gc().unwrap();
            let g = stats(&fs).since(&s0);
            let s0 = stats(&fs);
            block_on(fs.statvfs()).unwrap();
            let v = stats(&fs).since(&s0);
            println!(
                "| {mb} MB | {fill} | {} | {} | {:.1} | {} | {} | {:.1} | {} | {:.1} | {} | {:.1} |",
                m.reads, m.read_bytes, ms(&m), w.reads, w.read_bytes, read_ms(&w), g.reads, ms(&g), v.reads, ms(&v),
            );
        }
    }
}

fn directory_cost(cfg: FlashConfig) {
    println!("\n## Directory and lookup cost (4 MB, config default)\n");
    block_on(async {
        let fs = fresh(1024, cfg);
        fs.mkdir("/d").await.unwrap();
        for i in 0..200 {
            put(
                &fs,
                &format!("/d/entry-{i:03}.txt"),
                &data(100, i as u8),
                100,
            )
            .await;
        }
        let dev = fs.unmount();
        let fs = mount(dev, cfg);
        let s0 = stats(&fs);
        let d = fs.opendir("/d").await.unwrap();
        let mut n = 0;
        while fs.readdir(d).await.unwrap().is_some() {
            n += 1;
        }
        fs.close(d).await.unwrap();
        let r = stats(&fs).since(&s0);
        println!("- readdir of {n} entries with size and mtime: {} reads, {} bytes, est. {:.1} ms ({:.2} ms per entry)", r.reads, r.read_bytes, ms(&r), ms(&r) / n as f64);
        let s0 = stats(&fs);
        for i in (0..200).step_by(10) {
            fs.stat(&format!("/d/entry-{i:03}.txt")).await.unwrap();
        }
        let r = stats(&fs).since(&s0);
        println!("- stat of a file in that directory (with mtime): {:.0} reads, {:.0} bytes, est. {:.2} ms each", r.reads as f64 / 20.0, r.read_bytes as f64 / 20.0, ms(&r) / 20.0);
        let s0 = stats(&fs);
        for i in (0..200).step_by(10) {
            let fh = fs
                .open(&format!("/d/entry-{i:03}.txt"), OpenFlags::READ)
                .await
                .unwrap();
            let mut buf = [0u8; 128];
            fs.read(fh, &mut buf).await.unwrap();
            fs.close(fh).await.unwrap();
        }
        let r = stats(&fs).since(&s0);
        println!("- open + read + close of a 100-byte file there: {:.0} reads, {:.0} bytes, est. {:.2} ms each", r.reads as f64 / 20.0, r.read_bytes as f64 / 20.0, ms(&r) / 20.0);
    });
}

fn heap(cfg: FlashConfig) {
    println!(
        "\n## Heap use (64-bit host; pointers are half the size on the ESP32), config {cfg:?}\n"
    );
    block_on(async {
        let mut dev = RamNor::new(4096, 256);
        Fs::format(&mut dev, &cfg).unwrap();
        let before = reset_peak();
        let fs = mount(dev, cfg);
        let idle = live() - before;
        println!(
            "- mounted, idle: {idle} bytes (buffers {} + state)",
            2 * cfg.cache_size + cfg.lookahead_size
        );
        fs.mkdir("/some").await.unwrap();
        put(&fs, "/some/file.txt", &data(5000, 1), 512).await;
        // Warm up the handle tables (their capacity stays allocated).
        let mut warm = Vec::new();
        for i in 0..4 {
            warm.push(
                fs.open(&format!("/some/warm{i}"), OpenFlags::CREATE_TRUNC)
                    .await
                    .unwrap(),
            );
        }
        warm.push(fs.opendir("/some").await.unwrap());
        for h in warm.drain(..) {
            fs.close(h).await.unwrap();
        }
        drop(warm);
        println!(
            "- handle tables after 5 handles were open once: {} bytes",
            live() - before - idle
        );
        let l0 = live();
        let a = fs.open("/some/file.txt", OpenFlags::READ).await.unwrap();
        let one = live() - l0;
        let b = fs.open("/some/file.txt", OpenFlags::READ).await.unwrap();
        let second_handle = live() - l0 - one;
        let c = fs
            .open("/some/other.txt", OpenFlags::CREATE_TRUNC)
            .await
            .unwrap();
        let another = live() - l0 - one - second_handle;
        let l1 = live();
        let d = fs.opendir("/some").await.unwrap();
        let dir = live() - l1;
        println!("- first open file: {one} bytes; second handle on the same file: {second_handle} bytes; another file: {another} bytes; open directory: {dir} bytes");
        for h in [a, b, c, d] {
            fs.close(h).await.unwrap();
        }
        assert_eq!(live(), l0, "open/close leaked");
        // Peak during a mixed workload, on top of the idle mount. The
        // data comes from a buffer allocated beforehand.
        let payload = data(200_000, 3);
        let base = reset_peak();
        fs.mkdir("/w").await.unwrap();
        for i in 0..60 {
            put(
                &fs,
                &format!("/w/f{i}"),
                &payload[i * 10..i * 10 + 1500],
                400,
            )
            .await;
        }
        put(&fs, "/w/big", &payload, 1024).await;
        fs.rename("/w/big", "/big").await.unwrap();
        let d = fs.opendir("/w").await.unwrap();
        while fs.readdir(d).await.unwrap().is_some() {}
        fs.close(d).await.unwrap();
        for i in 0..60 {
            fs.remove(&format!("/w/f{i}")).await.unwrap();
        }
        fs.statvfs().await.unwrap();
        println!("- peak above idle during create/write/rename/readdir/remove/statvfs: {} bytes (one file open at a time; includes the path strings and the returned directory entries)", peak() - base);
        assert_eq!(live(), base, "workload leaked");
        drop(payload);
    });
}

struct Row {
    name: &'static str,
    user_bytes: u64,
    s: NorStats,
}

async fn amplification(cfg: FlashConfig) -> Vec<Row> {
    let mut rows = Vec::new();
    // 100 x 200-byte files.
    let fs = fresh(1024, cfg);
    fs.mkdir("/small").await.unwrap();
    let s0 = stats(&fs);
    for i in 0..100 {
        put(&fs, &format!("/small/f{i:03}"), &data(200, i as u8), 200).await;
    }
    rows.push(Row {
        name: "100 files of 200 bytes",
        user_bytes: 20_000,
        s: stats(&fs).since(&s0),
    });

    // A log: append 100 bytes 500 times, each append durable (open/append/close).
    let fs = fresh(1024, cfg);
    let s0 = stats(&fs);
    for i in 0..500u32 {
        let fh = fs.open("/log", OpenFlags::CREATE_APPEND).await.unwrap();
        fs.write(fh, &data(100, i as u8)).await.unwrap();
        fs.close(fh).await.unwrap();
    }
    rows.push(Row {
        name: "log: 500 appends of 100 bytes, each closed",
        user_bytes: 50_000,
        s: stats(&fs).since(&s0),
    });

    // The same log through one handle, synced every 10 appends.
    let fs = fresh(1024, cfg);
    let s0 = stats(&fs);
    let fh = fs.open("/log", OpenFlags::CREATE_APPEND).await.unwrap();
    for i in 0..500u32 {
        fs.write(fh, &data(100, i as u8)).await.unwrap();
        if i % 10 == 9 {
            fs.sync(fh).await.unwrap();
        }
    }
    fs.close(fh).await.unwrap();
    rows.push(Row {
        name: "log: 500 appends, one handle, sync every 10",
        user_bytes: 50_000,
        s: stats(&fs).since(&s0),
    });

    // One 200 KB file in 1 KB writes.
    let fs = fresh(1024, cfg);
    let s0 = stats(&fs);
    put(&fs, "/big", &data(200_000, 9), 1000).await;
    rows.push(Row {
        name: "one 200 KB file in 1 KB writes",
        user_bytes: 200_000,
        s: stats(&fs).since(&s0),
    });

    // A 2 KB config file rewritten 1000 times.
    let fs = fresh(1024, cfg);
    put(&fs, "/config.json", &data(2048, 0), 2048).await;
    let s0 = stats(&fs);
    for i in 0..1000u32 {
        put(&fs, "/config.json", &data(2048, i as u8), 2048).await;
    }
    rows.push(Row {
        name: "2 KB config rewritten 1000 times",
        user_bytes: 2_048_000,
        s: stats(&fs).since(&s0),
    });

    // The same via temp file + rename.
    let fs = fresh(1024, cfg);
    put(&fs, "/config.json", &data(2048, 0), 2048).await;
    let s0 = stats(&fs);
    for i in 0..1000u32 {
        put(&fs, "/config.tmp", &data(2048, i as u8), 2048).await;
        fs.rename("/config.tmp", "/config.json").await.unwrap();
    }
    rows.push(Row {
        name: "2 KB config via temp + rename, 1000 times",
        user_bytes: 2_048_000,
        s: stats(&fs).since(&s0),
    });

    // A small (inline) state file rewritten 1000 times.
    let fs = fresh(1024, cfg);
    let s0 = stats(&fs);
    for i in 0..1000u32 {
        put(&fs, "/state", &data(60, i as u8), 60).await;
    }
    rows.push(Row {
        name: "60-byte state file rewritten 1000 times",
        user_bytes: 60_000,
        s: stats(&fs).since(&s0),
    });
    rows
}

fn print_amplification(cfg: FlashConfig) {
    println!("\n## Write amplification, config {cfg:?}\n");
    println!("| workload | user bytes | programmed bytes | per user byte | programs | erases | erased bytes per user byte | reads | est. s |");
    println!("|---|---:|---:|---:|---:|---:|---:|---:|---:|");
    for r in block_on(amplification(cfg)) {
        println!(
            "| {} | {} | {} | {:.2} | {} | {} | {:.2} | {} | {:.2} |",
            r.name,
            r.user_bytes,
            r.s.prog_bytes,
            r.s.prog_bytes as f64 / r.user_bytes as f64,
            r.s.progs,
            r.s.erases,
            r.s.erases as f64 * 4096.0 / r.user_bytes as f64,
            r.s.reads,
            ms(&r.s) / 1000.0,
        );
    }
}

fn compare_configs() {
    println!("\n## Configurations compared (sum over the workloads above, plus mount of a half-full 8 MB partition)\n");
    println!("| read | prog | cache | lookahead | static RAM | programmed | erases | reads | read bytes | est. s | mount reads | mount ms | 1st write ms |");
    println!("|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
    let d = FlashConfig::default();
    let candidates = [
        (d.read_size, d.prog_size, d.cache_size, d.lookahead_size),
        (4u32, 4u32, 256u32, 32u32),
        (1, 1, 256, 32),
        (16, 16, 256, 32),
        (64, 16, 256, 32),
        (256, 4, 256, 32),
        (256, 16, 256, 32),
        (256, 64, 256, 32),
        (256, 256, 256, 32),
        (64, 16, 64, 32),
        (128, 16, 128, 32),
        (512, 16, 512, 32),
        (256, 16, 512, 32),
        (1024, 16, 1024, 32),
        (256, 16, 256, 8),
        (256, 16, 256, 128),
        (256, 16, 256, 256),
        (128, 128, 512, 128), // ESP-IDF esp_littlefs defaults
        (16, 16, 64, 32),     // Zephyr defaults
    ];
    for (rs, ps, cache, la) in candidates {
        let cfg = FlashConfig {
            read_size: rs,
            prog_size: ps,
            cache_size: cache,
            lookahead_size: la,
            ..d
        };
        let mut total = NorStats::default();
        for r in block_on(amplification(cfg)) {
            total.reads += r.s.reads;
            total.read_bytes += r.s.read_bytes;
            total.progs += r.s.progs;
            total.prog_bytes += r.s.prog_bytes;
            total.erases += r.s.erases;
        }
        let fs = fresh(2048, cfg);
        block_on(populate(&fs, 200, 4 << 20));
        let mut dev = fs.unmount();
        dev.reset_stats();
        let fs = mount(dev, cfg);
        let m = stats(&fs);
        block_on(put(&fs, "/first-write", &data(300, 1), 300));
        let w = stats(&fs).since(&m);
        println!(
            "| {rs} | {ps} | {cache} | {la} | {} | {} | {} | {} | {} | {:.1} | {} | {:.1} | {:.1} |",
            2 * cache + la,
            total.prog_bytes,
            total.erases,
            total.reads,
            total.read_bytes,
            ms(&total) / 1000.0,
            m.reads,
            ms(&m),
            read_ms(&w),
        );
    }
}

fn main() {
    let cfg = FlashConfig::default();
    println!("# vfs flash backend metrics");
    println!("\nTime model: read 30 us/call + 0.05 us/byte; program 60 us/call + 2.7 us/byte; 4 KiB erase 45 ms.");
    mount_cost(cfg);
    directory_cost(cfg);
    heap(cfg);
    heap(FlashConfig {
        cache_size: 512,
        ..cfg
    });
    print_amplification(cfg);
    compare_configs();
}
