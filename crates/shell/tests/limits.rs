//! Memory behaviour: commands stream, so their heap use must stay small and
//! independent of the amount of data, and nothing may leak. Measured with a
//! counting global allocator (64-bit host: pointers and `Vec` headers are
//! twice the size they have on the ESP32, so the device numbers are lower).

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use common::*;
use embassy_time::Duration;
use shell::ExecRequest;

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static LARGEST: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            let live = LIVE.fetch_add(l.size(), Ordering::Relaxed) + l.size();
            PEAK.fetch_max(live, Ordering::Relaxed);
            LARGEST.fetch_max(l.size(), Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        LIVE.fetch_sub(l.size(), Ordering::Relaxed);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, l, new) };
        if !q.is_null() {
            if new >= l.size() {
                let live = LIVE.fetch_add(new - l.size(), Ordering::Relaxed) + new - l.size();
                PEAK.fetch_max(live, Ordering::Relaxed);
                LARGEST.fetch_max(new, Ordering::Relaxed);
            } else {
                LIVE.fetch_sub(l.size() - new, Ordering::Relaxed);
            }
        }
        q
    }
}

#[global_allocator]
static A: Counting = Counting;

/// The allocator counters are process-wide: one measuring test at a time.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// A sink that counts without storing, so the measurement sees the shell only.
#[derive(Default)]
struct CountSink {
    out: usize,
    err: usize,
    tail: Vec<u8>,
}

#[shell::async_trait(?Send)]
impl shell::OutputSink for CountSink {
    async fn stdout(&mut self, d: &[u8]) {
        self.out += d.len();
        self.tail.clear();
        self.tail
            .extend_from_slice(&d[d.len().saturating_sub(32)..]);
    }
    async fn stderr(&mut self, d: &[u8]) {
        self.err += d.len();
    }
}

struct Measure {
    peak: usize,
    largest: usize,
    leaked: isize,
    out: usize,
    code: i32,
    tail: String,
}

/// Run a command and report the heap high-water mark above the level
/// before it, the largest single allocation, and what stayed allocated.
fn measure(st: &Station, command: &str) -> Measure {
    let mut sink = CountSink::default();
    sink.tail.reserve(64);
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    LARGEST.store(0, Ordering::Relaxed);
    let res = block_on(st.s.exec(
        ExecRequest {
            command,
            timeout: Some(Duration::from_secs(120)),
            ..Default::default()
        },
        &mut sink,
    ));
    let peak = PEAK.load(Ordering::Relaxed) - before;
    let after = LIVE.load(Ordering::Relaxed);
    let code = match res.outcome {
        shell::ExecOutcome::Exited(c) => c,
        _ => -1,
    };
    Measure {
        peak,
        largest: LARGEST.load(Ordering::Relaxed),
        leaked: after as isize - before as isize,
        out: sink.out,
        code,
        tail: String::from_utf8_lossy(&sink.tail).trim().to_string(),
    }
}

#[test]
fn heap_use_of_commands() {
    let _serial = serial();
    let st = station();
    // Warm up: first use allocates session-lifetime things (variables, the
    // time driver's queue, ...).
    for _ in 0..3 {
        measure(
            &st,
            "echo warm | cat > /dev/null; ls / > /dev/null; x=$(echo y); sleep 0.001; true & wait",
        );
    }
    measure(&st, "seq 1 4000 > /home/nums.txt; head -c 300000 /dev/zero | tr '\\0' 'a' > /home/big.bin; mkdir -p /home/tree/a/b; for i in 1 2 3 4 5 6 7 8 9; do echo \"file $i station\" > /home/tree/a/f$i.txt; done");

    println!(
        "{:<62} {:>8} {:>8} {:>7}  result",
        "command", "peak B", "largest", "leaked"
    );
    // (command, bound on the peak in bytes, expected end of stdout)
    let cases: &[(&str, usize, &str)] = &[
        ("true", 6_000, ""),
        ("echo hello", 6_000, "hello"),
        ("pwd && whoami", 7_000, "root"),
        ("x=5; echo $((x*2)) ${x:-d} \"$(echo sub)\"", 13_000, "10 5 sub"),
        ("ls -la /", 10_000, ""),
        ("cat /README.md", 10_000, ""),
        ("cat /README.md | head -3", 16_000, ""),
        ("grep -rn station / | wc -l", 28_000, ""),
        ("find / -name '*.txt' | sort | head -3", 25_000, ""),
        ("cat <<'EOF' > /tmp/f.txt\nline one\nline two\nEOF\nwc -l < /tmp/f.txt", 9_000, "2"),
        ("for i in 1 2 3 4 5; do if [ $i -gt 2 ]; then echo $i; fi; done | tail -1", 25_000, "5"),
        ("sed -n '10,20p' /home/nums.txt | cut -c1 | sort -u | tr '\\n' ' '", 33_000, "1 2"),
        ("python3 x.py", 7_000, ""),
        ("screenshot /tmp/s.png", 14_000, ""),
        ("date; uname -a; df -h; help", 12_000, ""),
        // Large data through pipelines: the peak must not follow the data size.
        ("seq 1 200000 | grep 7 | wc -l", 27_000, "81902"),
        ("seq 1 200000 | sed 's/1/x/g' | tail -n 2 | head -1", 38_000, "x99999"),
        ("head -c 4000000 /dev/zero | sha256sum | cut -c1-16", 23_000, "8dbe5f139fd946d4"),
        ("head -c 3000000 /dev/zero | base64 | wc -c", 27_000, "4052632"),
        ("head -c 3000000 /dev/zero | tr '\\0' 'x' | wc -c", 25_000, "3000000"),
        #[cfg(feature = "extra")]
        ("cat /dev/zero | head -c 5000000 | md5sum | cut -c1-8", 30_000, "8649ae5a"),
        ("yes | head -n 300000 | uniq -c", 23_000, "300000 y"),
        #[cfg(feature = "extra")]
        ("seq 1 100000 | xxd | wc -l", 23_000, "36806"),
        ("wc -c /home/big.bin; sha256sum /home/big.bin | wc -c; hexdump -C /home/big.bin | wc -l", 17_000, "3"),
        ("cat /home/big.bin /home/big.bin /home/big.bin | grep -c a", 30_000, ""),
        #[cfg(feature = "extra")]
        ("cat /dev/screen.raw | wc -c; cat /dev/screen.bmp | md5sum | wc -c", 23_000, "36"),
        ("seq 1 300000 | while read n; do :; done; echo ok", 22_000, "ok"),
        ("i=0; while [ $i -lt 3000 ]; do i=$((i+1)); done; echo $i", 13_000, "3000"),
    ];
    let mut worst = 0;
    let mut total_out = 0;
    for (cmd, bound, tail) in cases {
        let m = measure(&st, cmd);
        total_out += m.out;
        println!(
            "{:<62} {:>8} {:>8} {:>7}  {} {}",
            cmd.replace('\n', "\\n")
                .chars()
                .take(62)
                .collect::<String>(),
            m.peak,
            m.largest,
            m.leaked,
            m.code,
            m.tail
        );
        if std::env::var("LIMITS_REPORT_ONLY").is_err() {
            assert!(m.peak <= *bound, "{cmd}: peak {} > {bound}", m.peak);
            assert!(
                m.tail.ends_with(tail),
                "{cmd}: output ends with {:?}",
                m.tail
            );
            // Commands that create a file on the RAM disk keep that much.
            let allowed = if cmd.contains('>') || cmd.contains("screenshot") {
                4096
            } else {
                512
            };
            assert!(
                m.leaked.abs() < allowed,
                "{cmd}: {} bytes stayed allocated",
                m.leaked
            );
        }
        worst = worst.max(m.peak);
    }
    println!("worst streaming peak: {worst} bytes ({total_out} bytes of output delivered)");

    // Commands that write to the RAM filesystem: the growth of the
    // filesystem is the file, the rest is small.
    for (cmd, file_bytes, bound) in [
        ("cp /home/big.bin /tmp/copy.bin", 300_000usize, 16_000usize),
        ("head -c 200000 /dev/zero > /tmp/z.bin", 200_000, 12_000),
        #[cfg(feature = "extra")]
        ("seq 1 20000 | tee /tmp/t.txt | wc -l", 108_894, 14_000),
    ] {
        let m = measure(&st, cmd);
        let slack = file_bytes / 1024 * 40 + 4096; // chunk bookkeeping of MemFs
        println!(
            "{:<62} {:>8} (file {file_bytes})",
            cmd,
            m.peak.saturating_sub(file_bytes)
        );
        assert!(
            m.peak <= file_bytes + slack + bound,
            "{cmd}: peak {}",
            m.peak
        );
    }
    measure(&st, "rm /tmp/copy.bin /tmp/z.bin /tmp/t.txt");

    // Commands that must hold their input: bounded by the configured limit
    // and refused beyond it.
    let m = measure(&st, "sort -n /home/nums.txt | tail -1");
    println!(
        "{:<62} {:>8}",
        "sort -n nums.txt (18.9 KB, 4000 lines)", m.peak
    );
    assert!(
        m.peak < 130_000 && m.tail == "4000",
        "{} {}",
        m.peak,
        m.tail
    );
    let m = measure(&st, "seq 1 200000 | sort | wc -l");
    println!(
        "{:<62} {:>8}  refused: exit {}",
        "seq 1 200000 | sort (1.3 MB, over the limit)", m.peak, m.code
    );
    assert!(m.peak < 600_000, "{}", m.peak);
    assert!(m.tail == "0");
    let m = measure(
        &st,
        "big=$(head -c 100000 /dev/zero | tr '\\0' 'a'); echo ${#big}",
    );
    println!(
        "{:<62} {:>8}  refused: exit {}",
        "x=$(100 KB) (over the capture limit)", m.peak, m.code
    );
    assert_eq!(m.tail, "0");
    assert!(m.peak < 140_000);

    // Nothing accumulates over many commands.
    let before = LIVE.load(Ordering::Relaxed);
    for i in 0..300 {
        let m = measure(&st, "echo a | grep a | wc -l; ls /home > /dev/null; f() { echo $1; }; f x; [ -f /README.md ] && cat /README.md | sha256sum");
        assert_eq!(m.code, 0, "iteration {i}");
    }
    let after = LIVE.load(Ordering::Relaxed);
    println!(
        "live heap after 300 command lines: {:+} bytes",
        after as isize - before as isize
    );
    assert!((after as isize - before as isize).abs() < 2048);
    assert_eq!(st.root.open_handles(), 0);
}

#[test]
fn memory_bombs_are_refused() {
    let _serial = serial();
    let st = station();
    measure(&st, "true");
    // Exponential variable growth stops at the variable limit.
    let m = measure(
        &st,
        "x=0123456789abcdef; i=0; while [ $i -lt 40 ]; do x=$x$x; i=$((i+1)); done; echo ${#x}",
    );
    println!("x=$x$x loop: peak {} B", m.peak);
    assert_eq!(m.tail, "65536");
    assert!(m.peak < 300_000, "{}", m.peak);
    let r = run(&st.s, "y=$x$x$x");
    assert_eq!(r.code, 1);
    assert!(r.err.contains("exceeds"), "{}", r.err);
    // A word built from many large pieces.
    let r = run(&st.s, &format!("echo {} | wc -c", "$x".repeat(50)));
    assert!(
        r.err.contains("word expansion exceeds 65536 bytes"),
        "{}",
        r.err
    );
    let r = run(&st.s, "x+=$x; x+=$x; echo ${#x}");
    assert!(r.err.contains("exceeds the variable limit"), "{}", r.err);
    // Pipelines are limited in length.
    let r = run(&st.s, &format!("echo a{}", " | cat".repeat(7)));
    assert_eq!((r.code, r.out.as_str()), (0, "a\n"));
    let r = run(&st.s, &format!("echo a{}", " | cat".repeat(8)));
    assert_eq!(r.code, 2);
    assert!(r.err.contains("too long (limit 8)"), "{}", r.err);
    // Huge brace ranges, glob lists and argument lists are bounded.
    if cfg!(feature = "extra") {
        let m = measure(
            &st,
            "echo {1..100000} | wc -c; echo {1..50}{1..50}{1..50} | wc -w",
        );
        assert!(m.peak < 400_000, "{}", m.peak);
    }
    let m = measure(
        &st,
        "printf '%099999d' 1 | wc -c; printf '%*s' 99999999 x | wc -c",
    );
    assert!(m.peak < 60_000, "{}", m.peak);
    // Background jobs are limited in number, their logs in size (see session_api).
    let m = measure(
        &st,
        "for i in $(seq 1 40); do sleep 5 & done 2>/dev/null; jobs | wc -l; pkill sleep",
    );
    assert_eq!(m.tail, "8");
    assert!(m.peak < 120_000, "{}", m.peak);
}

#[test]
fn deep_and_long_scripts_fit_a_small_stack() {
    let _serial = serial();
    // The shell runs on a task stack; recursion depth is bounded by the
    // parser's and interpreter's nesting limits (`Limits::max_depth`,
    // `parse::MAX_NEST`). Measured on the 64-bit host in release mode:
    // about 1.9 KB per nested compound command, 60 KB at the default depth
    // limit. Debug builds need many times more, hence the two sizes.
    let handle = std::thread::Builder::new()
        .stack_size(if cfg!(debug_assertions) { 4096 } else { 96 } * 1024)
        .spawn(|| {
            let st = station();
            // Typical commands.
            for cmd in [
                "echo hi | cat | cat | cat | wc -l",
                "for i in 1 2; do for j in 1 2; do if true; then case $i in 1) echo $(echo $(echo $i$j));; *) :;; esac; fi; done; done",
                "f() { if [ $1 -gt 0 ]; then f $(($1-1)); else echo bottom; fi; }; f 5",
                #[cfg(feature = "extra")]
                "find / -type f | xargs -n 3 wc -c | tail -1",
            ] {
                let r = run(&st.s, cmd);
                assert_eq!(r.code, 0, "{cmd}: {}", r.err);
            }
            // Pathological nesting is refused, not overflowed.
            let deep = "( ".repeat(200) + "echo x" + &" )".repeat(200);
            let r = run(&st.s, &deep);
            assert_eq!(r.code, 2);
            assert!(r.err.contains("nested too deeply"), "{}", r.err);
            let deep = "(".repeat(200) + "1" + &")".repeat(200);
            let r = run(&st.s, &deep);
            assert_eq!(r.code, 1);
            assert!(r.err.contains("too deeply nested"), "{}", r.err);
            let r = run(&st.s, "f() { f; }; f");
            assert_ne!(r.code, 0);
            assert!(r.err.contains("nested too deeply"), "{}", r.err);
            let r = run(&st.s, "echo 'eval \"$(cat /tmp/self.sh)\"' > /tmp/self.sh; sh /tmp/self.sh");
            assert!(r.err.contains("nested too deeply"), "{}", r.err);
            let deep = "$(".repeat(60) + "echo x" + &")".repeat(60);
            let r = run(&st.s, &format!("echo {deep}"));
            assert_eq!(r.code, 2, "{}", r.err);
            let r = run(&st.s, &format!("echo $(({}1{}))", "(".repeat(300), ")".repeat(300)));
            assert_ne!(r.code, 0);
            let r = run(&st.s, &format!("echo x | grep -E '{}a{}'", "(".repeat(300), ")".repeat(300)));
            assert_eq!(r.code, 2, "{}", r.err);
            let r = run(&st.s, &format!("[ {} x = x {} ]", "\\( ".repeat(100), " \\)".repeat(100)));
            assert_eq!(r.code, 2, "{}", r.err);
            let r = run(&st.s, &format!("find / {} -name x {}", "\\( ".repeat(100), " \\)".repeat(100)));
            assert_ne!(r.code, 0);
            let deep = "${a:-".repeat(100) + "x" + &"}".repeat(100);
            let r = run(&st.s, &format!("echo {deep}"));
            assert_eq!(r.code, 2, "{}", r.err);
            assert!(r.err.contains("nested too deeply"), "{}", r.err);
            let r = run(&st.s, &format!("echo x | grep 'a{}'", "*".repeat(5000)));
            assert_eq!(r.code, 2, "{}", r.err);
            let r = run(&st.s, &format!("echo x | sed -E 's/{}//'", "(a{200}){200}"));
            assert_ne!(r.code, 0);
            // A word with many brace groups does not recurse without bound.
            let r = run(&st.s, &format!("echo {} | wc -c", "{a,b}".repeat(300)));
            assert_eq!(r.code, 0, "{}", r.err);
            let r = run(&st.s, &format!("find / -name a{}", " -o -name b".repeat(200)));
            assert_ne!(r.code, 0);
            assert!(r.err.contains("too complex"), "{}", r.err);
            // The session still works.
            assert_eq!(ok(&st.s, "echo alive"), "alive\n");
        })
        .unwrap();
    handle.join().unwrap();
}

#[test]
#[ignore]
fn leak_probe() {
    let _serial = serial();
    let st = station();
    for _ in 0..3 {
        measure(
            &st,
            "echo warm | cat > /dev/null; ls / > /dev/null; x=$(echo y); sleep 0.001; true & wait",
        );
    }
    let cmds = [
        "true",
        "echo a | grep a | wc -l",
        "ls /home > /dev/null",
        "f() { echo $1; }; f x",
        "[ -f /README.md ] && cat /README.md | sha256sum",
        "x=$(echo y)",
        "cd /tmp; cd /home",
        "sleep 0.001",
        "true & wait",
        "cat /nope",
    ];
    for cmd in cmds {
        let before = LIVE.load(Ordering::Relaxed);
        let mut marks = Vec::new();
        for i in 0..400 {
            measure(&st, cmd);
            if i % 100 == 99 {
                marks.push(LIVE.load(Ordering::Relaxed) as isize - before as isize);
            }
        }
        println!("LEAK {cmd:50} {marks:?}");
    }
}
