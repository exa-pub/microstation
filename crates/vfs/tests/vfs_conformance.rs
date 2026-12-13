//! Backend conformance suite: every case runs against `MemFs` and (with the
//! `flash` feature) against `FlashFs<RamNor>` and checks the `FileSystem` contract (see the trait's
//! doc comment) plus the behaviour both backends share beyond it.
//!
//! After every case the harness checks that no handle leaked and, for the
//! flash backend, that the simulated NOR saw no illegal access and that the
//! tree read back after unmount + mount is identical.

#[path = "flash_common/mod.rs"]
mod common;

use std::rc::Rc;

use common::*;
use futures_executor::block_on;
#[cfg(feature = "flash")]
use vfs::flashfs::FlashConfig;
use vfs::{Error, Fh, FileSystem, FileType, MemFs, OpenFlags, SeekFrom};

const RD: OpenFlags = OpenFlags::READ;
const WR: OpenFlags = OpenFlags::WRITE;
const RW: OpenFlags = OpenFlags(1 | 2);
const NEW: OpenFlags = OpenFlags::CREATE_TRUNC;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Mem,
    #[cfg_attr(not(feature = "flash"), allow(dead_code))]
    Flash,
}

struct Env {
    fs: Rc<dyn FileSystem>,
    kind: Kind,
    clock: Rc<TestClock>,
    mem: Option<Rc<MemFs>>,
    #[cfg(feature = "flash")]
    flash: Option<Rc<Flash>>,
}

const CAPACITY: usize = 1 << 20;

fn mem_env() -> Env {
    let clock = TestClock::new(1_700_000_000);
    let mem = Rc::new(MemFs::with_clock(CAPACITY, clock.clone()));
    Env {
        fs: mem.clone(),
        kind: Kind::Mem,
        clock,
        mem: Some(mem),
        #[cfg(feature = "flash")]
        flash: None,
    }
}

#[cfg(feature = "flash")]
fn flash_env() -> Env {
    let clock = TestClock::new(1_700_000_000);
    let flash = Rc::new(new_flash(
        4096,
        (CAPACITY / 4096) as u32,
        FlashConfig::default(),
        clock.clone(),
    ));
    Env {
        fs: flash.clone(),
        kind: Kind::Flash,
        clock,
        mem: None,
        flash: Some(flash),
    }
}

impl Env {
    fn handles(&self) -> usize {
        #[cfg(feature = "flash")]
        if let Some(f) = &self.flash {
            return f.open_handles();
        }
        self.mem.as_ref().map_or(0, |m| m.open_handles())
    }

    async fn finish(self) {
        assert_eq!(self.handles(), 0, "handle leak");
        #[cfg(feature = "flash")]
        if let Some(flash) = self.flash {
            assert_eq!(flash.open_files(), 0, "open file leak");
            let before = snapshot(&*self.fs).await.expect("snapshot");
            drop(self.fs);
            let flash = Rc::try_unwrap(flash).ok().expect("sole owner");
            let dev = flash.unmount();
            assert_clean(&dev);
            let again = mount(dev, FlashConfig::default(), self.clock);
            let after = snapshot(&again).await.expect("snapshot after remount");
            assert!(
                before == after,
                "tree changed by remount:\n{}",
                diff(&before, &after)
            );
            assert_clean(&again.unmount());
        }
    }
}

macro_rules! suite {
    ($($case:ident),* $(,)?) => {
        mod memfs {
            $(
                #[test]
                fn $case() {
                    super::block_on(async {
                        let env = super::mem_env();
                        super::$case(&env).await;
                        env.finish().await;
                    });
                }
            )*
        }
        #[cfg(feature = "flash")]
        mod flashfs {
            $(
                #[test]
                fn $case() {
                    super::block_on(async {
                        let env = super::flash_env();
                        super::$case(&env).await;
                        env.finish().await;
                    });
                }
            )*
        }
    };
}

suite!(
    open_errors,
    open_flags,
    read_write_basic,
    seek_semantics,
    truncate_semantics,
    sparse_zero_fill,
    overwrite_in_place,
    append_log,
    readdir_basic,
    readdir_many,
    readdir_during_changes,
    mkdir_remove,
    rename_matrix,
    rename_replace_is_clean,
    rename_directory_trees,
    names_255_and_256,
    utf8_and_odd_names,
    deep_directories,
    weird_paths,
    out_of_space_and_recovery,
    two_readers,
    reader_and_writer,
    interleaved_writers,
    two_writers_same_file,
    stale_and_bad_handles,
    too_many_open,
    handles_are_released,
    remove_or_rename_open_file,
    removed_directory_handle,
    rename_directory_with_open_file,
    statvfs_sanity,
    large_file_streamed,
    modification_times,
    sync_and_fstat,
    huge_offsets,
    many_small_files,
);

async fn open_errors(env: &Env) {
    let fs = &*env.fs;
    fs.mkdir("/dir").await.unwrap();
    put(fs, "/file", b"x").await.unwrap();

    // Directories cannot be opened as files, files not as directories.
    assert_eq!(fs.open("/dir", RD).await, Err(Error::IsDir));
    assert_eq!(fs.open("/dir", NEW).await, Err(Error::IsDir));
    assert_eq!(fs.open("/", RD).await, Err(Error::IsDir));
    assert_eq!(fs.opendir("/file").await, Err(Error::NotDir));

    // Missing things.
    assert_eq!(fs.open("/nope", RD).await, Err(Error::NotFound));
    assert_eq!(fs.open("/nope", WR).await, Err(Error::NotFound));
    assert_eq!(fs.opendir("/nope").await, Err(Error::NotFound));
    assert_eq!(fs.stat("/nope").await, Err(Error::NotFound));
    assert_eq!(fs.remove("/nope").await, Err(Error::NotFound));
    assert_eq!(fs.rename("/nope", "/x").await, Err(Error::NotFound));

    // Missing parents.
    assert_eq!(fs.open("/nope/f", NEW).await, Err(Error::NotFound));
    assert_eq!(fs.open("/nope/f", RD).await, Err(Error::NotFound));
    assert_eq!(fs.mkdir("/nope/d").await, Err(Error::NotFound));
    assert_eq!(fs.stat("/nope/f").await, Err(Error::NotFound));
    assert_eq!(fs.opendir("/dir/nope/d").await, Err(Error::NotFound));
    assert_eq!(fs.rename("/file", "/nope/f").await, Err(Error::NotFound));

    // A file used as a directory.
    assert_eq!(fs.open("/file/f", NEW).await, Err(Error::NotDir));
    assert_eq!(fs.open("/file/f", RD).await, Err(Error::NotDir));
    assert_eq!(fs.mkdir("/file/d").await, Err(Error::NotDir));
    assert_eq!(fs.stat("/file/f").await, Err(Error::NotDir));
    assert_eq!(fs.opendir("/file/d").await, Err(Error::NotDir));
    assert_eq!(fs.remove("/file/f").await, Err(Error::NotDir));
    assert_eq!(fs.rename("/dir", "/file/d").await, Err(Error::NotDir));

    // Nothing was created by the failed attempts.
    assert_eq!(ls(fs, "/").await.unwrap(), ["dir/", "file"]);
    assert_eq!(ls(fs, "/dir").await.unwrap(), [] as [&str; 0]);
}

async fn open_flags(env: &Env) {
    let fs = &*env.fs;

    // CREATE creates, and only CREATE.
    assert_eq!(fs.open("/a", RW).await, Err(Error::NotFound));
    let fh = fs.open("/a", RW | OpenFlags::CREATE).await.unwrap();
    assert_eq!(fs.fstat(fh).await.unwrap().size, 0);
    write_all(fs, fh, b"0123456789").await.unwrap();
    fs.close(fh).await.unwrap();

    // CREATE on an existing file keeps the content.
    let fh = fs.open("/a", RW | OpenFlags::CREATE).await.unwrap();
    assert_eq!(fs.fstat(fh).await.unwrap().size, 10);
    fs.close(fh).await.unwrap();

    // EXCL.
    assert_eq!(
        fs.open("/a", WR | OpenFlags::CREATE | OpenFlags::EXCL)
            .await,
        Err(Error::Exists)
    );
    let fh = fs
        .open("/b", WR | OpenFlags::CREATE | OpenFlags::EXCL)
        .await
        .unwrap();
    fs.close(fh).await.unwrap();
    assert_eq!(fs.stat("/b").await.unwrap().size, 0);
    // EXCL without CREATE means nothing.
    let fh = fs.open("/a", RD | OpenFlags::EXCL).await.unwrap();
    fs.close(fh).await.unwrap();
    // EXCL on a directory name.
    fs.mkdir("/d").await.unwrap();
    assert_eq!(
        fs.open("/d", WR | OpenFlags::CREATE | OpenFlags::EXCL)
            .await,
        Err(Error::Exists)
    );

    // TRUNCATE needs WRITE to have an effect.
    let fh = fs.open("/a", RD | OpenFlags::TRUNCATE).await.unwrap();
    assert_eq!(fs.fstat(fh).await.unwrap().size, 10);
    fs.close(fh).await.unwrap();
    let fh = fs.open("/a", WR | OpenFlags::TRUNCATE).await.unwrap();
    assert_eq!(fs.fstat(fh).await.unwrap().size, 0);
    fs.close(fh).await.unwrap();
    assert_eq!(fs.stat("/a").await.unwrap().size, 0);

    // Without TRUNCATE a write handle starts at 0 and overwrites.
    put(fs, "/a", b"0123456789").await.unwrap();
    let fh = fs.open("/a", WR).await.unwrap();
    write_all(fs, fh, b"ab").await.unwrap();
    fs.close(fh).await.unwrap();
    assert_eq!(get(fs, "/a").await.unwrap(), b"ab23456789");

    // APPEND: every write goes to the end, wherever the position is.
    let fh = fs.open("/a", RW | OpenFlags::APPEND).await.unwrap();
    write_all(fs, fh, b"X").await.unwrap();
    assert_eq!(fs.seek(fh, SeekFrom::Start(3)).await.unwrap(), 3);
    write_all(fs, fh, b"YZ").await.unwrap();
    assert_eq!(fs.seek(fh, SeekFrom::Current(0)).await.unwrap(), 13);
    fs.seek(fh, SeekFrom::Start(0)).await.unwrap();
    let mut buf = [0u8; 32];
    assert_eq!(read_full(fs, fh, &mut buf).await.unwrap(), 13);
    assert_eq!(&buf[..13], b"ab23456789XYZ");
    fs.close(fh).await.unwrap();

    // Access modes are enforced.
    let fh = fs.open("/a", RD).await.unwrap();
    assert_eq!(fs.write(fh, b"no").await, Err(Error::BadHandle));
    assert_eq!(fs.truncate(fh, 0).await, Err(Error::BadHandle));
    fs.close(fh).await.unwrap();
    let fh = fs.open("/a", WR).await.unwrap();
    assert_eq!(fs.read(fh, &mut buf).await, Err(Error::BadHandle));
    fs.close(fh).await.unwrap();
    assert_eq!(get(fs, "/a").await.unwrap(), b"ab23456789XYZ");

    // CREATE_TRUNC replaces, CREATE_APPEND creates or appends.
    put(fs, "/a", b"new").await.unwrap();
    assert_eq!(get(fs, "/a").await.unwrap(), b"new");
    for _ in 0..2 {
        let fh = fs.open("/log", OpenFlags::CREATE_APPEND).await.unwrap();
        write_all(fs, fh, b"line\n").await.unwrap();
        fs.close(fh).await.unwrap();
    }
    assert_eq!(get(fs, "/log").await.unwrap(), b"line\nline\n");
}

async fn read_write_basic(env: &Env) {
    let fs = &*env.fs;
    for &len in &[
        0usize, 1, 2, 255, 256, 257, 1000, 4095, 4096, 4097, 9000, 33_333,
    ] {
        let data = pattern(len as u64, 0, len);
        let path = format!("/f{len}");
        let fh = fs.open(&path, NEW | RD).await.unwrap();
        // A zero-length write is fine and writes nothing.
        assert_eq!(fs.write(fh, &[]).await.unwrap(), 0);
        write_all(fs, fh, &data).await.unwrap();
        assert_eq!(fs.fstat(fh).await.unwrap().size, len as u64);
        assert_eq!(fs.seek(fh, SeekFrom::Current(0)).await.unwrap(), len as u64);
        // At the end: read returns 0, also repeatedly.
        let mut buf = vec![0u8; 100];
        assert_eq!(fs.read(fh, &mut buf).await.unwrap(), 0);
        assert_eq!(fs.read(fh, &mut buf).await.unwrap(), 0);
        // Read back through the same handle.
        fs.seek(fh, SeekFrom::Start(0)).await.unwrap();
        let mut back = vec![0u8; len + 10];
        assert_eq!(read_full(fs, fh, &mut back).await.unwrap(), len);
        assert_eq!(&back[..len], &data[..]);
        // An empty buffer reads nothing.
        fs.seek(fh, SeekFrom::Start(0)).await.unwrap();
        assert_eq!(fs.read(fh, &mut []).await.unwrap(), 0);
        fs.close(fh).await.unwrap();

        let st = fs.stat(&path).await.unwrap();
        assert_eq!(
            (st.kind, st.size, st.readonly),
            (FileType::File, len as u64, false)
        );
        for chunk in [1usize, 7, 256, 5000] {
            if len > 2000 && chunk == 1 {
                continue;
            }
            assert_eq!(
                get_chunked(fs, &path, chunk).await.unwrap(),
                data,
                "{len}/{chunk}"
            );
        }
    }
    // read returns 0 only at the end of the file: every read before it makes progress.
    let fh = fs.open("/f9000", RD).await.unwrap();
    let mut buf = [0u8; 1024];
    let mut total = 0;
    loop {
        let n = fs.read(fh, &mut buf).await.unwrap();
        if n == 0 {
            break;
        }
        total += n;
    }
    assert_eq!(total, 9000);
    fs.close(fh).await.unwrap();
}

async fn seek_semantics(env: &Env) {
    let fs = &*env.fs;
    let data = pattern(1, 0, 10_000);
    put(fs, "/s", &data).await.unwrap();
    let fh = fs.open("/s", RW).await.unwrap();
    let mut b = [0u8; 4];

    assert_eq!(fs.seek(fh, SeekFrom::Start(5000)).await.unwrap(), 5000);
    assert_eq!(read_full(fs, fh, &mut b).await.unwrap(), 4);
    assert_eq!(b, data[5000..5004]);
    assert_eq!(fs.seek(fh, SeekFrom::Current(-4)).await.unwrap(), 5000);
    assert_eq!(fs.seek(fh, SeekFrom::Current(996)).await.unwrap(), 5996);
    assert_eq!(read_full(fs, fh, &mut b).await.unwrap(), 4);
    assert_eq!(b, data[5996..6000]);
    assert_eq!(fs.seek(fh, SeekFrom::End(0)).await.unwrap(), 10_000);
    assert_eq!(fs.read(fh, &mut b).await.unwrap(), 0);
    assert_eq!(fs.seek(fh, SeekFrom::End(-3)).await.unwrap(), 9997);
    assert_eq!(read_full(fs, fh, &mut b).await.unwrap(), 3);
    assert_eq!(b[..3], data[9997..]);
    assert_eq!(fs.seek(fh, SeekFrom::Start(0)).await.unwrap(), 0);

    // Before the start: an error, the position stays.
    assert_eq!(
        fs.seek(fh, SeekFrom::Current(-1)).await,
        Err(Error::Invalid)
    );
    assert_eq!(
        fs.seek(fh, SeekFrom::End(-10_001)).await,
        Err(Error::Invalid)
    );
    assert_eq!(fs.seek(fh, SeekFrom::Current(0)).await.unwrap(), 0);

    // Past the end: allowed; reading there gives end of file and does not grow the file.
    assert_eq!(fs.seek(fh, SeekFrom::End(500)).await.unwrap(), 10_500);
    assert_eq!(fs.read(fh, &mut b).await.unwrap(), 0);
    assert_eq!(
        fs.seek(fh, SeekFrom::Start(123_456)).await.unwrap(),
        123_456
    );
    assert_eq!(fs.read(fh, &mut b).await.unwrap(), 0);
    assert_eq!(fs.fstat(fh).await.unwrap().size, 10_000);

    // Random access.
    let mut rng = Rng::new(7);
    for _ in 0..200 {
        let pos = rng.below(10_000);
        let len = rng.range(1, 300).min(10_000 - pos);
        fs.seek(fh, SeekFrom::Start(pos as u64)).await.unwrap();
        let mut buf = vec![0u8; len];
        assert_eq!(read_full(fs, fh, &mut buf).await.unwrap(), len);
        assert_eq!(buf, data[pos..pos + len]);
    }
    fs.close(fh).await.unwrap();
    assert_eq!(fs.stat("/s").await.unwrap().size, 10_000);
}

async fn truncate_semantics(env: &Env) {
    let fs = &*env.fs;
    let sizes = [0usize, 1, 255, 256, 257, 4095, 4096, 4097, 10_000];
    for &from in &sizes {
        for &to in &sizes {
            let data = pattern(from as u64, 0, from);
            put(fs, "/t", &data).await.unwrap();
            let fh = fs.open("/t", RW).await.unwrap();
            fs.seek(fh, SeekFrom::Start(3)).await.unwrap();
            fs.truncate(fh, to as u64).await.unwrap();
            assert_eq!(fs.fstat(fh).await.unwrap().size, to as u64);
            // The position does not move.
            assert_eq!(fs.seek(fh, SeekFrom::Current(0)).await.unwrap(), 3);
            fs.close(fh).await.unwrap();
            let mut want = data.clone();
            want.resize(to, 0);
            assert_eq!(fs.stat("/t").await.unwrap().size, to as u64);
            assert!(
                get(fs, "/t").await.unwrap() == want,
                "truncate {from} -> {to}"
            );
        }
    }
    // Shrink, then append: the cut-off bytes do not come back.
    put(fs, "/t", &pattern(5, 0, 9000)).await.unwrap();
    let fh = fs.open("/t", RW).await.unwrap();
    fs.truncate(fh, 5000).await.unwrap();
    fs.seek(fh, SeekFrom::End(0)).await.unwrap();
    write_all(fs, fh, b"tail").await.unwrap();
    fs.truncate(fh, 6000).await.unwrap();
    fs.close(fh).await.unwrap();
    let mut want = pattern(5, 0, 5000);
    want.extend_from_slice(b"tail");
    want.resize(6000, 0);
    assert!(get(fs, "/t").await.unwrap() == want);
    // Truncate to zero and reuse.
    let fh = fs.open("/t", RW).await.unwrap();
    fs.truncate(fh, 0).await.unwrap();
    write_all(fs, fh, b"again").await.unwrap();
    fs.close(fh).await.unwrap();
    assert_eq!(get(fs, "/t").await.unwrap(), b"again");
}

async fn sparse_zero_fill(env: &Env) {
    let fs = &*env.fs;
    for &(start, gap) in &[
        (0usize, 1usize),
        (0, 5000),
        (10, 1),
        (100, 300),
        (300, 9000),
        (5000, 4096),
    ] {
        let head = pattern(9, 0, start);
        put(fs, "/sp", &head).await.unwrap();
        let fh = fs.open("/sp", RW).await.unwrap();
        fs.seek(fh, SeekFrom::Start((start + gap) as u64))
            .await
            .unwrap();
        write_all(fs, fh, b"END").await.unwrap();
        assert_eq!(fs.fstat(fh).await.unwrap().size, (start + gap + 3) as u64);
        fs.close(fh).await.unwrap();
        let mut want = head.clone();
        want.resize(start + gap, 0);
        want.extend_from_slice(b"END");
        assert!(
            get(fs, "/sp").await.unwrap() == want,
            "gap {gap} after {start}"
        );
    }
}

async fn overwrite_in_place(env: &Env) {
    let fs = &*env.fs;
    let mut model = pattern(3, 0, 20_000);
    put(fs, "/o", &model).await.unwrap();
    let mut rng = Rng::new(11);
    for round in 0..40 {
        let fh = fs.open("/o", RW).await.unwrap();
        for _ in 0..rng.range(1, 4) {
            let pos = rng.below(model.len());
            let len = rng.range(1, 3000);
            let data = rng.bytes(len);
            fs.seek(fh, SeekFrom::Start(pos as u64)).await.unwrap();
            write_all(fs, fh, &data).await.unwrap();
            if pos + len > model.len() {
                model.resize(pos + len, 0);
            }
            model[pos..pos + len].copy_from_slice(&data);
            if rng.chance(1, 2) {
                // Read something back through the same handle before closing.
                let rp = rng.below(model.len());
                let rl = rng.range(1, 500).min(model.len() - rp);
                let mut buf = vec![0u8; rl];
                fs.seek(fh, SeekFrom::Start(rp as u64)).await.unwrap();
                assert_eq!(read_full(fs, fh, &mut buf).await.unwrap(), rl);
                assert!(buf == model[rp..rp + rl], "round {round}");
            }
        }
        fs.close(fh).await.unwrap();
        assert!(get(fs, "/o").await.unwrap() == model, "round {round}");
    }
}

async fn append_log(env: &Env) {
    let fs = &*env.fs;
    let mut model = Vec::new();
    for i in 0..150u32 {
        let line = format!("{i:05} the quick brown fox jumps over the lazy dog\n");
        let fh = fs.open("/log", OpenFlags::CREATE_APPEND).await.unwrap();
        write_all(fs, fh, line.as_bytes()).await.unwrap();
        fs.close(fh).await.unwrap();
        model.extend_from_slice(line.as_bytes());
    }
    assert!(get(fs, "/log").await.unwrap() == model);
    // One long-lived handle with periodic sync.
    let fh = fs.open("/log", OpenFlags::CREATE_APPEND).await.unwrap();
    for i in 0..150u32 {
        let line = format!("{i:05} sphinx of black quartz, judge my vow\n");
        write_all(fs, fh, line.as_bytes()).await.unwrap();
        model.extend_from_slice(line.as_bytes());
        if i % 10 == 9 {
            fs.sync(fh).await.unwrap();
            assert_eq!(fs.stat("/log").await.unwrap().size, model.len() as u64);
        }
    }
    fs.close(fh).await.unwrap();
    assert!(get(fs, "/log").await.unwrap() == model);
}

async fn readdir_basic(env: &Env) {
    let fs = &*env.fs;
    // The empty root.
    let d = fs.opendir("/").await.unwrap();
    assert_eq!(fs.readdir(d).await.unwrap(), None);
    assert_eq!(fs.readdir(d).await.unwrap(), None);
    fs.close(d).await.unwrap();

    fs.mkdir("/sub").await.unwrap();
    fs.mkdir("/sub/inner").await.unwrap();
    put(fs, "/sub/one", b"1").await.unwrap();
    put(fs, "/sub/two", &pattern(2, 0, 5000)).await.unwrap();
    put(fs, "/top", b"").await.unwrap();

    let d = fs.opendir("/sub").await.unwrap();
    let mut seen = Vec::new();
    while let Some(e) = fs.readdir(d).await.unwrap() {
        seen.push((e.name, e.meta.kind, e.meta.size));
    }
    // The end is sticky.
    assert_eq!(fs.readdir(d).await.unwrap(), None);
    seen.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        seen,
        [
            ("inner".to_string(), FileType::Dir, 0),
            ("one".to_string(), FileType::File, 1),
            ("two".to_string(), FileType::File, 5000),
        ]
    );
    // A directory handle is not a file handle and vice versa.
    let mut buf = [0u8; 8];
    assert_eq!(fs.read(d, &mut buf).await, Err(Error::IsDir));
    assert_eq!(fs.write(d, b"x").await, Err(Error::BadHandle));
    assert_eq!(fs.seek(d, SeekFrom::Start(0)).await, Err(Error::IsDir));
    assert_eq!(fs.truncate(d, 0).await, Err(Error::BadHandle));
    assert!(fs.fstat(d).await.unwrap().is_dir());
    fs.sync(d).await.unwrap();
    fs.close(d).await.unwrap();

    let f = fs.open("/top", RD).await.unwrap();
    assert_eq!(fs.readdir(f).await, Err(Error::NotDir));
    fs.close(f).await.unwrap();

    assert_eq!(ls(fs, "/").await.unwrap(), ["sub/", "top"]);
    assert_eq!(ls(fs, "/sub/inner").await.unwrap(), [] as [&str; 0]);
    let st = fs.stat("/sub").await.unwrap();
    assert_eq!((st.kind, st.size), (FileType::Dir, 0));
    assert!(fs.stat("/").await.unwrap().is_dir());

    // Two independent iterations over the same directory.
    let a = fs.opendir("/sub").await.unwrap();
    let b = fs.opendir("/sub").await.unwrap();
    let mut na = Vec::new();
    let mut nb = Vec::new();
    loop {
        let ea = fs.readdir(a).await.unwrap();
        if let Some(e) = &ea {
            na.push(e.name.clone());
        }
        if ea.is_none() {
            break;
        }
    }
    while let Some(e) = fs.readdir(b).await.unwrap() {
        nb.push(e.name);
    }
    na.sort();
    nb.sort();
    assert_eq!(na, ["inner", "one", "two"]);
    assert_eq!(na, nb);
    fs.close(a).await.unwrap();
    fs.close(b).await.unwrap();
}

async fn readdir_many(env: &Env) {
    let fs = &*env.fs;
    fs.mkdir("/big").await.unwrap();
    let mut want = Vec::new();
    for i in 0..320u32 {
        // Names in a scrambled order, of varying length.
        let k = (i * 197) % 320;
        if k % 7 == 0 {
            let name = format!("dir-{k:03}");
            fs.mkdir(&format!("/big/{name}")).await.unwrap();
            want.push(format!("{name}/"));
        } else {
            let name = format!("file-{k:03}{}", "x".repeat((k % 23) as usize));
            put(
                fs,
                &format!("/big/{name}"),
                &pattern(k as u64, 0, (k % 40) as usize),
            )
            .await
            .unwrap();
            want.push(name);
        }
    }
    want.sort();
    assert_eq!(ls(fs, "/big").await.unwrap(), want);
    // Sizes come with the entries.
    let d = fs.opendir("/big").await.unwrap();
    let mut n = 0;
    while let Some(e) = fs.readdir(d).await.unwrap() {
        if let Some(rest) = e.name.strip_prefix("file-") {
            let k: u64 = rest[..3].parse().unwrap();
            assert_eq!(e.meta.size, k % 40, "{}", e.name);
            assert!(e.meta.is_file());
        } else {
            assert!(e.meta.is_dir());
        }
        n += 1;
    }
    fs.close(d).await.unwrap();
    assert_eq!(n, 320);
    // Everything can be removed again, in another order.
    for (i, name) in want.iter().enumerate().rev() {
        let name = name.trim_end_matches('/');
        fs.remove(&format!("/big/{name}")).await.unwrap();
        if i % 64 == 0 {
            assert_eq!(ls(fs, "/big").await.unwrap().len(), i);
        }
    }
    fs.remove("/big").await.unwrap();
    assert_eq!(ls(fs, "/").await.unwrap(), [] as [&str; 0]);
}

/// Entries are created and removed while a directory is being read. The
/// iteration must not fail, must not report an entry twice, and must
/// report every entry that existed the whole time.
async fn readdir_during_changes(env: &Env) {
    let fs = &*env.fs;
    let mut rng = Rng::new(3);
    for round in 0..6 {
        let dir = format!("/d{round}");
        fs.mkdir(&dir).await.unwrap();
        let n = 150;
        for i in 0..n {
            put(fs, &format!("{dir}/stay-{i:03}"), b"s").await.unwrap();
            put(fs, &format!("{dir}/go-{i:03}"), b"g").await.unwrap();
        }
        let d = fs.opendir(&dir).await.unwrap();
        let mut seen = Vec::new();
        let mut removed = 0;
        let mut created = 0;
        loop {
            match fs.readdir(d).await.unwrap() {
                None => break,
                Some(e) => seen.push(e.name),
            }
            // Between two reads: remove and create a few entries, anywhere in the directory.
            for _ in 0..rng.below(3) {
                if removed < n {
                    let k = (removed * 37 + round * 11) % n;
                    // Each `go` entry is removed at most once.
                    let _ = fs.remove(&format!("{dir}/go-{k:03}")).await;
                    removed += 1;
                }
            }
            if rng.chance(1, 3) {
                put(fs, &format!("{dir}/new-{created:03}"), b"n")
                    .await
                    .unwrap();
                created += 1;
            }
        }
        fs.close(d).await.unwrap();
        let total = seen.len();
        seen.sort();
        seen.dedup();
        assert_eq!(
            seen.len(),
            total,
            "round {round}: an entry was reported twice"
        );
        for i in 0..n {
            let name = format!("stay-{i:03}");
            assert!(
                seen.binary_search(&name).is_ok(),
                "round {round}: {name} was skipped"
            );
        }
        // A fresh listing is exact.
        let now = ls(fs, &dir).await.unwrap();
        assert_eq!(now.iter().filter(|x| x.starts_with("stay-")).count(), n);
        assert_eq!(
            now.iter().filter(|x| x.starts_with("new-")).count(),
            created
        );
    }
}

async fn mkdir_remove(env: &Env) {
    let fs = &*env.fs;
    fs.mkdir("/a").await.unwrap();
    assert_eq!(fs.mkdir("/a").await, Err(Error::Exists));
    assert_eq!(fs.mkdir("/").await, Err(Error::Exists));
    put(fs, "/f", b"data").await.unwrap();
    assert_eq!(fs.mkdir("/f").await, Err(Error::Exists));
    assert_eq!(fs.mkdir("/a/b/c").await, Err(Error::NotFound));
    fs.mkdir("/a/b").await.unwrap();
    fs.mkdir("/a/b/c").await.unwrap();
    put(fs, "/a/b/c/leaf", b"leaf").await.unwrap();

    // Only empty directories can be removed.
    assert_eq!(fs.remove("/a").await, Err(Error::NotEmpty));
    assert_eq!(fs.remove("/a/b").await, Err(Error::NotEmpty));
    assert_eq!(fs.remove("/a/b/c").await, Err(Error::NotEmpty));
    assert_eq!(get(fs, "/a/b/c/leaf").await.unwrap(), b"leaf");
    fs.remove("/a/b/c/leaf").await.unwrap();
    assert_eq!(fs.remove("/a/b/c/leaf").await, Err(Error::NotFound));
    fs.remove("/a/b/c").await.unwrap();
    assert_eq!(fs.stat("/a/b/c").await, Err(Error::NotFound));
    fs.remove("/a/b").await.unwrap();
    fs.remove("/a").await.unwrap();
    assert_eq!(fs.remove("/a").await, Err(Error::NotFound));
    // The root stays.
    assert_eq!(fs.remove("/").await, Err(Error::Busy));
    fs.remove("/f").await.unwrap();
    assert_eq!(ls(fs, "/").await.unwrap(), [] as [&str; 0]);

    // A name can be reused as the other kind.
    fs.mkdir("/x").await.unwrap();
    fs.remove("/x").await.unwrap();
    put(fs, "/x", b"file now").await.unwrap();
    assert!(fs.stat("/x").await.unwrap().is_file());
    fs.remove("/x").await.unwrap();
    fs.mkdir("/x").await.unwrap();
    assert!(fs.stat("/x").await.unwrap().is_dir());
}

async fn rename_matrix(env: &Env) {
    let fs = &*env.fs;
    fs.mkdir("/d1").await.unwrap();
    fs.mkdir("/d2").await.unwrap();
    fs.mkdir("/full").await.unwrap();
    put(fs, "/full/x", b"x").await.unwrap();
    put(fs, "/f1", b"one").await.unwrap();
    put(fs, "/f2", b"two").await.unwrap();

    // file -> new name, same directory and another one.
    fs.rename("/f1", "/g1").await.unwrap();
    assert_eq!(fs.stat("/f1").await, Err(Error::NotFound));
    assert_eq!(get(fs, "/g1").await.unwrap(), b"one");
    fs.rename("/g1", "/d1/g1").await.unwrap();
    assert_eq!(get(fs, "/d1/g1").await.unwrap(), b"one");
    assert_eq!(ls(fs, "/d1").await.unwrap(), ["g1"]);
    fs.rename("/d1/g1", "/f1").await.unwrap();
    assert_eq!(ls(fs, "/d1").await.unwrap(), [] as [&str; 0]);

    // file -> existing file: replaced.
    fs.rename("/f1", "/f2").await.unwrap();
    assert_eq!(get(fs, "/f2").await.unwrap(), b"one");
    assert_eq!(fs.stat("/f1").await, Err(Error::NotFound));

    // file -> directory, directory -> file.
    assert_eq!(fs.rename("/f2", "/d1").await, Err(Error::IsDir));
    assert_eq!(fs.rename("/f2", "/full").await, Err(Error::IsDir));
    assert_eq!(fs.rename("/d1", "/f2").await, Err(Error::NotDir));
    assert_eq!(get(fs, "/f2").await.unwrap(), b"one");
    assert!(fs.stat("/d1").await.unwrap().is_dir());

    // directory -> non-empty directory, directory -> empty directory.
    assert_eq!(fs.rename("/d1", "/full").await, Err(Error::NotEmpty));
    put(fs, "/d1/inside", b"in").await.unwrap();
    fs.rename("/d1", "/d2").await.unwrap();
    assert_eq!(fs.stat("/d1").await, Err(Error::NotFound));
    assert_eq!(get(fs, "/d2/inside").await.unwrap(), b"in");

    // Same name: nothing happens.
    fs.rename("/f2", "/f2").await.unwrap();
    fs.rename("/d2", "/d2").await.unwrap();
    assert_eq!(get(fs, "/f2").await.unwrap(), b"one");
    assert_eq!(
        fs.rename("/missing", "/missing").await,
        Err(Error::NotFound)
    );

    // Missing source or destination parent.
    assert_eq!(fs.rename("/missing", "/z").await, Err(Error::NotFound));
    assert_eq!(fs.rename("/f2", "/missing/z").await, Err(Error::NotFound));
    assert_eq!(fs.rename("/f2", "/f2/z").await, Err(Error::NotDir));

    // A directory cannot move into itself.
    fs.mkdir("/d2/sub").await.unwrap();
    assert_eq!(fs.rename("/d2", "/d2/sub/d2").await, Err(Error::Invalid));
    assert_eq!(fs.rename("/d2", "/d2/new").await, Err(Error::Invalid));
    // ... but a sibling whose name merely starts the same way is fine.
    fs.rename("/d2", "/d2x").await.unwrap();
    fs.rename("/d2x", "/d2").await.unwrap();

    // The root is not renamable and not a destination.
    assert!(fs.rename("/", "/r").await.is_err());
    assert!(fs.rename("/f2", "/").await.is_err());

    let mut all = ls(fs, "/").await.unwrap();
    all.sort();
    assert_eq!(all, ["d2/", "f2", "full/"]);
    assert_eq!(ls(fs, "/d2").await.unwrap(), ["inside", "sub/"]);
}

async fn rename_replace_is_clean(env: &Env) {
    let fs = &*env.fs;
    // The "write a temp file, rename over the old one" update, many times,
    // with sizes on both sides of the inline/outline limits.
    let mut rng = Rng::new(21);
    let mut current = Vec::new();
    put(fs, "/config", &current).await.unwrap();
    let free0 = fs.statvfs().await.unwrap().free_bytes;
    for round in 0..60 {
        let len = *rng.pick(&[0usize, 10, 200, 256, 257, 600, 2000, 4096, 9000]);
        let next = pattern(round, 0, len);
        put(fs, "/config.tmp", &next).await.unwrap();
        // Until the rename the old content is what readers get.
        assert!(get(fs, "/config").await.unwrap() == current);
        fs.rename("/config.tmp", "/config").await.unwrap();
        assert_eq!(fs.stat("/config.tmp").await, Err(Error::NotFound));
        assert!(get(fs, "/config").await.unwrap() == next);
        assert_eq!(ls(fs, "/").await.unwrap(), ["config"]);
        current = next;
    }
    // The replaced versions do not pile up.
    put(fs, "/config", b"").await.unwrap();
    let free1 = fs.statvfs().await.unwrap().free_bytes;
    assert!(free1 + 16_384 >= free0, "space leaked: {free0} -> {free1}");
}

async fn rename_directory_trees(env: &Env) {
    let fs = &*env.fs;
    fs.mkdir("/src").await.unwrap();
    fs.mkdir("/src/a").await.unwrap();
    fs.mkdir("/src/a/b").await.unwrap();
    put(fs, "/src/top", &pattern(1, 0, 3000)).await.unwrap();
    put(fs, "/src/a/mid", &pattern(2, 0, 10)).await.unwrap();
    put(fs, "/src/a/b/leaf", &pattern(3, 0, 7000))
        .await
        .unwrap();
    let before = snapshot(fs).await.unwrap();

    fs.mkdir("/dst").await.unwrap();
    fs.rename("/src", "/dst/moved").await.unwrap();
    assert_eq!(fs.stat("/src").await, Err(Error::NotFound));
    let after = snapshot(fs).await.unwrap();
    let mut expect = Tree::new();
    expect.insert("/dst".into(), Node::Dir);
    for (k, v) in &before {
        expect.insert(k.replacen("/src", "/dst/moved", 1), v.clone());
    }
    assert!(after == expect, "{}", diff(&after, &expect));

    // Move a subdirectory up, over an empty directory.
    fs.mkdir("/empty").await.unwrap();
    fs.rename("/dst/moved/a", "/empty").await.unwrap();
    assert_eq!(get(fs, "/empty/b/leaf").await.unwrap(), pattern(3, 0, 7000));
    assert_eq!(ls(fs, "/dst/moved").await.unwrap(), ["top"]);
}

async fn names_255_and_256(env: &Env) {
    let fs = &*env.fs;
    let n255 = "n".repeat(255);
    let m255 = "m".repeat(255);
    let n256 = "n".repeat(256);
    let p255 = format!("/{n255}");
    let p256 = format!("/{n256}");

    // 255 bytes work for everything.
    put(fs, &p255, b"long name").await.unwrap();
    assert_eq!(fs.stat(&p255).await.unwrap().size, 9);
    assert_eq!(get(fs, &p255).await.unwrap(), b"long name");
    assert_eq!(ls(fs, "/").await.unwrap(), std::slice::from_ref(&n255));
    fs.rename(&p255, &format!("/{m255}")).await.unwrap();
    assert_eq!(ls(fs, "/").await.unwrap(), std::slice::from_ref(&m255));
    fs.remove(&format!("/{m255}")).await.unwrap();
    fs.mkdir(&p255).await.unwrap();
    put(fs, &format!("{p255}/{m255}"), b"nested").await.unwrap();
    assert_eq!(ls(fs, &p255).await.unwrap(), std::slice::from_ref(&m255));
    assert_eq!(get(fs, &format!("{p255}/{m255}")).await.unwrap(), b"nested");

    // 256 bytes cannot be created ...
    assert_eq!(fs.open(&p256, NEW).await, Err(Error::NameTooLong));
    assert_eq!(
        fs.open(&p256, OpenFlags::CREATE_APPEND).await,
        Err(Error::NameTooLong)
    );
    assert_eq!(fs.mkdir(&p256).await, Err(Error::NameTooLong));
    assert_eq!(
        fs.mkdir(&format!("{p255}/{n256}")).await,
        Err(Error::NameTooLong)
    );
    put(fs, "/short", b"s").await.unwrap();
    assert_eq!(fs.rename("/short", &p256).await, Err(Error::NameTooLong));
    assert_eq!(get(fs, "/short").await.unwrap(), b"s");
    // ... and do not exist.
    assert_eq!(fs.stat(&p256).await, Err(Error::NotFound));
    assert_eq!(fs.open(&p256, RD).await, Err(Error::NotFound));
    assert_eq!(fs.opendir(&p256).await, Err(Error::NotFound));
    assert_eq!(fs.remove(&p256).await, Err(Error::NotFound));
    assert_eq!(fs.rename(&p256, "/other").await, Err(Error::NotFound));
    assert_eq!(
        fs.open(&format!("{p256}/child"), NEW).await,
        Err(Error::NotFound)
    );
    // The parent is still checked first.
    assert_eq!(
        fs.open(&format!("/missing/{n256}"), NEW).await,
        Err(Error::NotFound)
    );
    assert_eq!(
        fs.mkdir(&format!("/short/{n256}")).await,
        Err(Error::NotDir)
    );
    // Absurdly long names are handled the same way.
    let huge = "h".repeat(5000);
    assert_eq!(
        fs.open(&format!("/{huge}"), NEW).await,
        Err(Error::NameTooLong)
    );
    assert_eq!(fs.mkdir(&format!("/{huge}")).await, Err(Error::NameTooLong));
    assert_eq!(fs.stat(&format!("/{huge}")).await, Err(Error::NotFound));
    assert_eq!(fs.stat(&format!("/{huge}/x")).await, Err(Error::NotFound));

    let mut all = ls(fs, "/").await.unwrap();
    all.sort();
    assert_eq!(all, [format!("{n255}/"), "short".to_string()]);
}

async fn utf8_and_odd_names(env: &Env) {
    let fs = &*env.fs;
    let names = [
        "prüfung.txt",
        "日本語のファイル",
        "смесь-ελληνικά-עברית",
        "emoji-🙂-🚀",
        "with space",
        " leading and trailing ",
        "tab\tand\nnewline",
        "semi;colon&amp|pipe",
        "quote'\"back\\slash",
        "...",
        ".hidden",
        "-dash",
        "a.b.c.d",
        "UPPER",
        "upper",
        "é",
        "e\u{301}",
    ];
    fs.mkdir("/u").await.unwrap();
    for (i, name) in names.iter().enumerate() {
        put(fs, &format!("/u/{name}"), &[i as u8]).await.unwrap();
    }
    let mut want: Vec<String> = names.iter().map(|s| s.to_string()).collect();
    want.sort();
    assert_eq!(ls(fs, "/u").await.unwrap(), want);
    for (i, name) in names.iter().enumerate() {
        assert_eq!(
            get(fs, &format!("/u/{name}")).await.unwrap(),
            [i as u8],
            "{name}"
        );
    }
    // Names are byte strings: case and normalisation forms are distinct.
    assert_eq!(get(fs, "/u/UPPER").await.unwrap(), [13]);
    assert_eq!(get(fs, "/u/upper").await.unwrap(), [14]);
    // 255 bytes of multi-byte characters (85 * 3 bytes).
    let wide = "語".repeat(85);
    assert_eq!(wide.len(), 255);
    fs.mkdir(&format!("/u/{wide}")).await.unwrap();
    put(fs, &format!("/u/{wide}/{wide}"), b"wide")
        .await
        .unwrap();
    assert_eq!(
        ls(fs, &format!("/u/{wide}")).await.unwrap(),
        std::slice::from_ref(&wide)
    );
    let wider = "語".repeat(86);
    assert_eq!(
        fs.mkdir(&format!("/u/{wider}")).await,
        Err(Error::NameTooLong)
    );
    // Directories with such names work as path components.
    fs.mkdir("/u/目录 with space").await.unwrap();
    put(fs, "/u/目录 with space/файл", b"ok").await.unwrap();
    fs.rename("/u/目录 with space/файл", "/u/目录 with space/αρχείο")
        .await
        .unwrap();
    assert_eq!(ls(fs, "/u/目录 with space").await.unwrap(), ["αρχείο"]);
}

async fn deep_directories(env: &Env) {
    let fs = &*env.fs;
    let depth = 40;
    let mut path = String::new();
    for i in 0..depth {
        path.push_str(&format!("/level{i:02}"));
        fs.mkdir(&path).await.unwrap();
        put(fs, &format!("{path}/note"), format!("depth {i}").as_bytes())
            .await
            .unwrap();
    }
    assert!(path.len() > 300);
    assert_eq!(get(fs, &format!("{path}/note")).await.unwrap(), b"depth 39");
    assert_eq!(ls(fs, &path).await.unwrap(), ["note"]);
    let tree = snapshot(fs).await.unwrap();
    assert_eq!(tree.len(), 2 * depth);
    // Move the deepest directory to the top and back down.
    fs.rename(&path, "/bottom").await.unwrap();
    assert_eq!(get(fs, "/bottom/note").await.unwrap(), b"depth 39");
    fs.rename("/bottom", &path).await.unwrap();
    // Take it all down again from the bottom.
    for i in (0..depth).rev() {
        assert_eq!(fs.remove(&path).await, Err(Error::NotEmpty));
        fs.remove(&format!("{path}/note")).await.unwrap();
        fs.remove(&path).await.unwrap();
        path.truncate(path.len() - format!("/level{i:02}").len());
    }
    assert_eq!(ls(fs, "/").await.unwrap(), [] as [&str; 0]);
}

/// Paths the VFS layer would never pass down. Nothing may panic; nonsense
/// must be an error and must not create anything.
async fn weird_paths(env: &Env) {
    let fs = &*env.fs;
    fs.mkdir("/d").await.unwrap();
    put(fs, "/d/f", b"f").await.unwrap();

    // Redundant slashes are harmless.
    assert_eq!(get(fs, "//d///f").await.unwrap(), b"f");
    assert!(fs.stat("/d/").await.unwrap().is_dir());
    assert_eq!(ls(fs, "/d//").await.unwrap(), ["f"]);
    assert!(fs.stat("").await.unwrap().is_dir());
    assert!(fs.stat("///").await.unwrap().is_dir());
    assert_eq!(get(fs, "d/f").await.unwrap(), b"f");

    let long_path = "/d".to_string() + &"/x".repeat(3000);
    let nonsense = [
        "/.",
        "/..",
        "/d/.",
        "/d/..",
        "/d/../d/f",
        "/./d/f",
        "/d/f/.",
        "/d/f/..",
        "/nul\0byte",
        "/d/\0",
        "\0",
        long_path.as_str(),
    ];
    let mut buf = [0u8; 4];
    for p in nonsense {
        if p.contains('\0') && env.kind == Kind::Mem {
            // MemFs takes any byte in a name; the flash backend (C strings
            // underneath) must reject these.
            continue;
        }
        assert!(fs.open(p, RD).await.is_err(), "open {p:?}");
        assert!(fs.open(p, NEW).await.is_err(), "create {p:?}");
        assert!(
            fs.open(p, OpenFlags::CREATE_APPEND | OpenFlags::EXCL)
                .await
                .is_err(),
            "excl {p:?}"
        );
        assert!(fs.mkdir(p).await.is_err(), "mkdir {p:?}");
        assert!(fs.remove(p).await.is_err(), "remove {p:?}");
        assert!(fs.rename(p, "/target").await.is_err(), "rename from {p:?}");
        assert!(fs.rename("/d/f", p).await.is_err(), "rename to {p:?}");
        assert!(fs.set_mtime(p, 1).await.is_err(), "set_mtime {p:?}");
        let _ = fs.stat(p).await;
        if let Ok(h) = fs.opendir(p).await {
            fs.close(h).await.unwrap();
        }
    }
    // Garbage handles.
    for raw in [0u32, 1, 0xFFFF, 0x1_0000, 0xFFFF_FFFF, 0x8000_0001] {
        let fh = Fh(raw);
        assert_eq!(fs.read(fh, &mut buf).await, Err(Error::BadHandle));
        assert_eq!(fs.write(fh, b"x").await, Err(Error::BadHandle));
        assert_eq!(fs.seek(fh, SeekFrom::Start(0)).await, Err(Error::BadHandle));
        assert_eq!(fs.truncate(fh, 0).await, Err(Error::BadHandle));
        assert_eq!(fs.sync(fh).await, Err(Error::BadHandle));
        assert!(fs.fstat(fh).await.is_err());
        assert!(fs.readdir(fh).await.is_err());
        assert_eq!(fs.close(fh).await, Err(Error::BadHandle));
        fs.release(fh);
    }
    assert_eq!(ls(fs, "/").await.unwrap(), ["d/"]);
    assert_eq!(ls(fs, "/d").await.unwrap(), ["f"]);
    assert_eq!(get(fs, "/d/f").await.unwrap(), b"f");
}

/// Fill the filesystem until it reports `NoSpace`, check that everything
/// that was accepted is intact, free some space and carry on.
async fn out_of_space_and_recovery(env: &Env) {
    let fs = &*env.fs;
    let total = fs.statvfs().await.unwrap().total_bytes;
    fs.mkdir("/fill").await.unwrap();
    let mut model: Vec<(String, Vec<u8>)> = Vec::new();
    let mut rng = Rng::new(5);

    for cycle in 0..3 {
        // Phase 1: write files of mixed sizes until the filesystem is full.
        let mut full = false;
        let mut i = 0;
        let mut written_this_cycle = 0u64;
        while !full {
            assert!(
                written_this_cycle <= 2 * total,
                "wrote more than the device holds"
            );
            let path = format!("/fill/c{cycle}-{i:04}");
            i += 1;
            let want = match rng.below(4) {
                0 => rng.range(0, 300),
                1 => rng.range(300, 5000),
                2 => rng.range(5000, 40_000),
                _ => rng.range(40_000, 200_000),
            };
            let data = pattern(i as u64 + 1000 * cycle, 0, want);
            let fh = match fs.open(&path, NEW).await {
                Ok(fh) => fh,
                Err(Error::NoSpace) => {
                    assert_eq!(fs.stat(&path).await, Err(Error::NotFound));
                    break;
                }
                Err(e) => panic!("open: {e:?}"),
            };
            // Write in chunks; a write may be short, and at some point fails with NoSpace.
            let mut accepted = 0;
            while accepted < want {
                let chunk = rng.range(1, 3000).min(want - accepted);
                match fs.write(fh, &data[accepted..accepted + chunk]).await {
                    Ok(n) => {
                        assert!(n > 0 && n <= chunk);
                        accepted += n;
                    }
                    Err(Error::NoSpace) => {
                        full = true;
                        break;
                    }
                    Err(e) => panic!("write: {e:?}"),
                }
            }
            assert_eq!(fs.fstat(fh).await.unwrap().size, accepted as u64);
            match fs.close(fh).await {
                Ok(()) => {
                    written_this_cycle += accepted as u64;
                    model.push((path, data[..accepted].to_vec()));
                }
                Err(Error::NoSpace) => {
                    // The commit did not fit: the file is as it was created (empty).
                    full = true;
                    assert_eq!(fs.stat(&path).await.unwrap().size, 0);
                    model.push((path, Vec::new()));
                }
                Err(e) => panic!("close: {e:?}"),
            }
        }
        assert!(i > 3, "filled up after only {i} files");

        // Phase 2: full. Everything accepted is intact, reads and listings work.
        let st = fs.statvfs().await.unwrap();
        assert!(st.free_bytes <= st.total_bytes);
        let mut names: Vec<String> = model
            .iter()
            .map(|(p, _)| p["/fill/".len()..].to_string())
            .collect();
        names.sort();
        assert_eq!(ls(fs, "/fill").await.unwrap(), names);
        for (path, data) in &model {
            assert!(
                get(fs, path).await.unwrap() == *data,
                "{path} damaged when full"
            );
        }
        // More attempts keep failing cleanly (or succeed, if tiny).
        for k in 0..5 {
            let path = format!("/fill/extra{k}");
            let big = pattern(k, 0, 300_000);
            match put(fs, &path, &big).await {
                Err(Error::NoSpace) => {}
                other => panic!("expected NoSpace, got {other:?}"),
            }
            // Whatever is left of the attempt can be removed.
            match fs.remove(&path).await {
                Ok(()) | Err(Error::NotFound) => {}
                Err(e) => panic!("remove after failed write: {e:?}"),
            }
        }

        // Phase 3: free about half and verify the rest again.
        let mut kept = Vec::new();
        for (k, (path, data)) in model.drain(..).enumerate() {
            if k % 2 == 0 {
                fs.remove(&path).await.unwrap();
            } else {
                kept.push((path, data));
            }
        }
        model = kept;
        for (path, data) in &model {
            assert!(
                get(fs, path).await.unwrap() == *data,
                "{path} damaged by removals"
            );
        }
        let st2 = fs.statvfs().await.unwrap();
        assert!(
            st2.free_bytes > st.free_bytes,
            "removing files freed nothing"
        );

        // Phase 4: the freed space is usable.
        let path = format!("/fill/after{cycle}");
        let data = pattern(77 + cycle, 0, 20_000);
        put(fs, &path, &data).await.unwrap();
        assert!(get(fs, &path).await.unwrap() == data);
        model.push((path, data));
        fs.mkdir(&format!("/dir-after{cycle}")).await.unwrap();
    }
    // Finally empty it and check that the space comes back.
    for (path, _) in &model {
        fs.remove(path).await.unwrap();
    }
    assert_eq!(ls(fs, "/fill").await.unwrap(), [] as [&str; 0]);
    let st = fs.statvfs().await.unwrap();
    assert!(
        st.free_bytes * 10 >= st.total_bytes * 9,
        "space not reclaimed: {st:?}"
    );
    let data = pattern(1, 0, 400_000);
    put(fs, "/big-after-all", &data).await.unwrap();
    assert!(get(fs, "/big-after-all").await.unwrap() == data);
}

async fn two_readers(env: &Env) {
    let fs = &*env.fs;
    let data = pattern(8, 0, 30_000);
    put(fs, "/r", &data).await.unwrap();
    let a = fs.open("/r", RD).await.unwrap();
    let b = fs.open("/r", RD).await.unwrap();
    assert_ne!(a, b);
    let mut rng = Rng::new(9);
    let (mut pa, mut pb) = (0usize, 20_000usize);
    fs.seek(b, SeekFrom::Start(pb as u64)).await.unwrap();
    let mut buf = vec![0u8; 700];
    // Interleaved reads with independent positions.
    while pa < data.len() || pb < data.len() {
        let n = rng.range(1, 700);
        if rng.chance(1, 2) {
            let k = fs.read(a, &mut buf[..n]).await.unwrap();
            assert_eq!(&buf[..k], &data[pa..pa + k]);
            assert!(k > 0 || pa == data.len());
            pa += k;
        } else {
            let k = fs.read(b, &mut buf[..n]).await.unwrap();
            assert_eq!(&buf[..k], &data[pb..pb + k]);
            assert!(k > 0 || pb == data.len());
            pb += k;
        }
    }
    fs.close(a).await.unwrap();
    // The other handle is unaffected by the close.
    fs.seek(b, SeekFrom::Start(100)).await.unwrap();
    assert_eq!(read_full(fs, b, &mut buf).await.unwrap(), 700);
    assert_eq!(buf, data[100..800]);
    fs.close(b).await.unwrap();
}

/// A reader that is open while a writer is active sees the writer's data
/// as it is written (all handles of a file share its current content).
async fn reader_and_writer(env: &Env) {
    let fs = &*env.fs;
    put(fs, "/rw", b"old content").await.unwrap();
    let r = fs.open("/rw", RD).await.unwrap();
    let w = fs.open("/rw", WR | OpenFlags::TRUNCATE).await.unwrap();
    // Truncation is visible at once.
    assert_eq!(fs.fstat(r).await.unwrap().size, 0);
    assert_eq!(fs.stat("/rw").await.unwrap().size, 0);
    let mut buf = vec![0u8; 5000];
    assert_eq!(fs.read(r, &mut buf).await.unwrap(), 0);

    let data = pattern(4, 0, 60_000);
    let mut written = 0;
    let mut read = 0;
    let mut rng = Rng::new(13);
    while read < data.len() {
        if written < data.len() {
            let n = rng.range(1, 4000).min(data.len() - written);
            write_all(fs, w, &data[written..written + n]).await.unwrap();
            written += n;
        }
        assert_eq!(fs.fstat(r).await.unwrap().size, written as u64);
        assert_eq!(fs.stat("/rw").await.unwrap().size, written as u64);
        // The reader follows, never getting ahead of the writer.
        let n = rng.range(1, 5000);
        let k = fs.read(r, &mut buf[..n]).await.unwrap();
        assert!(read + k <= written);
        assert_eq!(&buf[..k], &data[read..read + k]);
        read += k;
    }
    assert_eq!(fs.read(r, &mut buf).await.unwrap(), 0);
    fs.close(w).await.unwrap();
    // After the writer closed the reader can still read everything.
    fs.seek(r, SeekFrom::Start(0)).await.unwrap();
    let mut all = vec![0u8; data.len() + 1];
    assert_eq!(read_full(fs, r, &mut all).await.unwrap(), data.len());
    assert!(all[..data.len()] == data[..]);
    fs.close(r).await.unwrap();
    assert!(get(fs, "/rw").await.unwrap() == data);

    // A reader opened first, writer appends: the reader sees the growth.
    let r = fs.open("/rw", RD).await.unwrap();
    fs.seek(r, SeekFrom::End(0)).await.unwrap();
    let w = fs.open("/rw", OpenFlags::CREATE_APPEND).await.unwrap();
    write_all(fs, w, b"appended").await.unwrap();
    let mut b = [0u8; 16];
    assert_eq!(read_full(fs, r, &mut b).await.unwrap(), 8);
    assert_eq!(&b[..8], b"appended");
    fs.close(r).await.unwrap();
    fs.close(w).await.unwrap();
    assert_eq!(fs.stat("/rw").await.unwrap().size, 60_008);
}

async fn interleaved_writers(env: &Env) {
    let fs = &*env.fs;
    let n = 6;
    let mut handles = Vec::new();
    let mut models: Vec<Vec<u8>> = vec![Vec::new(); n];
    fs.mkdir("/w").await.unwrap();
    for i in 0..n {
        let dir = if i % 2 == 0 { "/w" } else { "" };
        handles.push(fs.open(&format!("{dir}/file{i}"), NEW).await.unwrap());
    }
    let mut rng = Rng::new(17);
    for step in 0..400 {
        let i = rng.below(n);
        let len = rng.range(1, 1500);
        let data = pattern(step, i as u64, len);
        write_all(fs, handles[i], &data).await.unwrap();
        models[i].extend_from_slice(&data);
        if rng.chance(1, 25) {
            fs.sync(handles[i]).await.unwrap();
        }
    }
    for (i, fh) in handles.into_iter().enumerate() {
        assert_eq!(fs.fstat(fh).await.unwrap().size, models[i].len() as u64);
        fs.close(fh).await.unwrap();
    }
    for (i, model) in models.iter().enumerate() {
        let dir = if i % 2 == 0 { "/w" } else { "" };
        assert!(
            get(fs, &format!("{dir}/file{i}")).await.unwrap() == *model,
            "file{i}"
        );
    }
}

async fn two_writers_same_file(env: &Env) {
    let fs = &*env.fs;
    let a = fs.open("/same", NEW | RD).await.unwrap();
    let b = fs.open("/same", RW).await.unwrap();
    write_all(fs, a, b"AAAAAAAA").await.unwrap();
    // `b` still is at position 0 and sees the 8 bytes.
    assert_eq!(fs.fstat(b).await.unwrap().size, 8);
    fs.seek(b, SeekFrom::Start(2)).await.unwrap();
    write_all(fs, b, b"bb").await.unwrap();
    write_all(fs, a, b"CC").await.unwrap();
    fs.seek(b, SeekFrom::End(0)).await.unwrap();
    write_all(fs, b, b"dd").await.unwrap();
    let mut buf = [0u8; 32];
    fs.seek(a, SeekFrom::Start(0)).await.unwrap();
    assert_eq!(read_full(fs, a, &mut buf).await.unwrap(), 12);
    assert_eq!(&buf[..12], b"AAbbAAAACCdd");
    fs.close(a).await.unwrap();
    // The first close committed what both wrote so far.
    assert_eq!(fs.stat("/same").await.unwrap().size, 12);
    write_all(fs, b, b"!").await.unwrap();
    fs.close(b).await.unwrap();
    assert_eq!(get(fs, "/same").await.unwrap(), b"AAbbAAAACCdd!");

    // Larger, across blocks: two handles filling alternate 1000-byte stripes.
    let a = fs.open("/stripes", NEW).await.unwrap();
    let b = fs.open("/stripes", WR).await.unwrap();
    let data = pattern(6, 0, 40_000);
    for s in 0..40 {
        let h = if s % 2 == 0 { a } else { b };
        fs.seek(h, SeekFrom::Start(s * 1000)).await.unwrap();
        write_all(
            fs,
            h,
            &data[(s * 1000) as usize..(s * 1000 + 1000) as usize],
        )
        .await
        .unwrap();
    }
    fs.close(b).await.unwrap();
    fs.close(a).await.unwrap();
    assert!(get(fs, "/stripes").await.unwrap() == data);
}

async fn stale_and_bad_handles(env: &Env) {
    let fs = &*env.fs;
    put(fs, "/h", b"hello").await.unwrap();
    let fh = fs.open("/h", RW).await.unwrap();
    fs.close(fh).await.unwrap();
    let mut buf = [0u8; 4];
    // Every use of a closed handle fails with BadHandle.
    assert_eq!(fs.read(fh, &mut buf).await, Err(Error::BadHandle));
    assert_eq!(fs.write(fh, b"x").await, Err(Error::BadHandle));
    assert_eq!(fs.seek(fh, SeekFrom::Start(0)).await, Err(Error::BadHandle));
    assert_eq!(fs.truncate(fh, 0).await, Err(Error::BadHandle));
    assert_eq!(fs.sync(fh).await, Err(Error::BadHandle));
    assert_eq!(fs.fstat(fh).await, Err(Error::BadHandle));
    assert_eq!(fs.readdir(fh).await, Err(Error::BadHandle));
    assert_eq!(fs.close(fh).await, Err(Error::BadHandle));
    fs.release(fh);

    // A new handle does not resurrect the old one, even if the slot is reused.
    let fh2 = fs.open("/h", RD).await.unwrap();
    assert_ne!(fh, fh2);
    assert_eq!(fs.read(fh, &mut buf).await, Err(Error::BadHandle));
    assert_eq!(fs.close(fh).await, Err(Error::BadHandle));
    assert_eq!(read_full(fs, fh2, &mut buf).await.unwrap(), 4);
    fs.close(fh2).await.unwrap();

    // Same for directory handles.
    let d = fs.opendir("/").await.unwrap();
    fs.close(d).await.unwrap();
    assert_eq!(fs.readdir(d).await, Err(Error::BadHandle));
    assert_eq!(fs.close(d).await, Err(Error::BadHandle));
    // A stale directory handle value is not a valid file handle either.
    let f = fs.open("/h", RD).await.unwrap();
    assert_eq!(fs.readdir(d).await, Err(Error::BadHandle));
    fs.close(f).await.unwrap();

    // Many open/close cycles do not exhaust anything.
    for _ in 0..500 {
        let f = fs.open("/h", RD).await.unwrap();
        fs.release(f);
        let d = fs.opendir("/").await.unwrap();
        fs.release(d);
    }
    assert_eq!(get(fs, "/h").await.unwrap(), b"hello");
}

async fn too_many_open(env: &Env) {
    let fs = &*env.fs;
    put(fs, "/one", b"1").await.unwrap();
    let mut open = Vec::new();
    let err = loop {
        let r = match open.len() % 3 {
            0 => fs.open("/one", RD).await,
            1 => fs.opendir("/").await,
            _ => fs.open(&format!("/n{}", open.len()), NEW).await,
        };
        match r {
            Ok(fh) => open.push(fh),
            Err(e) => break e,
        }
        assert!(open.len() < 10_000);
    };
    assert_eq!(err, Error::TooManyOpen);
    assert!(open.len() >= 16, "only {} handles", open.len());
    assert_eq!(env.handles(), open.len());
    // The failed open did not create a file.
    assert_eq!(
        fs.stat(&format!("/n{}", open.len())).await,
        Err(Error::NotFound)
    );
    // All of them still work.
    for (i, &fh) in open.iter().enumerate() {
        match i % 3 {
            0 => {
                let mut b = [0u8; 1];
                assert_eq!(fs.read(fh, &mut b).await.unwrap(), 1);
            }
            1 => assert!(fs.readdir(fh).await.unwrap().is_some()),
            _ => write_all(fs, fh, b"data").await.unwrap(),
        }
    }
    // One closed, one can be opened.
    let last = open.pop().unwrap();
    fs.close(last).await.unwrap();
    open.push(fs.open("/one", RD).await.unwrap());
    assert_eq!(fs.open("/one", RD).await, Err(Error::TooManyOpen));
    for fh in open {
        fs.close(fh).await.unwrap();
    }
    assert_eq!(env.handles(), 0);
    assert_eq!(get(fs, "/n2").await.unwrap(), b"data");
}

/// `release` (what `Drop` of a `File` calls) frees the handle and commits.
async fn handles_are_released(env: &Env) {
    let fs = &*env.fs;
    let fh = fs.open("/rel", NEW).await.unwrap();
    write_all(fs, fh, &pattern(2, 0, 10_000)).await.unwrap();
    assert_eq!(env.handles(), 1);
    fs.release(fh);
    assert_eq!(env.handles(), 0);
    assert_eq!(fs.close(fh).await, Err(Error::BadHandle));
    assert_eq!(get(fs, "/rel").await.unwrap(), pattern(2, 0, 10_000));

    // Failed opens do not leak handles.
    for _ in 0..100 {
        assert!(fs.open("/missing", RD).await.is_err());
        assert!(fs.open("/", RD).await.is_err());
        assert!(fs.opendir("/rel").await.is_err());
        assert!(fs.open("/rel", NEW | OpenFlags::EXCL).await.is_err());
    }
    assert_eq!(env.handles(), 0);

    // Through the VFS front end: dropping a `File` or `Dir` releases.
    let vfs = vfs::Vfs::new(env.fs.clone());
    {
        let f = vfs.open("/via-vfs", NEW).await.unwrap();
        f.write_all(b"dropped, not closed").await.unwrap();
        let _d = vfs.read_dir("/").await.unwrap();
        assert_eq!(env.handles(), 2);
    }
    assert_eq!(env.handles(), 0);
    assert_eq!(get(fs, "/via-vfs").await.unwrap(), b"dropped, not closed");
}

/// The contract: removing or renaming an open file may fail with `Busy`;
/// if it succeeds the open handles stay usable.
async fn remove_or_rename_open_file(env: &Env) {
    let fs = &*env.fs;
    let data = pattern(3, 0, 9000);
    put(fs, "/open", &data).await.unwrap();
    put(fs, "/other", b"other").await.unwrap();
    let fh = fs.open("/open", RW).await.unwrap();
    let mut buf = vec![0u8; 9000];

    match fs.remove("/open").await {
        Err(Error::Busy) => {
            assert_eq!(fs.stat("/open").await.unwrap().size, 9000);
        }
        Ok(()) => {
            assert_eq!(fs.stat("/open").await, Err(Error::NotFound));
            assert_eq!(read_full(fs, fh, &mut buf).await.unwrap(), 9000);
            assert!(buf == data);
            write_all(fs, fh, b"more").await.unwrap();
            // Recreate for the rest of the test.
            fs.close(fh).await.unwrap();
            put(fs, "/open", &data).await.unwrap();
        }
        Err(e) => panic!("remove of an open file: {e:?}"),
    }
    if fs.fstat(fh).await.is_ok() {
        fs.close(fh).await.unwrap();
    }

    // Rename away from under an open handle.
    let fh = fs.open("/open", RW).await.unwrap();
    match fs.rename("/open", "/renamed").await {
        Err(Error::Busy) => {
            assert!(fs.stat("/open").await.is_ok());
            assert_eq!(fs.stat("/renamed").await, Err(Error::NotFound));
            fs.close(fh).await.unwrap();
        }
        Ok(()) => {
            assert_eq!(read_full(fs, fh, &mut buf).await.unwrap(), 9000);
            assert!(buf == data);
            fs.close(fh).await.unwrap();
            fs.rename("/renamed", "/open").await.unwrap();
        }
        Err(e) => panic!("rename of an open file: {e:?}"),
    }

    // Rename something else over an open file.
    let fh = fs.open("/open", RD).await.unwrap();
    match fs.rename("/other", "/open").await {
        Err(Error::Busy) => {
            assert_eq!(get(fs, "/other").await.unwrap(), b"other");
            assert_eq!(read_full(fs, fh, &mut buf).await.unwrap(), 9000);
            assert!(buf == data);
            fs.close(fh).await.unwrap();
        }
        Ok(()) => {
            // The handle still reads the replaced file.
            assert_eq!(read_full(fs, fh, &mut buf).await.unwrap(), 9000);
            assert!(buf == data);
            fs.close(fh).await.unwrap();
            assert_eq!(get(fs, "/open").await.unwrap(), b"other");
        }
        Err(e) => panic!("rename over an open file: {e:?}"),
    }

    // Once closed, all of it works.
    let _ = put(fs, "/other", b"other").await;
    fs.rename("/other", "/open").await.unwrap();
    fs.rename("/open", "/final").await.unwrap();
    fs.remove("/final").await.unwrap();
    assert_eq!(ls(fs, "/").await.unwrap(), [] as [&str; 0]);
}

/// A directory handle whose directory is emptied and removed keeps
/// working: it reports the end, and closes cleanly.
async fn removed_directory_handle(env: &Env) {
    let fs = &*env.fs;
    fs.mkdir("/gone").await.unwrap();
    for i in 0..20 {
        put(fs, &format!("/gone/f{i}"), b"x").await.unwrap();
    }
    let d = fs.opendir("/gone").await.unwrap();
    let first = fs.readdir(d).await.unwrap().unwrap();
    assert!(first.name.starts_with('f'));
    for i in 0..20 {
        fs.remove(&format!("/gone/f{i}")).await.unwrap();
    }
    match fs.remove("/gone").await {
        Ok(()) => assert_eq!(fs.stat("/gone").await, Err(Error::NotFound)),
        Err(Error::Busy) => {}
        Err(e) => panic!("{e:?}"),
    }
    assert_eq!(fs.readdir(d).await.unwrap(), None);
    // New things with the same name do not show up in the old handle.
    if fs.stat("/gone").await.is_err() {
        fs.mkdir("/gone").await.unwrap();
        put(fs, "/gone/new", b"n").await.unwrap();
        assert_eq!(fs.readdir(d).await.unwrap(), None);
    }
    fs.close(d).await.unwrap();

    // A directory replaced by a rename.
    fs.mkdir("/victim").await.unwrap();
    fs.mkdir("/mover").await.unwrap();
    put(fs, "/mover/m", b"m").await.unwrap();
    let d = fs.opendir("/victim").await.unwrap();
    match fs.rename("/mover", "/victim").await {
        Ok(()) => {
            assert_eq!(ls(fs, "/victim").await.unwrap(), ["m"]);
            assert_eq!(fs.readdir(d).await.unwrap(), None);
        }
        Err(Error::Busy) => {}
        Err(e) => panic!("{e:?}"),
    }
    fs.close(d).await.unwrap();
}

async fn rename_directory_with_open_file(env: &Env) {
    let fs = &*env.fs;
    fs.mkdir("/proj").await.unwrap();
    fs.mkdir("/proj/sub").await.unwrap();
    let fh = fs.open("/proj/sub/log", NEW | RD).await.unwrap();
    write_all(fs, fh, b"before ").await.unwrap();
    let d = fs.opendir("/proj/sub").await.unwrap();
    match fs.rename("/proj", "/archive").await {
        Ok(()) => {
            // The handle follows the file to its new place.
            write_all(fs, fh, b"after").await.unwrap();
            assert_eq!(fs.stat("/archive/sub/log").await.unwrap().size, 12);
            assert_eq!(fs.readdir(d).await.unwrap().unwrap().name, "log");
            // The open file is still protected under its new name.
            match fs.remove("/archive/sub/log").await {
                Err(Error::Busy) => {}
                Ok(()) => put(fs, "/archive/sub/log", b"before after").await.unwrap(),
                Err(e) => panic!("{e:?}"),
            }
            fs.close(fh).await.unwrap();
            fs.close(d).await.unwrap();
            assert_eq!(get(fs, "/archive/sub/log").await.unwrap(), b"before after");
            assert_eq!(fs.stat("/proj").await, Err(Error::NotFound));
        }
        Err(Error::Busy) => {
            fs.close(fh).await.unwrap();
            fs.close(d).await.unwrap();
            fs.rename("/proj", "/archive").await.unwrap();
            assert_eq!(get(fs, "/archive/sub/log").await.unwrap(), b"before ");
        }
        Err(e) => panic!("{e:?}"),
    }
    // A second file with the old path is a different file.
    fs.mkdir("/proj").await.unwrap();
    fs.mkdir("/proj/sub").await.unwrap();
    put(fs, "/proj/sub/log", b"new").await.unwrap();
    assert_eq!(get(fs, "/proj/sub/log").await.unwrap(), b"new");
    assert!(get(fs, "/archive/sub/log")
        .await
        .unwrap()
        .starts_with(b"before "));
}

async fn statvfs_sanity(env: &Env) {
    let fs = &*env.fs;
    let s0 = fs.statvfs().await.unwrap();
    assert!(s0.block_size > 0);
    assert_eq!(s0.total_bytes, CAPACITY as u64);
    assert!(s0.free_bytes <= s0.total_bytes);
    assert!(
        s0.free_bytes * 10 >= s0.total_bytes * 9,
        "an empty filesystem is mostly free"
    );
    assert!(!fs.fs_name().is_empty());

    put(fs, "/blob", &pattern(1, 0, 200_000)).await.unwrap();
    let s1 = fs.statvfs().await.unwrap();
    assert_eq!(s1.total_bytes, s0.total_bytes);
    let used = s0.free_bytes - s1.free_bytes;
    assert!(
        (200_000..=240_000).contains(&used),
        "200000 bytes cost {used}"
    );

    // An open, unsynced file already takes its space.
    let fh = fs.open("/pending", NEW).await.unwrap();
    write_all(fs, fh, &pattern(2, 0, 100_000)).await.unwrap();
    let s2 = fs.statvfs().await.unwrap();
    let used = s1.free_bytes - s2.free_bytes;
    assert!(
        (90_000..=130_000).contains(&used),
        "pending 100000 bytes cost {used}"
    );
    fs.close(fh).await.unwrap();

    fs.remove("/blob").await.unwrap();
    fs.remove("/pending").await.unwrap();
    let s3 = fs.statvfs().await.unwrap();
    assert!(s3.free_bytes + 16_384 >= s0.free_bytes, "{s0:?} -> {s3:?}");
}

async fn large_file_streamed(env: &Env) {
    let fs = &*env.fs;
    let total: usize = 350_000;
    let fh = fs.open("/large", NEW).await.unwrap();
    let mut rng = Rng::new(31);
    let mut pos = 0usize;
    let mut sum = FNV_INIT;
    while pos < total {
        let n = rng.range(1, 1200).min(total - pos);
        let chunk = pattern(99, pos as u64, n);
        write_all(fs, fh, &chunk).await.unwrap();
        sum = fnv1a(&chunk, sum);
        pos += n;
    }
    fs.close(fh).await.unwrap();
    assert_eq!(fs.stat("/large").await.unwrap().size, total as u64);

    // Sequential read in small chunks with a running checksum.
    let fh = fs.open("/large", RD).await.unwrap();
    let mut buf = [0u8; 613];
    let mut got = FNV_INIT;
    let mut n_total = 0;
    loop {
        let n = fs.read(fh, &mut buf).await.unwrap();
        if n == 0 {
            break;
        }
        got = fnv1a(&buf[..n], got);
        n_total += n;
    }
    assert_eq!(n_total, total);
    assert_eq!(got, sum);

    // Random access into it.
    for _ in 0..300 {
        let p = rng.below(total);
        let n = rng.range(1, 613).min(total - p);
        fs.seek(fh, SeekFrom::Start(p as u64)).await.unwrap();
        assert_eq!(read_full(fs, fh, &mut buf[..n]).await.unwrap(), n);
        assert!(buf[..n] == pattern(99, p as u64, n)[..], "at {p}");
    }
    fs.close(fh).await.unwrap();

    // Append to it and patch the middle.
    let fh = fs.open("/large", RW | OpenFlags::APPEND).await.unwrap();
    write_all(fs, fh, b"<tail>").await.unwrap();
    fs.close(fh).await.unwrap();
    let fh = fs.open("/large", RW).await.unwrap();
    fs.seek(fh, SeekFrom::Start(123_456)).await.unwrap();
    write_all(fs, fh, b"<patch>").await.unwrap();
    fs.close(fh).await.unwrap();
    let all = get_chunked(fs, "/large", 4096).await.unwrap();
    let mut want = pattern(99, 0, total);
    want.extend_from_slice(b"<tail>");
    want[123_456..123_463].copy_from_slice(b"<patch>");
    assert!(all == want);
    fs.remove("/large").await.unwrap();
}

async fn modification_times(env: &Env) {
    let fs = &*env.fs;
    let t0 = 1_700_000_000;
    env.clock.set(t0);
    fs.mkdir("/m").await.unwrap();
    assert_eq!(fs.stat("/m").await.unwrap().mtime, t0);

    env.clock.set(t0 + 10);
    put(fs, "/m/f", b"first").await.unwrap();
    assert_eq!(fs.stat("/m/f").await.unwrap().mtime, t0 + 10);

    // Reading does not change it.
    env.clock.set(t0 + 20);
    assert_eq!(get(fs, "/m/f").await.unwrap(), b"first");
    let fh = fs.open("/m/f", RW).await.unwrap();
    fs.close(fh).await.unwrap();
    assert_eq!(fs.stat("/m/f").await.unwrap().mtime, t0 + 10);

    // Writing does, with the time of the write.
    env.clock.set(t0 + 30);
    let fh = fs.open("/m/f", RW | OpenFlags::APPEND).await.unwrap();
    write_all(fs, fh, b" second").await.unwrap();
    assert_eq!(fs.fstat(fh).await.unwrap().mtime, t0 + 30);
    fs.close(fh).await.unwrap();
    assert_eq!(fs.stat("/m/f").await.unwrap().mtime, t0 + 30);

    // Truncating too.
    env.clock.set(t0 + 40);
    let fh = fs.open("/m/f", RW).await.unwrap();
    fs.truncate(fh, 2).await.unwrap();
    fs.close(fh).await.unwrap();
    assert_eq!(fs.stat("/m/f").await.unwrap().mtime, t0 + 40);

    // readdir reports the same time as stat.
    env.clock.set(t0 + 50);
    put(fs, "/m/g", &pattern(1, 0, 6000)).await.unwrap();
    let d = fs.opendir("/m").await.unwrap();
    let mut seen = 0;
    while let Some(e) = fs.readdir(d).await.unwrap() {
        let want = if e.name == "f" { t0 + 40 } else { t0 + 50 };
        assert_eq!(e.meta.mtime, want, "{}", e.name);
        seen += 1;
    }
    fs.close(d).await.unwrap();
    assert_eq!(seen, 2);

    // touch.
    fs.set_mtime("/m/f", 86_400).await.unwrap();
    assert_eq!(fs.stat("/m/f").await.unwrap().mtime, 86_400);
    fs.set_mtime("/m", 12_345).await.unwrap();
    assert_eq!(fs.stat("/m").await.unwrap().mtime, 12_345);
    assert_eq!(fs.set_mtime("/m/missing", 1).await, Err(Error::NotFound));
    assert_eq!(get(fs, "/m/f").await.unwrap(), b"fi");

    // A rename keeps the time of the file.
    env.clock.set(t0 + 60);
    fs.rename("/m/f", "/m/h").await.unwrap();
    assert_eq!(fs.stat("/m/h").await.unwrap().mtime, 86_400);
    fs.rename("/m/g", "/g").await.unwrap();
    assert_eq!(fs.stat("/g").await.unwrap().mtime, t0 + 50);

    // A new empty file has the time it was created.
    env.clock.set(t0 + 70);
    let fh = fs.open("/m/empty", NEW).await.unwrap();
    fs.close(fh).await.unwrap();
    assert_eq!(fs.stat("/m/empty").await.unwrap().mtime, t0 + 70);
}

async fn sync_and_fstat(env: &Env) {
    let fs = &*env.fs;
    let fh = fs.open("/s", NEW | RD).await.unwrap();
    let st = fs.fstat(fh).await.unwrap();
    assert_eq!((st.kind, st.size, st.readonly), (FileType::File, 0, false));
    fs.sync(fh).await.unwrap();
    let mut model = Vec::new();
    let mut rng = Rng::new(41);
    for i in 0..60 {
        let chunk = pattern(i, 0, rng.range(1, 900));
        write_all(fs, fh, &chunk).await.unwrap();
        model.extend_from_slice(&chunk);
        fs.sync(fh).await.unwrap();
        // Syncing twice is harmless.
        if i % 7 == 0 {
            fs.sync(fh).await.unwrap();
        }
        assert_eq!(fs.fstat(fh).await.unwrap().size, model.len() as u64);
        assert_eq!(fs.stat("/s").await.unwrap().size, model.len() as u64);
        // A second handle sees the synced data.
        if i % 10 == 0 {
            assert!(get(fs, "/s").await.unwrap() == model);
        }
    }
    // The handle still works after all those syncs: read back, then go on writing.
    fs.seek(fh, SeekFrom::Start(0)).await.unwrap();
    let mut back = vec![0u8; model.len()];
    assert_eq!(read_full(fs, fh, &mut back).await.unwrap(), model.len());
    assert!(back == model);
    write_all(fs, fh, b"end").await.unwrap();
    model.extend_from_slice(b"end");
    fs.close(fh).await.unwrap();
    assert!(get(fs, "/s").await.unwrap() == model);
    // Sync on a read-only handle is a no-op.
    let fh = fs.open("/s", RD).await.unwrap();
    fs.sync(fh).await.unwrap();
    fs.close(fh).await.unwrap();
}

async fn huge_offsets(env: &Env) {
    let fs = &*env.fs;
    put(fs, "/h", b"small").await.unwrap();
    let fh = fs.open("/h", RW).await.unwrap();
    let mut buf = [0u8; 8];
    for &pos in &[1u64 << 31, (1 << 31) - 1, 1 << 32, 1 << 40, u64::MAX / 2] {
        assert_eq!(fs.seek(fh, SeekFrom::Start(pos)).await.unwrap(), pos);
        assert_eq!(fs.read(fh, &mut buf).await.unwrap(), 0);
        // Writing there cannot work on these small filesystems; it must fail cleanly.
        let r = fs.write(fh, b"far").await;
        assert!(
            matches!(r, Err(Error::NoSpace) | Err(Error::FileTooBig)),
            "{pos}: {r:?}"
        );
        let r = fs.truncate(fh, pos).await;
        assert!(
            matches!(r, Err(Error::NoSpace) | Err(Error::FileTooBig)),
            "{pos}: {r:?}"
        );
        assert_eq!(fs.fstat(fh).await.unwrap().size, 5);
    }
    assert_eq!(
        fs.seek(fh, SeekFrom::Start(u64::MAX)).await.unwrap(),
        u64::MAX
    );
    assert_eq!(fs.seek(fh, SeekFrom::Current(1)).await, Err(Error::Invalid));
    assert_eq!(
        fs.seek(fh, SeekFrom::End(i64::MIN)).await,
        Err(Error::Invalid)
    );
    assert_eq!(fs.read(fh, &mut buf).await.unwrap(), 0);
    // Still a perfectly good handle and filesystem.
    fs.seek(fh, SeekFrom::Start(5)).await.unwrap();
    write_all(fs, fh, b" file").await.unwrap();
    fs.close(fh).await.unwrap();
    assert_eq!(get(fs, "/h").await.unwrap(), b"small file");
    put(fs, "/other", &pattern(1, 0, 50_000)).await.unwrap();
    assert_eq!(fs.stat("/other").await.unwrap().size, 50_000);
}

async fn many_small_files(env: &Env) {
    let fs = &*env.fs;
    let mut rng = Rng::new(51);
    let mut model: Vec<Option<Vec<u8>>> = vec![None; 120];
    for d in 0..4 {
        fs.mkdir(&format!("/d{d}")).await.unwrap();
    }
    for step in 0..1500 {
        let i = rng.below(model.len());
        let path = format!("/d{}/item{i:03}", i % 4);
        match rng.below(10) {
            0..=5 => {
                let data = pattern(step, 0, rng.range(0, 700));
                put(fs, &path, &data).await.unwrap();
                model[i] = Some(data);
            }
            6..=7 => {
                let r = fs.remove(&path).await;
                assert_eq!(r.is_ok(), model[i].is_some(), "{path}: {r:?}");
                model[i] = None;
            }
            _ => match &model[i] {
                Some(data) => assert!(get(fs, &path).await.unwrap() == *data, "{path}"),
                None => assert_eq!(fs.stat(&path).await, Err(Error::NotFound)),
            },
        }
    }
    for (i, m) in model.iter().enumerate() {
        let path = format!("/d{}/item{i:03}", i % 4);
        match m {
            Some(data) => assert!(get(fs, &path).await.unwrap() == *data, "{path}"),
            None => assert_eq!(fs.stat(&path).await, Err(Error::NotFound)),
        }
    }
}
