//! The embedding API as the protocol layer uses it: exec with streaming,
//! timeouts, cancellation and output caps; background jobs; the streaming
//! file operations (read, list, upload, download).

mod common;

use std::time::Instant as StdInstant;

use common::*;
use embassy_time::Duration;
use shell::{
    AbortReason, ByteSink, CancelToken, ContentKind, ExecOutcome, ExecRequest, IoResult, JobState,
    OnTimeout, ReadError, TextRange, Utf8Chunker,
};
use vfs::Error;

struct VecSink(Vec<u8>);

#[shell::async_trait(?Send)]
impl ByteSink for VecSink {
    async fn write_all(&mut self, data: &[u8]) -> IoResult<()> {
        self.0.extend_from_slice(data);
        Ok(())
    }
}

#[test]
fn session_state_persists() {
    let st = station();
    assert_eq!(st.s.cwd(), "/home");
    ok(
        &st.s,
        "mkdir -p proj && cd proj && X=1 && export Y=2 && f() { echo fn-$1; }",
    );
    assert_eq!(st.s.cwd(), "/home/proj");
    assert_eq!(
        ok(&st.s, "pwd; echo $X $Y; f a; sh -c 'echo [$X][$Y]'"),
        "/home/proj\n1 2\nfn-a\n[][2]\n"
    );
    let r = run(&st.s, "false");
    assert_eq!(r.code, 1);
    assert_eq!(ok(&st.s, "echo $?"), "1\n");
    assert_eq!(r.result.cwd, "/home/proj");
    // `exit` ends the command line, not the session.
    let r = run(&st.s, "echo a; exit 7; echo b");
    assert_eq!((r.code, r.out.as_str()), (7, "a\n"));
    assert_eq!(ok(&st.s, "echo still $X"), "still 1\n");
    // set -e does not leak a dead session either.
    assert_eq!(run(&st.s, "set -e; false; echo no").code, 1);
    assert_eq!(ok(&st.s, "set +e; false; echo yes"), "yes\n");
    // Session variables set by the embedder.
    st.s.set_env("SAND_AGENT", "1");
    assert_eq!(ok(&st.s, "sh -c 'echo $SAND_AGENT'"), "1\n");
}

#[test]
fn exec_cwd_env_stdin() {
    let st = station();
    let r = exec(
        &st.s,
        ExecRequest {
            command: "pwd; echo $A-$B; cat",
            cwd: Some("/tmp"),
            env: &[("A", "x"), ("B", "y z")],
            stdin: Some(b"from stdin\n"),
            ..Default::default()
        },
    );
    assert_eq!(r.out, "/tmp\nx-y z\nfrom stdin\n");
    assert_eq!(r.result.cwd, "/tmp");
    assert!(!r.result.cwd_missing);
    // The per-command environment is gone afterwards; the directory stays.
    assert_eq!(ok(&st.s, "echo [$A] $PWD $OLDPWD"), "[] /tmp /home\n");
    // Relative and empty directories.
    let r = exec(
        &st.s,
        ExecRequest {
            command: "pwd",
            cwd: Some(""),
            ..Default::default()
        },
    );
    assert_eq!(r.out, "/tmp\n");
    ok(&st.s, "mkdir -p /tmp/sub");
    let r = exec(
        &st.s,
        ExecRequest {
            command: "pwd",
            cwd: Some("sub"),
            ..Default::default()
        },
    );
    assert_eq!(r.out, "/tmp/sub\n");
    // A missing directory: run in the home directory, say so first.
    let r = exec(
        &st.s,
        ExecRequest {
            command: "pwd",
            cwd: Some("/nope/dir"),
            ..Default::default()
        },
    );
    assert_eq!(r.out, "/home\n");
    assert_eq!(
        r.err,
        "working directory /nope/dir does not exist on this machine; running in /home instead\n"
    );
    assert!(r.result.cwd_missing);
    assert_eq!(r.code, 0);
    // The current directory disappears between commands.
    ok(&st.s, "mkdir /tmp/gone && cd /tmp/gone && rm -rf /tmp/gone");
    assert_eq!(ok(&st.s, "pwd"), "/\n");
    // Without stdin, readers see end of input immediately.
    assert_eq!(
        ok(&st.s, "cat; wc -l; read x; echo \"[$x] $?\""),
        "0\n[] 1\n"
    );
}

#[test]
fn output_is_streamed_in_order_and_chunked() {
    let st = station();
    let mut cap = Capture::default();
    let res = block_on(st.s.exec(
        ExecRequest {
            command: "echo o1; echo e1 >&2; echo o2; echo e2 >&2; echo e3 >&2; echo o3",
            ..Default::default()
        },
        &mut cap,
    ));
    assert_eq!(res.outcome, ExecOutcome::Exited(0));
    // Consecutive chunks of one stream may be merged, the order never changes.
    let mut merged: Vec<(bool, String)> = Vec::new();
    for (e, d) in &cap.chunks {
        match merged.last_mut() {
            Some((le, s)) if le == e => s.push_str(&String::from_utf8_lossy(d)),
            _ => merged.push((*e, String::from_utf8_lossy(d).into_owned())),
        }
    }
    assert_eq!(
        merged,
        [
            (false, "o1\n".to_string()),
            (true, "e1\n".to_string()),
            (false, "o2\n".to_string()),
            (true, "e2\ne3\n".to_string()),
            (false, "o3\n".to_string())
        ]
    );
    // Large output arrives in chunks no larger than the limit.
    let mut cap = Capture::default();
    block_on(st.s.exec(
        ExecRequest {
            command: "seq 1 20000",
            ..Default::default()
        },
        &mut cap,
    ));
    assert_eq!(cap.out.len(), 108_894);
    assert!(cap.chunks.len() > 50);
    assert!(cap
        .chunks
        .iter()
        .all(|(_, d)| d.len() <= 1024 && !d.is_empty()));
    // Binary output passes through untouched; the helper makes text of it.
    let mut cap = Capture::default();
    block_on(st.s.exec(
        ExecRequest {
            command: "printf 'h\\xc3\\xa9llo \\xff\\xfe ok \\xe2\\x98\\x83'",
            ..Default::default()
        },
        &mut cap,
    ));
    assert_eq!(cap.out, b"h\xc3\xa9llo \xff\xfe ok \xe2\x98\x83");
    let mut text = String::new();
    let mut ch = Utf8Chunker::new();
    for b in &cap.out {
        ch.push(&[*b], &mut text);
    }
    ch.finish(&mut text);
    assert_eq!(text, "héllo \u{fffd}\u{fffd} ok ☃");
}

#[test]
fn output_caps() {
    let st = station();
    let r = exec(
        &st.s,
        ExecRequest {
            command: "seq 1 5000; seq 1 5000 >&2; echo end",
            max_stdout: Some(1000),
            max_stderr: Some(10),
            ..Default::default()
        },
    );
    assert_eq!(r.code, 0);
    assert_eq!(r.out.len(), 1000);
    assert_eq!(r.err.len(), 10);
    assert!(r.result.stdout_truncated && r.result.stderr_truncated);
    let r = exec(
        &st.s,
        ExecRequest {
            command: "echo short",
            max_stdout: Some(1000),
            ..Default::default()
        },
    );
    assert_eq!(r.out, "short\n");
    assert!(!r.result.stdout_truncated);
    // An endless producer under a cap still ends at its timeout.
    let r = exec(
        &st.s,
        ExecRequest {
            command: "yes",
            max_stdout: Some(64),
            timeout: Some(Duration::from_millis(50)),
            ..Default::default()
        },
    );
    assert_eq!(r.result.outcome, ExecOutcome::Aborted(AbortReason::Timeout));
    assert_eq!(r.out.len(), 64);
}

#[test]
fn timeouts_and_cancellation() {
    let st = station();
    // Soft timeout, cancel behaviour.
    let t = StdInstant::now();
    let r = exec(
        &st.s,
        ExecRequest {
            command: "echo start; sleep 30; echo never",
            timeout: Some(Duration::from_millis(60)),
            ..Default::default()
        },
    );
    assert_eq!(r.result.outcome, ExecOutcome::Aborted(AbortReason::Timeout));
    assert_eq!(r.out, "start\n");
    assert!(t.elapsed().as_millis() < 2000);
    assert!(r.result.elapsed >= Duration::from_millis(60));
    // The session is usable and the foreground slot is free again.
    assert_eq!(ok(&st.s, "echo next"), "next\n");
    // CPU-bound loops and non-blocking streams are interruptible too.
    for cmd in [
        "while true; do :; done",
        "while :; do x=$((x+1)); done",
        "cat /dev/zero > /dev/null",
        "yes | cat > /dev/null",
        "cat /dev/zero | sha256sum",
        "f() { f; }; while true; do true; done",
        "sleep 100 | sleep 100",
        "while true; do for i in $(seq 1 2000); do echo $i > /tmp/loop; done; done",
        "(while true; do echo x; done) | grep -c y",
        "find / -name '*' -exec true {} ';' ; while true; do find / > /dev/null; done",
    ] {
        let t = StdInstant::now();
        let r = exec(
            &st.s,
            ExecRequest {
                command: cmd,
                hard_timeout: Some(Duration::from_millis(40)),
                ..Default::default()
            },
        );
        assert_eq!(
            r.result.outcome,
            ExecOutcome::Aborted(AbortReason::Timeout),
            "{cmd}"
        );
        assert!(
            t.elapsed().as_millis() < 3000,
            "{cmd} took {:?}",
            t.elapsed()
        );
    }
    // The hard timeout wins over a background soft timeout.
    let r = exec(
        &st.s,
        ExecRequest {
            command: "sleep 30",
            timeout: Some(Duration::from_millis(500)),
            on_timeout: OnTimeout::Background,
            hard_timeout: Some(Duration::from_millis(30)),
            ..Default::default()
        },
    );
    assert_eq!(r.result.outcome, ExecOutcome::Aborted(AbortReason::Timeout));
    // Cancel token: from another future, mid-pipeline.
    let token = CancelToken::new();
    let mut cap = Capture::default();
    let run = st.s.exec(
        ExecRequest {
            command: "echo begin; yes | grep -c n",
            cancel: Some(&token),
            ..Default::default()
        },
        &mut cap,
    );
    let canceller = async {
        embassy_time::Timer::after(Duration::from_millis(30)).await;
        token.cancel();
    };
    let (res, ()) = block_on(embassy_futures::join::join(run, canceller));
    assert_eq!(res.outcome, ExecOutcome::Aborted(AbortReason::Cancelled));
    assert_eq!(cap.out, b"begin\n");
    // A token cancelled before the start: nothing runs.
    let r = exec(
        &st.s,
        ExecRequest {
            command: "echo never > /tmp/never",
            cancel: Some(&token),
            ..Default::default()
        },
    );
    assert_eq!(
        r.result.outcome,
        ExecOutcome::Aborted(AbortReason::Cancelled)
    );
    assert_ne!(run_code(&st, "test -e /tmp/never"), 0);
    // Cancel by dropping the future: open files are released, partial output is kept.
    {
        let mut cap = Capture::default();
        let fut = st.s.exec(
            ExecRequest {
                command:
                    "cd /home; while true; do echo data; sleep 0.001; done > big.txt; echo never",
                ..Default::default()
            },
            &mut cap,
        );
        let r = block_on(embassy_futures::select::select(
            fut,
            embassy_time::Timer::after(Duration::from_millis(30)),
        ));
        assert!(matches!(r, embassy_futures::select::Either::Second(())));
    }
    assert_eq!(st.root.open_handles(), 0);
    let n: u64 = ok(&st.s, "wc -c < /home/big.txt").trim().parse().unwrap();
    assert!(n > 0 && n.is_multiple_of(5), "{n}");
    assert_eq!(st.nodes.screen_holds(), 0);
    // A second exec waits for the first (one foreground command at a time).
    let mut c1 = Capture::default();
    let mut c2 = Capture::default();
    let a = st.s.exec(
        ExecRequest {
            command: "sleep 0.05; echo first >> /tmp/order",
            ..Default::default()
        },
        &mut c1,
    );
    let b = st.s.exec(
        ExecRequest {
            command: "echo second >> /tmp/order",
            ..Default::default()
        },
        &mut c2,
    );
    block_on(embassy_futures::join::join(a, b));
    assert_eq!(ok(&st.s, "cat /tmp/order"), "first\nsecond\n");
}

fn run_code(st: &Station, cmd: &str) -> i32 {
    run(&st.s, cmd).code
}

#[test]
fn background_jobs() {
    let st = station();
    // The protocol's background spawn.
    let job =
        block_on(st.s.spawn("echo hello; sleep 0.05; echo done; exit 3", Some("/tmp"))).unwrap();
    assert_eq!(job.id, 1000);
    assert_eq!(job.cwd, "/tmp");
    assert_eq!(job.log_path, "/tmp/terminals/1000.txt");
    assert_eq!(job.state, JobState::Running);
    // Jobs run while an exec is awaited...
    let log = ok(&st.s, "sleep 0.02; cat /tmp/terminals/1000.txt");
    assert!(log.starts_with("---\npid: 1000\ncwd: \"/tmp\"\ncommand: \"echo hello; sleep 0.05; echo done; exit 3\"\nstatus: running  \nstarted_at: 2026-12-09T01:22:33Z\n---\nhello\n"), "{log}");
    assert_eq!(
        ok(&st.s, "jobs | cut -c1-22; wait 1000; echo $?"),
        "[1]  1000 Running     \n3\n"
    );
    let log = ok(&st.s, "cat /tmp/terminals/1000.txt");
    assert!(log.contains("status: failed   \n"), "{log}");
    assert!(
        log.contains("---\nhello\ndone\n\n---\nexit_code: 3\nelapsed_ms: "),
        "{log}"
    );
    assert!(
        log.ends_with("ended_at: 2026-12-09T01:22:33Z\n---\n"),
        "{log}"
    );
    assert_eq!(st.s.job(1000).unwrap().state, JobState::Exited(3));
    // ...and with the dedicated driver when no exec is in flight.
    let job = block_on(st.s.spawn("sleep 0.03; echo bg > /tmp/bg.txt", None)).unwrap();
    let waited = block_on(embassy_futures::select::select(
        st.s.run_background(),
        st.s.wait_job(job.id),
    ));
    assert!(matches!(
        waited,
        embassy_futures::select::Either::Second(Some(JobState::Exited(0)))
    ));
    assert_eq!(ok(&st.s, "cat /tmp/bg.txt"), "bg\n");
    // The job ran with a copy of the session state.
    ok(&st.s, "cd /home; V=1");
    let job = block_on(st.s.spawn("cd /tmp; V=2; echo $V $PWD", None)).unwrap();
    ok(&st.s, &format!("wait {}", job.id));
    assert_eq!(ok(&st.s, "echo $V $PWD"), "1 /home\n");
    assert!(ok(&st.s, &format!("cat {}", job.log_path)).contains("\n2 /tmp\n"));
    // Kill.
    let job = block_on(st.s.spawn("while true; do echo tick; sleep 0.01; done", None)).unwrap();
    ok(&st.s, "sleep 0.05");
    assert!(st.s.kill(job.id));
    assert!(!st.s.kill(job.id) || st.s.job(job.id).unwrap().state == JobState::Running);
    ok(&st.s, "sleep 0.01");
    assert_eq!(st.s.job(job.id).unwrap().state, JobState::Killed);
    let log = ok(&st.s, &format!("cat {}", job.log_path));
    assert!(
        log.contains("status: aborted  \n") && log.contains("tick\n") && !log.contains("exit_code"),
        "{log}"
    );
    assert!(!st.s.kill(424242));
    // Errors of spawn are reported as text.
    assert!(block_on(st.s.spawn("echo 'oops", None))
        .unwrap_err()
        .contains("unterminated"));
    assert!(block_on(st.s.spawn("true", Some("/nope")))
        .unwrap_err()
        .contains("does not exist"));
    // `&` in a command line, `$!`, kill by pid and by job number, wait status.
    let r = run(
        &st.s,
        "sleep 30 & echo pid=$!; kill $!; wait $!; echo rc=$?",
    );
    assert!(
        r.out.starts_with("pid=10") && r.out.ends_with("rc=143\n"),
        "{}",
        r.out
    );
    let r = run(
        &st.s,
        "(sleep 0.01; echo side > /tmp/side) & wait; cat /tmp/side; jobs | grep -c Running",
    );
    assert_eq!(r.out, "side\n0\n");
    assert_eq!(run(&st.s, "kill 999").code, 1);
    // Redirected output of a background job goes where it was sent.
    ok(
        &st.s,
        "{ echo to-file; echo to-err >&2; } > /tmp/o.txt 2> /tmp/e.txt & wait",
    );
    assert_eq!(ok(&st.s, "cat /tmp/o.txt /tmp/e.txt"), "to-file\nto-err\n");
    // Too many jobs.
    for _ in 0..8 {
        block_on(st.s.spawn("sleep 30", None)).unwrap();
    }
    assert!(block_on(st.s.spawn("sleep 30", None))
        .unwrap_err()
        .contains("too many background jobs"));
    let r = run(&st.s, "sleep 30 &");
    assert!(r.err.contains("too many background jobs"), "{}", r.err);
    assert_eq!(ok(&st.s, "ps | grep -c 'sleep 30'"), "8\n");
    ok(&st.s, "pkill sleep; sleep 0.01");
    assert_eq!(
        st.s.jobs()
            .iter()
            .filter(|j| j.state == JobState::Running)
            .count(),
        0
    );
    // A job's log is capped.
    let job = block_on(st.s.spawn("yes 0123456789 | head -c 200000; echo END", None)).unwrap();
    ok(&st.s, &format!("wait {}", job.id));
    let size: usize = ok(&st.s, &format!("wc -c < {}", job.log_path))
        .trim()
        .parse()
        .unwrap();
    assert!((64 * 1024..66 * 1024 + 300).contains(&size), "{size}");
    assert_eq!(st.root.open_handles(), 0);
}

#[test]
fn soft_timeout_moves_the_command_to_the_background() {
    let st = station();
    let r = exec(
        &st.s,
        ExecRequest {
            command: "echo early; sleep 0.08; echo late; echo done > /tmp/finished",
            cwd: Some("/tmp"),
            timeout: Some(Duration::from_millis(30)),
            on_timeout: OnTimeout::Background,
            ..Default::default()
        },
    );
    let job = match &r.result.outcome {
        ExecOutcome::Backgrounded(j) => j.clone(),
        o => panic!("{o:?}"),
    };
    assert_eq!(r.out, "early\n");
    assert_eq!(job.state, JobState::Running);
    assert_eq!(
        job.command,
        "echo early; sleep 0.08; echo late; echo done > /tmp/finished"
    );
    // The foreground is free; the job finishes on its own and logs the rest.
    assert_eq!(
        ok(
            &st.s,
            &format!("echo free; wait {}; cat /tmp/finished", job.id)
        ),
        "free\ndone\n"
    );
    let log = ok(&st.s, &format!("cat {}", job.log_path));
    assert!(
        log.contains("\nlate\n") && log.contains("status: succeeded") && !log.contains("\nearly\n"),
        "{log}"
    );
    // A command that finishes in time is not backgrounded.
    let r = exec(
        &st.s,
        ExecRequest {
            command: "echo quick",
            timeout: Some(Duration::from_millis(500)),
            on_timeout: OnTimeout::Background,
            ..Default::default()
        },
    );
    assert_eq!((r.code, r.out.as_str()), (0, "quick\n"));
    // The hard timeout goes with the job into the background and ends it there.
    let r = exec(
        &st.s,
        ExecRequest {
            command: "sleep 30; echo never > /tmp/never",
            timeout: Some(Duration::from_millis(30)),
            on_timeout: OnTimeout::Background,
            hard_timeout: Some(Duration::from_millis(150)),
            ..Default::default()
        },
    );
    let job = match &r.result.outcome {
        ExecOutcome::Backgrounded(j) => j.clone(),
        o => panic!("{o:?}"),
    };
    let t = std::time::Instant::now();
    ok(&st.s, &format!("wait {}; true", job.id));
    assert!(t.elapsed().as_millis() < 3000, "{:?}", t.elapsed());
    assert_ne!(run_code(&st, "test -e /tmp/never"), 0);
    let log = ok(&st.s, &format!("cat {}", job.log_path));
    assert!(log.contains("status: aborted"), "{log}");
}

fn read_text(
    st: &Station,
    p: &str,
    range: TextRange,
) -> Result<(String, shell::TextInfo), ReadError> {
    let mut sink = VecSink(Vec::new());
    let info = block_on(st.s.read_text(p, range, &mut sink))?;
    Ok((String::from_utf8(sink.0).unwrap(), info))
}

#[test]
fn read_text_follows_the_protocol() {
    let st = station();
    ok(&st.s, "cd /home && printf 'line1\\nline2\\nline3\\nline4\\nline5\\n' > five.txt && printf 'a\\nb' > nonl.txt && : > empty.txt");
    // Whole file.
    let (text, info) = read_text(&st, "five.txt", TextRange::default()).unwrap();
    assert_eq!(text, "line1\nline2\nline3\nline4\nline5\n");
    assert_eq!(info.path, "/home/five.txt");
    assert_eq!((info.total_lines, info.file_size), (6, 30));
    assert!(!info.range_applied && !info.truncated);
    let r = |offset, limit| {
        read_text(
            &st,
            "/home/five.txt",
            TextRange {
                offset,
                limit,
                max_bytes: None,
            },
        )
        .unwrap()
    };
    // A ranged answer has no trailing newline unless it reaches the end.
    assert_eq!(r(Some(2), Some(2)).0, "line2\nline3");
    assert!(r(Some(2), Some(2)).1.range_applied);
    assert_eq!(r(Some(0), Some(1)).0, "line1");
    assert_eq!(r(Some(1), Some(1)).0, "line1");
    assert_eq!(r(None, Some(3)).0, "line1\nline2\nline3");
    assert_eq!(r(Some(4), None).0, "line4\nline5\n");
    assert_eq!(r(Some(4), Some(100)).0, "line4\nline5\n");
    assert_eq!(r(Some(5), Some(1)).0, "line5");
    assert_eq!(r(Some(5), Some(2)).0, "line5\n");
    assert_eq!(r(Some(6), Some(1)).0, "");
    assert_eq!(r(Some(-1), None).0, "");
    assert_eq!(r(Some(-2), None).0, "line5\n");
    assert_eq!(r(Some(-3), Some(1)).0, "line4");
    assert_eq!(r(Some(-100), Some(1)).0, "line1");
    // Past the end: empty, still a range.
    let (text, info) = r(Some(50), Some(5));
    assert_eq!(text, "");
    assert!(info.range_applied);
    assert_eq!(r(Some(1), Some(0)).0, "");
    // max_bytes cuts at a line boundary.
    let (text, info) = read_text(
        &st,
        "five.txt",
        TextRange {
            max_bytes: Some(14),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(text, "line1\nline2\n");
    assert!(info.truncated);
    let (text, info) = read_text(
        &st,
        "five.txt",
        TextRange {
            max_bytes: Some(30),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(text.len(), 30);
    assert!(!info.truncated);
    // No final newline, empty file.
    let (text, info) = read_text(&st, "nonl.txt", TextRange::default()).unwrap();
    assert_eq!(
        (text.as_str(), info.total_lines, info.file_size),
        ("a\nb", 2, 3)
    );
    assert_eq!(
        read_text(
            &st,
            "nonl.txt",
            TextRange {
                offset: Some(2),
                ..Default::default()
            }
        )
        .unwrap()
        .0,
        "b"
    );
    let (text, info) = read_text(&st, "empty.txt", TextRange::default()).unwrap();
    assert_eq!(
        (text.as_str(), info.total_lines, info.file_size),
        ("", 1, 0)
    );
    // Errors.
    assert_eq!(
        read_text(&st, "nope.txt", TextRange::default()).unwrap_err(),
        ReadError::NotFound
    );
    assert_eq!(
        read_text(&st, "nope/x.txt", TextRange::default()).unwrap_err(),
        ReadError::NotFound
    );
    assert_eq!(
        read_text(&st, "five.txt/x", TextRange::default()).unwrap_err(),
        ReadError::NotFound
    );
    assert_eq!(
        read_text(&st, "/home", TextRange::default()).unwrap_err(),
        ReadError::Invalid("Path is a directory, not a file")
    );
    ok(&st.s, "printf 'bin\\0ary' > bin.dat; printf '\\xff\\xfe\\xfd' > bad.dat; screenshot s.png >/dev/null");
    for f in [
        "bin.dat",
        "bad.dat",
        "s.png",
        "/dev/screen.png",
        "/dev/mic.wav",
        "/dev/zero",
    ] {
        assert_eq!(
            read_text(&st, f, TextRange::default()).unwrap_err(),
            ReadError::Invalid("File content is binary data, not text"),
            "{f}"
        );
    }
    assert_eq!(
        st.nodes.mic_starts(),
        0,
        "a text read must not start a recording"
    );
    // Proc files and ROM files read as text; UTF-8 is fine.
    st.nodes.set_proc("meminfo", "MemFree: 45 kB\nHeap: 9 kB\n");
    let (text, info) = read_text(
        &st,
        "/proc/meminfo",
        TextRange {
            offset: Some(2),
            limit: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!((text.as_str(), info.total_lines), ("Heap: 9 kB", 3));
    assert!(read_text(
        &st,
        "/README.md",
        TextRange {
            limit: Some(1),
            ..Default::default()
        }
    )
    .unwrap()
    .0
    .starts_with("# MicroStation"));
    ok(&st.s, "printf 'héllo ☃\\nпривет\\n' > u.txt");
    assert_eq!(
        read_text(
            &st,
            "u.txt",
            TextRange {
                offset: Some(2),
                limit: Some(1),
                ..Default::default()
            }
        )
        .unwrap()
        .0,
        "привет"
    );
    // A long line is streamed, not buffered whole.
    ok(&st.s, "head -c 100000 /dev/zero | tr '\\0' 'x' > long.txt; echo >> long.txt; echo tail >> long.txt");
    let (text, info) = read_text(&st, "long.txt", TextRange::default()).unwrap();
    assert_eq!((text.len(), info.total_lines), (100_006, 3));
    assert_eq!(
        read_text(
            &st,
            "long.txt",
            TextRange {
                offset: Some(2),
                limit: Some(1),
                ..Default::default()
            }
        )
        .unwrap()
        .0,
        "tail"
    );
    assert_eq!(st.root.open_handles(), 0);
}

#[test]
fn raw_reads_listing_upload_download() {
    let st = station();
    ok(
        &st.s,
        "cd /home && seq 1 1000 > nums.txt && mkdir -p d/e && echo x > d/f",
    );
    // read_file with offset and length.
    let mut sink = VecSink(Vec::new());
    assert_eq!(
        block_on(st.s.read_file("nums.txt", 0, None, &mut sink)).unwrap(),
        3893
    );
    assert_eq!(sink.0.len(), 3893);
    let mut sink = VecSink(Vec::new());
    assert_eq!(
        block_on(st.s.read_file("/home/nums.txt", 4, Some(6), &mut sink)).unwrap(),
        6
    );
    assert_eq!(sink.0, b"3\n4\n5\n");
    let mut sink = VecSink(Vec::new());
    assert_eq!(
        block_on(st.s.read_file("nums.txt", 3890, Some(100), &mut sink)).unwrap(),
        3
    );
    let mut sink = VecSink(Vec::new());
    assert_eq!(
        block_on(st.s.read_file("nums.txt", 99_999, None, &mut sink)).unwrap(),
        0
    );
    assert_eq!(
        block_on(st.s.read_file("nope", 0, None, &mut sink)).unwrap_err(),
        Error::NotFound
    );
    assert_eq!(
        block_on(st.s.read_file("d", 0, None, &mut sink)).unwrap_err(),
        Error::IsDir
    );
    // A screenshot through the raw read (this is how the model sees the screen).
    let mut sink = VecSink(Vec::new());
    let n = block_on(st.s.read_file("/dev/screen.png", 0, None, &mut sink)).unwrap();
    assert!(n > 1000 && sink.0.starts_with(b"\x89PNG"));
    // A device that cannot seek: the offset is skipped by reading.
    let mut part = VecSink(Vec::new());
    block_on(st.s.read_file("/dev/screen.png", 100, Some(50), &mut part)).unwrap();
    assert_eq!(part.0, &sink.0[100..150]);
    // probe.
    let kind = |p: &str| block_on(st.s.probe(p)).unwrap().kind;
    ok(&st.s, "screenshot /home/shot >/dev/null; printf '\\0\\1\\2' > /home/blob; rec /home/r.wav 0.1 >/dev/null; cp r.wav sound");
    assert_eq!(kind("nums.txt"), ContentKind::Text);
    assert_eq!(kind("/dev/screen.png"), ContentKind::Image("image/png"));
    assert_eq!(kind("/dev/screen.bmp"), ContentKind::Image("image/bmp"));
    assert_eq!(kind("shot"), ContentKind::Image("image/png"));
    assert_eq!(kind("sound"), ContentKind::Audio("audio/wav"));
    assert_eq!(kind("blob"), ContentKind::Binary);
    assert_eq!(kind("/dev/zero"), ContentKind::Binary);
    assert_eq!(kind("/proc/meminfo"), ContentKind::Text);
    assert_eq!(block_on(st.s.probe("d")).unwrap_err(), Error::IsDir);
    // list_dir streams names with metadata; mount points show up.
    let list = |p: &str| -> Vec<(String, bool, u64)> {
        block_on(async {
            let mut l = st.s.list_dir(p).await.unwrap();
            let mut v = Vec::new();
            while let Some(e) = l.next().await.unwrap() {
                v.push((e.name, e.meta.is_dir(), e.meta.size));
            }
            v.sort();
            v
        })
    };
    assert_eq!(
        list("d"),
        [("e".to_string(), true, 0), ("f".to_string(), false, 2)]
    );
    let root: Vec<String> = list("/").into_iter().map(|e| e.0).collect();
    assert_eq!(
        root,
        [
            "API.md",
            "README.md",
            "apps",
            "dev",
            "etc",
            "home",
            "proc",
            "tmp"
        ]
    );
    assert!(list("/dev").iter().any(|e| e.0 == "screen.png"));
    assert_eq!(block_on(st.s.list_dir("nope")).err(), Some(Error::NotFound));
    assert_eq!(
        block_on(st.s.list_dir("nums.txt")).err(),
        Some(Error::NotDir)
    );
    assert_eq!(block_on(st.s.stat("d/f")).unwrap().0, "/home/d/f");

    // Upload: atomic replace through a temporary file, parents created.
    ok(&st.s, "echo old > /home/up.txt");
    block_on(async {
        let mut w = st.s.write_file("up.txt").await.unwrap();
        assert_eq!(w.path, "/home/up.txt");
        w.write(b"new ").await.unwrap();
        // Not visible before the commit.
        let mut sink = VecSink(Vec::new());
        st.s.read_file("up.txt", 0, None, &mut sink).await.unwrap();
        assert_eq!(sink.0, b"old\n");
        w.write(b"content").await.unwrap();
        assert_eq!(w.written(), 11);
        w.commit().await.unwrap();
        let mut w =
            st.s.write_file("/home/new/deep/dir/file.bin")
                .await
                .unwrap();
        for _ in 0..100 {
            w.write(&[7u8; 1000]).await.unwrap();
        }
        w.commit().await.unwrap();
        // An empty upload creates an empty file.
        st.s.write_file("zero.txt")
            .await
            .unwrap()
            .commit()
            .await
            .unwrap();
        // Abort and drop leave the old content.
        let mut w = st.s.write_file("up.txt").await.unwrap();
        w.write(b"garbage").await.unwrap();
        w.abort().await;
        let mut w = st.s.write_file("up.txt").await.unwrap();
        w.write(b"garbage").await.unwrap();
        drop(w);
        assert_eq!(st.s.write_file("d").await.err(), Some(Error::IsDir));
        assert_eq!(
            st.s.write_file("nums.txt/x").await.err(),
            Some(Error::NotDir)
        );
    });
    assert_eq!(
        ok(
            &st.s,
            "cat up.txt; wc -c < new/deep/dir/file.bin; wc -c < zero.txt"
        ),
        "new content100000\n0\n"
    );
    assert_eq!(
        ok(&st.s, "ls -A /home | grep -c 'upload~'"),
        "1\n",
        "only the dropped upload leaves a temp file"
    );
    // The leftover is reused and removed by the next upload of that file.
    block_on(async {
        let mut w = st.s.write_file("up.txt").await.unwrap();
        w.write(b"v3").await.unwrap();
        w.commit().await.unwrap();
    });
    assert_eq!(
        ok(&st.s, "cat up.txt; ls -A /home | grep -c 'upload~' || true"),
        "v30\n"
    );
    // Uploading to a device file writes it directly: a WAV upload plays.
    let wav = block_on(async {
        let mut sink = VecSink(Vec::new());
        st.s.read_file("/home/r.wav", 0, None, &mut sink)
            .await
            .unwrap();
        sink.0
    });
    block_on(async {
        let mut w = st.s.write_file("/dev/speaker").await.unwrap();
        for c in wav.chunks(333) {
            w.write(c).await.unwrap();
        }
        w.commit().await.unwrap();
    });
    assert_eq!(st.nodes.playbacks().len(), 1);
    // A full filesystem fails the upload and keeps the old file.
    let err = block_on(async {
        let mut w = st.s.write_file("/tmp/huge.bin").await.unwrap();
        let mut r = Ok(());
        for _ in 0..2000 {
            r = w.write(&[1u8; 1000]).await;
            if r.is_err() {
                break;
            }
        }
        w.abort().await;
        r
    });
    assert_eq!(err, Err(Error::NoSpace));
    assert_eq!(ok(&st.s, "ls -A /tmp | grep -c huge || true"), "0\n");

    // Download: a streaming source with the size known up front for regular files.
    block_on(async {
        let mut d =
            st.s.open_for_download("new/deep/dir/file.bin")
                .await
                .unwrap();
        assert_eq!(
            (d.path.as_str(), d.meta.size),
            ("/home/new/deep/dir/file.bin", 100_000)
        );
        let mut total = 0;
        let mut buf = [0u8; 4096];
        loop {
            let n = d.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            assert!(buf[..n].iter().all(|b| *b == 7));
            total += n;
        }
        assert_eq!(total, 100_000);
        d.close().await.unwrap();
        assert_eq!(
            st.s.open_for_download("nope").await.err(),
            Some(Error::NotFound)
        );
        assert_eq!(
            st.s.open_for_download("/home").await.err(),
            Some(Error::IsDir)
        );
        // Dropping a download releases the file.
        let d = st.s.open_for_download("up.txt").await.unwrap();
        drop(d);
    });
    assert_eq!(st.root.open_handles(), 0);
}
