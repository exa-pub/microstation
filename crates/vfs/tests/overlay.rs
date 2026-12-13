//! OverlayFs with a MemFs upper layer and a RomFs lower layer.

use std::future::Future;
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use async_trait::async_trait;
use futures_executor::block_on;
use vfs::overlay::COW_SUFFIX;
use vfs::{
    DirEntry, Error, Fh, FileSystem, FsStats, MemFs, Metadata, OpenFlags, Origin, OverlayFs, Result,
    RomFile, RomFs, SeekFrom,
};

const BIG_LEN: usize = 3000;

const fn make_big() -> [u8; BIG_LEN] {
    let mut a = [0u8; BIG_LEN];
    let mut i = 0;
    while i < BIG_LEN {
        a[i] = (i * 7 + i / 256) as u8;
        i += 1;
    }
    a
}

/// Larger than the copy-up buffer and than a MemFs chunk.
static BIG: [u8; BIG_LEN] = make_big();

static ROM: [RomFile; 7] = [
    RomFile {
        path: "/README.md",
        data: b"# Station\nbuilt-in readme\n",
    },
    RomFile {
        path: "/API.md",
        data: b"api docs",
    },
    RomFile {
        path: "/apps/clock/main.wasm",
        data: &BIG,
    },
    RomFile {
        path: "/apps/clock/manifest.txt",
        data: b"name=clock\n",
    },
    RomFile {
        path: "/apps/notes/main.wasm",
        data: b"notes-wasm",
    },
    RomFile {
        path: "/docs/deep/a/b.txt",
        data: b"deep",
    },
    RomFile {
        path: "/empty/",
        data: b"",
    },
];

struct Setup {
    upper: Rc<MemFs>,
    lower: Rc<RomFs>,
    fs: OverlayFs,
}

fn setup_with_quota(quota: usize) -> Setup {
    let upper = Rc::new(MemFs::new(quota));
    let lower = Rc::new(RomFs::new(&ROM));
    let fs = OverlayFs::new(upper.clone(), lower.clone());
    Setup { upper, lower, fs }
}

fn setup() -> Setup {
    setup_with_quota(1 << 20)
}

impl Setup {
    fn assert_no_handles(&self) {
        assert_eq!(self.fs.open_handles(), 0, "overlay handles");
        assert_eq!(self.upper.open_handles(), 0, "upper handles");
        assert_eq!(self.lower.open_handles(), 0, "lower handles");
    }
}

async fn read_all(fs: &dyn FileSystem, path: &str) -> Result<Vec<u8>> {
    let fh = fs.open(path, OpenFlags::READ).await?;
    let mut out = Vec::new();
    let mut buf = [0u8; 97];
    loop {
        let n = fs.read(fh, &mut buf).await?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    fs.close(fh).await?;
    Ok(out)
}

async fn write_file(fs: &dyn FileSystem, path: &str, flags: OpenFlags, data: &[u8]) -> Result<()> {
    let fh = fs.open(path, flags).await?;
    let mut off = 0;
    while off < data.len() {
        off += fs.write(fh, &data[off..]).await?;
    }
    fs.close(fh).await
}

/// Directory listing in the order the filesystem returns it.
async fn list_raw(fs: &dyn FileSystem, path: &str) -> Result<Vec<DirEntry>> {
    let fh = fs.opendir(path).await?;
    let mut v = Vec::new();
    while let Some(e) = fs.readdir(fh).await? {
        v.push(e);
    }
    fs.close(fh).await?;
    Ok(v)
}

/// Sorted names, directories marked with a trailing slash.
async fn list(fs: &dyn FileSystem, path: &str) -> Result<Vec<String>> {
    let mut v: Vec<String> = list_raw(fs, path)
        .await?
        .into_iter()
        .map(|e| {
            if e.meta.is_dir() {
                format!("{}/", e.name)
            } else {
                e.name
            }
        })
        .collect();
    v.sort();
    Ok(v)
}

#[test]
fn lookup_prefers_upper_then_rom() {
    block_on(async {
        let s = setup();
        let fs = &s.fs;
        let m = fs.stat("/README.md").await.unwrap();
        assert!(m.is_file());
        assert_eq!(m.size, 26);
        assert!(!m.readonly, "a ROM file can be shadowed, so it is writable");
        assert!(!fs.stat("/apps").await.unwrap().readonly);
        assert!(fs.stat("/apps/clock").await.unwrap().is_dir());
        assert!(fs.stat("/").await.unwrap().is_dir());
        assert_eq!(fs.origin("/README.md").await, Ok(Origin::Rom));
        assert_eq!(fs.origin("/apps").await, Ok(Origin::Rom));

        write_file(fs, "/mine.txt", OpenFlags::CREATE_TRUNC, b"flash")
            .await
            .unwrap();
        assert_eq!(fs.origin("/mine.txt").await, Ok(Origin::Upper));
        assert_eq!(fs.stat("/mine.txt").await.unwrap().size, 5);

        assert_eq!(fs.stat("/nope").await, Err(Error::NotFound));
        assert_eq!(fs.stat("/apps/nope/x").await, Err(Error::NotFound));
        assert_eq!(fs.stat("/README.md/x").await, Err(Error::NotDir));
        assert_eq!(fs.stat("/mine.txt/x").await, Err(Error::NotDir));
        assert_eq!(fs.origin("/nope").await, Err(Error::NotFound));
        assert_eq!(
            fs.open("/nope", OpenFlags::READ).await,
            Err(Error::NotFound)
        );
        assert_eq!(fs.open("/apps", OpenFlags::READ).await, Err(Error::IsDir));
        assert_eq!(
            fs.open("/apps", OpenFlags::CREATE_TRUNC).await,
            Err(Error::IsDir)
        );
        assert_eq!(
            fs.open("/README.md/x", OpenFlags::READ).await,
            Err(Error::NotDir)
        );

        // statvfs and the name are those of the upper layer.
        assert_eq!(fs.fs_name(), "tmpfs");
        assert_eq!(fs.statvfs().await, s.upper.statvfs().await);
        assert_eq!(fs.statvfs().await.unwrap().total_bytes, 1 << 20);
        s.assert_no_handles();
    });
}

#[test]
fn rom_files_are_read_in_place() {
    block_on(async {
        let s = setup();
        let fs = &s.fs;
        assert_eq!(read_all(fs, "/README.md").await.unwrap(), ROM[0].data);
        assert_eq!(read_all(fs, "/apps/clock/main.wasm").await.unwrap(), BIG);
        assert_eq!(s.upper.used_bytes(), 0, "reading must not copy anything up");

        let fh = fs
            .open("/apps/clock/main.wasm", OpenFlags::READ)
            .await
            .unwrap();
        assert_eq!(fs.seek(fh, SeekFrom::End(-4)).await, Ok(BIG_LEN as u64 - 4));
        let mut buf = [0u8; 16];
        assert_eq!(fs.read(fh, &mut buf).await, Ok(4));
        assert_eq!(&buf[..4], &BIG[BIG_LEN - 4..]);
        assert_eq!(fs.seek(fh, SeekFrom::Start(1000)).await, Ok(1000));
        assert_eq!(fs.read(fh, &mut buf).await, Ok(16));
        assert_eq!(&buf, &BIG[1000..1016]);
        let m = fs.fstat(fh).await.unwrap();
        assert_eq!((m.size, m.readonly), (BIG_LEN as u64, false));
        // The handle was opened for reading: it cannot write.
        assert_eq!(fs.write(fh, b"x").await, Err(Error::BadHandle));
        assert_eq!(fs.truncate(fh, 0).await, Err(Error::BadHandle));
        fs.sync(fh).await.unwrap();
        fs.close(fh).await.unwrap();
        assert_eq!(fs.read(fh, &mut buf).await, Err(Error::BadHandle));

        // READ | CREATE on a ROM file must not create an empty shadow.
        let fh = fs
            .open("/API.md", OpenFlags::READ | OpenFlags::CREATE)
            .await
            .unwrap();
        assert_eq!(fs.read(fh, &mut buf).await, Ok(8));
        fs.close(fh).await.unwrap();
        assert_eq!(fs.origin("/API.md").await, Ok(Origin::Rom));
        assert_eq!(
            fs.open("/API.md", OpenFlags::CREATE_TRUNC | OpenFlags::EXCL)
                .await,
            Err(Error::Exists)
        );
        assert_eq!(s.upper.used_bytes(), 0);
        s.assert_no_handles();
    });
}

#[test]
fn readdir_merges_without_duplicates() {
    block_on(async {
        let s = setup();
        let fs = &s.fs;
        assert_eq!(
            list(fs, "/").await.unwrap(),
            ["API.md", "README.md", "apps/", "docs/", "empty/"]
        );
        // ROM-only directory, nothing in the upper layer yet.
        assert_eq!(
            list(fs, "/apps/clock").await.unwrap(),
            ["main.wasm", "manifest.txt"]
        );
        for e in list_raw(fs, "/apps/clock").await.unwrap() {
            assert!(!e.meta.readonly);
        }

        write_file(fs, "/zzz", OpenFlags::CREATE_TRUNC, b"1")
            .await
            .unwrap();
        write_file(fs, "/README.md", OpenFlags::CREATE_TRUNC, b"my own readme")
            .await
            .unwrap();
        fs.mkdir("/apps/mine").await.unwrap();
        write_file(fs, "/apps/mine/x", OpenFlags::CREATE_TRUNC, b"x")
            .await
            .unwrap();
        write_file(
            fs,
            "/apps/clock/manifest.txt",
            OpenFlags::CREATE_TRUNC,
            b"shadow!",
        )
        .await
        .unwrap();
        write_file(fs, "/apps/clock/extra", OpenFlags::CREATE_TRUNC, b"e")
            .await
            .unwrap();

        assert_eq!(
            list(fs, "/").await.unwrap(),
            ["API.md", "README.md", "apps/", "docs/", "empty/", "zzz"]
        );
        assert_eq!(
            list(fs, "/apps").await.unwrap(),
            ["clock/", "mine/", "notes/"]
        );
        assert_eq!(
            list(fs, "/apps/clock").await.unwrap(),
            ["extra", "main.wasm", "manifest.txt"]
        );
        assert_eq!(list(fs, "/apps/mine").await.unwrap(), ["x"]);
        assert_eq!(list(fs, "/apps/notes").await.unwrap(), ["main.wasm"]);
        assert_eq!(list(fs, "/empty").await.unwrap(), Vec::<String>::new());

        // The upper entry wins: its metadata is reported.
        let entries = list_raw(fs, "/apps/clock").await.unwrap();
        let manifest: Vec<_> = entries
            .iter()
            .filter(|e| e.name == "manifest.txt")
            .collect();
        assert_eq!(manifest.len(), 1);
        assert_eq!(manifest[0].meta.size, 7);
        let readme: Vec<_> = list_raw(fs, "/")
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.name == "README.md")
            .collect();
        assert_eq!(readme.len(), 1);
        assert_eq!(readme[0].meta.size, 13);

        assert_eq!(fs.opendir("/README.md").await, Err(Error::NotDir));
        assert_eq!(fs.opendir("/API.md").await, Err(Error::NotDir));
        assert_eq!(fs.opendir("/nope").await, Err(Error::NotFound));
        assert_eq!(fs.opendir("/API.md/x").await, Err(Error::NotDir));

        // Directory handles: wrong operations and metadata.
        let d = fs.opendir("/apps").await.unwrap();
        let mut buf = [0u8; 4];
        assert_eq!(fs.read(d, &mut buf).await, Err(Error::IsDir));
        assert_eq!(fs.write(d, &buf).await, Err(Error::BadHandle));
        assert_eq!(fs.seek(d, SeekFrom::Start(0)).await, Err(Error::IsDir));
        assert!(fs.fstat(d).await.unwrap().is_dir());
        fs.close(d).await.unwrap();
        let d = fs.opendir("/docs").await.unwrap();
        assert!(fs.fstat(d).await.unwrap().is_dir());
        fs.release(d);
        let f = fs.open("/zzz", OpenFlags::READ).await.unwrap();
        assert_eq!(fs.readdir(f).await, Err(Error::NotDir));
        fs.close(f).await.unwrap();
        s.assert_no_handles();
    });
}

#[test]
fn large_upper_directory_streams_with_rom_entries() {
    block_on(async {
        let s = setup();
        let fs = &s.fs;
        for i in 0..200 {
            write_file(fs, &format!("/apps/f{i:03}"), OpenFlags::CREATE_TRUNC, b"")
                .await
                .unwrap();
        }
        let names = list(fs, "/apps").await.unwrap();
        assert_eq!(names.len(), 202);
        assert_eq!(names[0], "clock/");
        assert_eq!(names[1], "f000");
        assert_eq!(names[201], "notes/");
        let mut unique = names.clone();
        unique.dedup();
        assert_eq!(unique.len(), names.len());
        s.assert_no_handles();
    });
}

#[test]
fn truncating_write_creates_a_shadow_without_copying() {
    block_on(async {
        let s = setup();
        let fs = &s.fs;
        write_file(fs, "/apps/clock/main.wasm", OpenFlags::CREATE_TRUNC, b"new")
            .await
            .unwrap();
        assert_eq!(read_all(fs, "/apps/clock/main.wasm").await.unwrap(), b"new");
        assert_eq!(fs.origin("/apps/clock/main.wasm").await, Ok(Origin::Shadow));
        // The parents now exist in the upper layer, and nothing else does.
        assert!(s.upper.stat("/apps/clock").await.unwrap().is_dir());
        assert_eq!(list(&*s.upper, "/apps/clock").await.unwrap(), ["main.wasm"]);
        assert!(s.upper.used_bytes() < 400, "{}", s.upper.used_bytes());
        // The ROM is untouched.
        assert_eq!(
            read_all(&*s.lower, "/apps/clock/main.wasm").await.unwrap(),
            BIG
        );

        // WRITE | TRUNCATE without CREATE on a ROM file works the same way.
        write_file(fs, "/API.md", OpenFlags::WRITE | OpenFlags::TRUNCATE, b"v2")
            .await
            .unwrap();
        assert_eq!(read_all(fs, "/API.md").await.unwrap(), b"v2");
        s.assert_no_handles();
    });
}

#[test]
fn append_and_read_write_copy_the_rom_content_up() {
    block_on(async {
        let s = setup();
        let fs = &s.fs;
        // Append to a file that is larger than the copy buffer.
        write_file(
            fs,
            "/apps/clock/main.wasm",
            OpenFlags::CREATE_APPEND,
            b"TAIL",
        )
        .await
        .unwrap();
        let got = read_all(fs, "/apps/clock/main.wasm").await.unwrap();
        assert_eq!(got.len(), BIG_LEN + 4);
        assert_eq!(&got[..BIG_LEN], &BIG[..]);
        assert_eq!(&got[BIG_LEN..], b"TAIL");
        assert_eq!(fs.origin("/apps/clock/main.wasm").await, Ok(Origin::Shadow));
        // No temporary file is left behind.
        assert_eq!(list(&*s.upper, "/apps/clock").await.unwrap(), ["main.wasm"]);
        assert_eq!(
            list(fs, "/apps/clock").await.unwrap(),
            ["main.wasm", "manifest.txt"]
        );

        // Read-write without truncation: patch bytes in the middle.
        let fh = fs
            .open("/README.md", OpenFlags::READ | OpenFlags::WRITE)
            .await
            .unwrap();
        let mut buf = [0u8; 9];
        assert_eq!(fs.read(fh, &mut buf).await, Ok(9));
        assert_eq!(&buf, b"# Station");
        assert_eq!(fs.seek(fh, SeekFrom::Start(2)).await, Ok(2));
        assert_eq!(fs.write(fh, b"Machine").await, Ok(7));
        fs.close(fh).await.unwrap();
        assert_eq!(
            read_all(fs, "/README.md").await.unwrap(),
            b"# Machine\nbuilt-in readme\n"
        );
        assert_eq!(
            read_all(&*s.lower, "/README.md").await.unwrap(),
            ROM[0].data
        );

        // A second write open uses the shadow (no second copy).
        write_file(fs, "/apps/clock/main.wasm", OpenFlags::CREATE_APPEND, b"2")
            .await
            .unwrap();
        assert_eq!(
            fs.stat("/apps/clock/main.wasm").await.unwrap().size,
            BIG_LEN as u64 + 5
        );

        // Write-only without truncate or append: content kept, start patched.
        write_file(fs, "/apps/notes/main.wasm", OpenFlags::WRITE, b"NOTES")
            .await
            .unwrap();
        assert_eq!(
            read_all(fs, "/apps/notes/main.wasm").await.unwrap(),
            b"NOTES-wasm"
        );
        s.assert_no_handles();
    });
}

#[test]
fn failed_copy_up_leaves_the_rom_file_visible() {
    block_on(async {
        // Too small for the 3000-byte file.
        let s = setup_with_quota(1500);
        let fs = &s.fs;
        assert_eq!(
            fs.open("/apps/clock/main.wasm", OpenFlags::CREATE_APPEND)
                .await,
            Err(Error::NoSpace)
        );
        assert_eq!(fs.origin("/apps/clock/main.wasm").await, Ok(Origin::Rom));
        assert_eq!(read_all(fs, "/apps/clock/main.wasm").await.unwrap(), BIG);
        // Only the (empty) parent directories remain in the upper layer.
        assert_eq!(
            list(&*s.upper, "/apps/clock").await.unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            list(fs, "/apps/clock").await.unwrap(),
            ["main.wasm", "manifest.txt"]
        );
        // Small files still work.
        write_file(fs, "/API.md", OpenFlags::CREATE_APPEND, b"+")
            .await
            .unwrap();
        assert_eq!(read_all(fs, "/API.md").await.unwrap(), b"api docs+");
        s.assert_no_handles();
    });
}

#[test]
fn remove_rules() {
    block_on(async {
        let s = setup();
        let fs = &s.fs;
        // ROM-only nodes cannot be removed.
        assert_eq!(fs.remove("/README.md").await, Err(Error::ReadOnly));
        assert_eq!(
            fs.remove("/apps/clock/main.wasm").await,
            Err(Error::ReadOnly)
        );
        assert_eq!(fs.remove("/apps").await, Err(Error::NotEmpty));
        assert_eq!(fs.remove("/docs/deep/a").await, Err(Error::NotEmpty));
        assert_eq!(fs.remove("/empty").await, Err(Error::ReadOnly));
        assert_eq!(fs.remove("/nope").await, Err(Error::NotFound));
        assert_eq!(fs.remove("/README.md/x").await, Err(Error::NotDir));
        assert_eq!(read_all(fs, "/README.md").await.unwrap(), ROM[0].data);

        // Removing a shadow restores the ROM version.
        write_file(fs, "/README.md", OpenFlags::CREATE_TRUNC, b"changed")
            .await
            .unwrap();
        assert_eq!(read_all(fs, "/README.md").await.unwrap(), b"changed");
        assert_eq!(fs.origin("/README.md").await, Ok(Origin::Shadow));
        fs.remove("/README.md").await.unwrap();
        assert_eq!(read_all(fs, "/README.md").await.unwrap(), ROM[0].data);
        assert_eq!(fs.origin("/README.md").await, Ok(Origin::Rom));
        assert_eq!(fs.remove("/README.md").await, Err(Error::ReadOnly));

        // A directory that exists in both layers stays, even when the upper
        // part is empty.
        write_file(
            fs,
            "/apps/clock/manifest.txt",
            OpenFlags::CREATE_APPEND,
            b"x=1\n",
        )
        .await
        .unwrap();
        assert_eq!(fs.remove("/apps/clock").await, Err(Error::NotEmpty));
        fs.remove("/apps/clock/manifest.txt").await.unwrap();
        assert_eq!(fs.remove("/apps/clock").await, Err(Error::NotEmpty));
        assert_eq!(
            read_all(fs, "/apps/clock/manifest.txt").await.unwrap(),
            b"name=clock\n"
        );
        fs.mkdir("/empty/sub").await.unwrap();
        assert_eq!(fs.remove("/empty").await, Err(Error::NotEmpty));
        fs.remove("/empty/sub").await.unwrap();
        assert_eq!(fs.remove("/empty").await, Err(Error::ReadOnly));
        assert!(fs.stat("/empty").await.unwrap().is_dir());

        // Upper-only directories behave as usual.
        fs.mkdir("/work").await.unwrap();
        write_file(fs, "/work/a", OpenFlags::CREATE_TRUNC, b"a")
            .await
            .unwrap();
        assert_eq!(fs.remove("/work").await, Err(Error::NotEmpty));
        fs.remove("/work/a").await.unwrap();
        fs.remove("/work").await.unwrap();
        assert_eq!(fs.stat("/work").await, Err(Error::NotFound));
        // ... also inside a ROM directory.
        fs.mkdir("/apps/mine").await.unwrap();
        fs.remove("/apps/mine").await.unwrap();
        assert_eq!(list(fs, "/apps").await.unwrap(), ["clock/", "notes/"]);
        s.assert_no_handles();
    });
}

#[test]
fn creating_below_rom_only_directories() {
    block_on(async {
        let s = setup();
        let fs = &s.fs;
        assert_eq!(s.upper.stat("/docs").await, Err(Error::NotFound));
        write_file(
            fs,
            "/docs/deep/a/new.txt",
            OpenFlags::CREATE_TRUNC,
            b"fresh",
        )
        .await
        .unwrap();
        for d in ["/docs", "/docs/deep", "/docs/deep/a"] {
            assert!(s.upper.stat(d).await.unwrap().is_dir(), "{d}");
        }
        assert_eq!(
            read_all(fs, "/docs/deep/a/new.txt").await.unwrap(),
            b"fresh"
        );
        assert_eq!(
            list(fs, "/docs/deep/a").await.unwrap(),
            ["b.txt", "new.txt"]
        );
        assert_eq!(fs.origin("/docs/deep/a/new.txt").await, Ok(Origin::Upper));
        assert_eq!(fs.origin("/docs/deep").await, Ok(Origin::Shadow));

        fs.mkdir("/apps/notes/data").await.unwrap();
        assert!(s.upper.stat("/apps/notes/data").await.unwrap().is_dir());
        fs.mkdir("/apps/notes/data/x").await.unwrap();
        assert_eq!(
            list(fs, "/apps/notes").await.unwrap(),
            ["data/", "main.wasm"]
        );

        // mkdir on something that exists in either layer.
        assert_eq!(fs.mkdir("/apps").await, Err(Error::Exists));
        assert_eq!(fs.mkdir("/apps/clock").await, Err(Error::Exists));
        assert_eq!(fs.mkdir("/README.md").await, Err(Error::Exists));
        assert_eq!(fs.mkdir("/apps/notes/data").await, Err(Error::Exists));
        assert_eq!(fs.mkdir("/").await, Err(Error::Exists));
        // Missing parents and files used as directories.
        assert_eq!(fs.mkdir("/no/such/dir").await, Err(Error::NotFound));
        assert_eq!(fs.mkdir("/README.md/dir").await, Err(Error::NotDir));
        assert_eq!(fs.mkdir("/docs/deep/a/b.txt/dir").await, Err(Error::NotDir));
        assert_eq!(
            fs.open("/no/such/file", OpenFlags::CREATE_TRUNC).await,
            Err(Error::NotFound)
        );
        assert_eq!(
            fs.open("/apps/nope/file", OpenFlags::CREATE_TRUNC).await,
            Err(Error::NotFound)
        );
        assert_eq!(
            fs.open("/README.md/file", OpenFlags::CREATE_TRUNC).await,
            Err(Error::NotDir)
        );
        assert_eq!(
            fs.open("/new", OpenFlags::WRITE).await,
            Err(Error::NotFound)
        );
        // A failed create must not leave directories behind.
        assert_eq!(s.upper.stat("/no").await, Err(Error::NotFound));

        // EXCL on a new file below a ROM-only directory.
        let fh = fs
            .open(
                "/apps/clock/state",
                OpenFlags::CREATE_TRUNC | OpenFlags::EXCL,
            )
            .await
            .unwrap();
        fs.close(fh).await.unwrap();
        assert_eq!(
            fs.open(
                "/apps/clock/state",
                OpenFlags::CREATE_TRUNC | OpenFlags::EXCL
            )
            .await,
            Err(Error::Exists)
        );
        s.assert_no_handles();
    });
}

#[test]
fn rename_rules() {
    block_on(async {
        let s = setup();
        let fs = &s.fs;
        // The source must not exist in the ROM, shadowed or not.
        assert_eq!(fs.rename("/README.md", "/R.md").await, Err(Error::ReadOnly));
        assert_eq!(fs.rename("/apps", "/programs").await, Err(Error::ReadOnly));
        write_file(fs, "/README.md", OpenFlags::CREATE_TRUNC, b"shadow")
            .await
            .unwrap();
        assert_eq!(fs.rename("/README.md", "/R.md").await, Err(Error::ReadOnly));
        assert_eq!(read_all(fs, "/README.md").await.unwrap(), b"shadow");
        assert_eq!(fs.rename("/nope", "/x").await, Err(Error::NotFound));

        // Into a ROM-only directory: parents are created in the upper layer.
        write_file(fs, "/tmpfile", OpenFlags::CREATE_TRUNC, b"payload")
            .await
            .unwrap();
        fs.rename("/tmpfile", "/docs/deep/a/moved.txt")
            .await
            .unwrap();
        assert_eq!(
            read_all(fs, "/docs/deep/a/moved.txt").await.unwrap(),
            b"payload"
        );
        assert_eq!(fs.stat("/tmpfile").await, Err(Error::NotFound));
        assert!(s.upper.stat("/docs/deep/a").await.unwrap().is_dir());

        // Onto a ROM file: the destination becomes a shadow.
        write_file(fs, "/new-api", OpenFlags::CREATE_TRUNC, b"api v2")
            .await
            .unwrap();
        fs.rename("/new-api", "/API.md").await.unwrap();
        assert_eq!(read_all(fs, "/API.md").await.unwrap(), b"api v2");
        assert_eq!(fs.origin("/API.md").await, Ok(Origin::Shadow));
        fs.remove("/API.md").await.unwrap();
        assert_eq!(read_all(fs, "/API.md").await.unwrap(), b"api docs");

        // Type mismatches against ROM nodes.
        write_file(fs, "/f", OpenFlags::CREATE_TRUNC, b"f")
            .await
            .unwrap();
        fs.mkdir("/d").await.unwrap();
        assert_eq!(fs.rename("/f", "/apps").await, Err(Error::IsDir));
        assert_eq!(fs.rename("/f", "/docs/deep").await, Err(Error::IsDir));
        assert_eq!(fs.rename("/d", "/API.md").await, Err(Error::NotDir));
        assert_eq!(fs.rename("/d", "/apps").await, Err(Error::NotEmpty));
        assert_eq!(fs.rename("/d", "/empty").await, Err(Error::ReadOnly));
        // A ROM directory that also exists (empty) in the upper layer.
        assert_eq!(fs.rename("/d", "/docs/deep").await, Err(Error::NotEmpty));
        assert_eq!(list(fs, "/docs/deep").await.unwrap(), ["a/"]);
        // Missing destination parent.
        assert_eq!(fs.rename("/f", "/no/where").await, Err(Error::NotFound));
        assert_eq!(fs.rename("/f", "/API.md/x").await, Err(Error::NotDir));

        // Upper-only directories move freely, also below ROM directories.
        write_file(fs, "/d/inner", OpenFlags::CREATE_TRUNC, b"i")
            .await
            .unwrap();
        fs.rename("/d", "/apps/notes/d2").await.unwrap();
        assert_eq!(read_all(fs, "/apps/notes/d2/inner").await.unwrap(), b"i");
        fs.mkdir("/e").await.unwrap();
        assert_eq!(
            fs.rename("/e", "/apps/notes/d2").await,
            Err(Error::NotEmpty)
        );
        fs.rename("/f", "/apps/notes/d2/inner").await.unwrap();
        assert_eq!(read_all(fs, "/apps/notes/d2/inner").await.unwrap(), b"f");
        s.assert_no_handles();
    });
}

#[test]
fn set_mtime_rules() {
    block_on(async {
        let s = setup();
        let fs = &s.fs;
        assert_eq!(fs.set_mtime("/README.md", 99).await, Err(Error::ReadOnly));
        assert_eq!(fs.set_mtime("/nope", 99).await, Err(Error::NotFound));
        write_file(fs, "/mine", OpenFlags::CREATE_TRUNC, b"")
            .await
            .unwrap();
        fs.set_mtime("/mine", 99).await.unwrap();
        assert_eq!(fs.stat("/mine").await.unwrap().mtime, 99);
    });
}

#[test]
fn handles_of_both_layers_are_multiplexed() {
    block_on(async {
        let s = setup();
        let fs = &s.fs;
        write_file(fs, "/flash.txt", OpenFlags::CREATE_TRUNC, b"0123456789")
            .await
            .unwrap();

        let rom_a = fs.open("/README.md", OpenFlags::READ).await.unwrap();
        let up = fs
            .open("/flash.txt", OpenFlags::READ | OpenFlags::WRITE)
            .await
            .unwrap();
        let rom_b = fs
            .open("/apps/clock/main.wasm", OpenFlags::READ)
            .await
            .unwrap();
        let dir = fs.opendir("/apps").await.unwrap();
        let rom_a2 = fs.open("/README.md", OpenFlags::READ).await.unwrap();
        let handles = [rom_a, up, rom_b, dir, rom_a2];
        for (i, a) in handles.iter().enumerate() {
            for b in &handles[i + 1..] {
                assert_ne!(a, b);
            }
        }
        assert_eq!(fs.open_handles(), 5);
        assert_eq!(s.lower.open_handles(), 4);
        assert_eq!(s.upper.open_handles(), 1, "/apps is not in the upper layer");

        let mut buf = [0u8; 4];
        assert_eq!(fs.read(rom_a, &mut buf).await, Ok(4));
        assert_eq!(&buf, b"# St");
        assert_eq!(fs.read(up, &mut buf).await, Ok(4));
        assert_eq!(&buf, b"0123");
        assert_eq!(fs.read(rom_b, &mut buf).await, Ok(4));
        assert_eq!(&buf, &BIG[..4]);
        assert_eq!(fs.readdir(dir).await.unwrap().unwrap().name, "clock");
        assert_eq!(fs.write(up, b"ABCD").await, Ok(4));
        assert_eq!(fs.read(rom_a2, &mut buf).await, Ok(4));
        assert_eq!(&buf, b"# St");
        assert_eq!(fs.read(rom_a, &mut buf).await, Ok(4));
        assert_eq!(&buf, b"atio");
        assert_eq!(fs.read(rom_b, &mut buf).await, Ok(4));
        assert_eq!(&buf, &BIG[4..8]);
        assert_eq!(fs.readdir(dir).await.unwrap().unwrap().name, "notes");
        assert_eq!(fs.readdir(dir).await.unwrap(), None);
        assert_eq!(fs.fstat(up).await.unwrap().size, 10);
        fs.truncate(up, 8).await.unwrap();
        fs.sync(up).await.unwrap();

        // Close in mixed order, one by release (the cancellation path).
        fs.close(rom_a).await.unwrap();
        assert_eq!(fs.read(rom_a, &mut buf).await, Err(Error::BadHandle));
        assert_eq!(fs.read(rom_a2, &mut buf).await, Ok(4));
        fs.release(up);
        fs.release(up);
        assert_eq!(fs.close(up).await, Err(Error::BadHandle));
        fs.close(dir).await.unwrap();
        fs.release(rom_b);
        fs.close(rom_a2).await.unwrap();
        assert_eq!(read_all(fs, "/flash.txt").await.unwrap(), b"0123ABCD");

        // A slot that is reused does not revive an old handle.
        let again = fs.open("/API.md", OpenFlags::READ).await.unwrap();
        assert_ne!(again, rom_a);
        assert_eq!(fs.read(rom_a, &mut buf).await, Err(Error::BadHandle));
        fs.close(again).await.unwrap();
        s.assert_no_handles();
    });
}

#[test]
fn handle_limit_does_not_leak_inner_handles() {
    block_on(async {
        let s = setup();
        let fs = &s.fs;
        // The ROM layer runs out first (32 handles).
        let mut open = Vec::new();
        loop {
            match fs.open("/API.md", OpenFlags::READ).await {
                Ok(fh) => open.push(fh),
                Err(e) => {
                    assert_eq!(e, Error::TooManyOpen);
                    break;
                }
            }
        }
        assert_eq!(open.len(), 32);
        assert_eq!(fs.opendir("/apps").await, Err(Error::TooManyOpen));
        for fh in open {
            fs.close(fh).await.unwrap();
        }
        s.assert_no_handles();
        // The overlay table itself (64) with upper files.
        write_file(fs, "/f", OpenFlags::CREATE_TRUNC, b"")
            .await
            .unwrap();
        let mut open = Vec::new();
        loop {
            match fs.open("/f", OpenFlags::READ).await {
                Ok(fh) => open.push(fh),
                Err(e) => {
                    assert_eq!(e, Error::TooManyOpen);
                    break;
                }
            }
        }
        assert_eq!(open.len(), 64);
        assert_eq!(s.upper.open_handles(), 64);
        for fh in open {
            fs.release(fh);
        }
        s.assert_no_handles();
    });
}

#[test]
fn upper_nodes_hide_rom_nodes_of_another_type() {
    block_on(async {
        // The flash was populated before a firmware update added ROM nodes
        // with clashing names: the upper layer wins consistently.
        let upper = Rc::new(MemFs::new(1 << 16));
        upper.mkdir("/API.md").await.unwrap();
        write_file(&*upper, "/API.md/note", OpenFlags::CREATE_TRUNC, b"n")
            .await
            .unwrap();
        write_file(&*upper, "/apps", OpenFlags::CREATE_TRUNC, b"a file")
            .await
            .unwrap();
        let lower = Rc::new(RomFs::new(&ROM));
        let fs = OverlayFs::new(upper.clone(), lower.clone());

        // An upper directory over a ROM file.
        assert!(fs.stat("/API.md").await.unwrap().is_dir());
        assert_eq!(list(&fs, "/API.md").await.unwrap(), ["note"]);
        assert_eq!(fs.stat("/API.md/missing").await, Err(Error::NotFound));
        assert_eq!(
            fs.stat("/API.md/missing/deeper").await,
            Err(Error::NotFound)
        );
        assert_eq!(
            fs.open("/API.md/missing", OpenFlags::READ).await,
            Err(Error::NotFound)
        );
        assert_eq!(fs.opendir("/API.md/missing").await, Err(Error::NotFound));
        assert_eq!(fs.remove("/API.md/missing").await, Err(Error::NotFound));
        fs.mkdir("/API.md/sub").await.unwrap();
        write_file(&fs, "/API.md/sub/f", OpenFlags::CREATE_TRUNC, b"ok")
            .await
            .unwrap();
        assert_eq!(read_all(&fs, "/API.md/sub/f").await.unwrap(), b"ok");

        // An upper file over a ROM directory.
        assert!(fs.stat("/apps").await.unwrap().is_file());
        assert_eq!(read_all(&fs, "/apps").await.unwrap(), b"a file");
        assert_eq!(fs.stat("/apps/clock/main.wasm").await, Err(Error::NotDir));
        assert_eq!(fs.opendir("/apps").await, Err(Error::NotDir));
        assert_eq!(
            fs.open("/apps/clock/main.wasm", OpenFlags::READ).await,
            Err(Error::NotDir)
        );
        assert_eq!(
            list(&fs, "/").await.unwrap(),
            ["API.md/", "README.md", "apps", "docs/", "empty/"]
        );
        // Removing the file brings the ROM directory back.
        fs.remove("/apps").await.unwrap();
        assert_eq!(read_all(&fs, "/apps/clock/main.wasm").await.unwrap(), BIG);
        assert_eq!(
            fs.open_handles() + upper.open_handles() + lower.open_handles(),
            0
        );
    });
}

// ---- cancellation -----------------------------------------------------

/// A filesystem that suspends once at the start of every async call.
struct Yielding<F>(F);

async fn pause() {
    embassy_futures::yield_now().await;
}

#[async_trait(?Send)]
impl<F: FileSystem> FileSystem for Yielding<F> {
    fn fs_name(&self) -> &'static str {
        self.0.fs_name()
    }
    async fn open(&self, path: &str, flags: OpenFlags) -> Result<Fh> {
        pause().await;
        self.0.open(path, flags).await
    }
    async fn read(&self, fh: Fh, buf: &mut [u8]) -> Result<usize> {
        pause().await;
        self.0.read(fh, buf).await
    }
    async fn write(&self, fh: Fh, buf: &[u8]) -> Result<usize> {
        pause().await;
        self.0.write(fh, buf).await
    }
    async fn seek(&self, fh: Fh, pos: SeekFrom) -> Result<u64> {
        pause().await;
        self.0.seek(fh, pos).await
    }
    async fn truncate(&self, fh: Fh, len: u64) -> Result<()> {
        pause().await;
        self.0.truncate(fh, len).await
    }
    async fn sync(&self, fh: Fh) -> Result<()> {
        pause().await;
        self.0.sync(fh).await
    }
    async fn fstat(&self, fh: Fh) -> Result<Metadata> {
        pause().await;
        self.0.fstat(fh).await
    }
    async fn close(&self, fh: Fh) -> Result<()> {
        // Like a flash backend: the handle is gone even if the commit is
        // cancelled.
        let res = self.0.close(fh).await;
        pause().await;
        res
    }
    fn release(&self, fh: Fh) {
        self.0.release(fh)
    }
    async fn stat(&self, path: &str) -> Result<Metadata> {
        pause().await;
        self.0.stat(path).await
    }
    async fn opendir(&self, path: &str) -> Result<Fh> {
        pause().await;
        self.0.opendir(path).await
    }
    async fn readdir(&self, fh: Fh) -> Result<Option<DirEntry>> {
        pause().await;
        self.0.readdir(fh).await
    }
    async fn mkdir(&self, path: &str) -> Result<()> {
        pause().await;
        self.0.mkdir(path).await
    }
    async fn remove(&self, path: &str) -> Result<()> {
        pause().await;
        self.0.remove(path).await
    }
    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        pause().await;
        self.0.rename(from, to).await
    }
    async fn statvfs(&self) -> Result<FsStats> {
        pause().await;
        self.0.statvfs().await
    }
    async fn set_mtime(&self, path: &str, unix: u64) -> Result<()> {
        pause().await;
        self.0.set_mtime(path, unix).await
    }
}

/// Poll `fut` up to `polls` times, then drop it (cancel) if it is not done.
fn poll_then_drop<F: Future>(fut: F, polls: usize) -> Option<F::Output> {
    let mut fut = pin!(fut);
    let mut cx = Context::from_waker(Waker::noop());
    for _ in 0..polls {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return Some(v);
        }
    }
    None
}

struct YieldingSetup {
    upper: Rc<Yielding<MemFs>>,
    lower: Rc<Yielding<RomFs>>,
    fs: OverlayFs,
}

fn yielding_setup() -> YieldingSetup {
    let upper = Rc::new(Yielding(MemFs::new(1 << 20)));
    let lower = Rc::new(Yielding(RomFs::new(&ROM)));
    let fs = OverlayFs::new(upper.clone(), lower.clone());
    YieldingSetup { upper, lower, fs }
}

impl YieldingSetup {
    fn inner_handles(&self) -> usize {
        self.upper.0.open_handles() + self.lower.0.open_handles()
    }
}

#[test]
fn cancelled_calls_leak_no_handles() {
    // Cancel each operation after every possible number of polls.
    let mut completed = 0;
    let mut cancelled = 0;
    for polls in 0..80 {
        let s = yielding_setup();
        block_on(async {
            s.fs.mkdir("/apps/clock/sub").await.unwrap();
        });
        // Copy-up open.
        let r = poll_then_drop(
            s.fs.open("/apps/clock/main.wasm", OpenFlags::CREATE_APPEND),
            polls,
        );
        match r {
            Some(fh) => {
                let fh = fh.unwrap();
                assert_eq!(s.inner_handles(), 1);
                s.fs.release(fh);
                completed += 1;
            }
            None => {
                // Never a partial shadow: what is seen is the ROM file or a
                // complete copy of it.
                cancelled += 1;
                let m = block_on(s.fs.stat("/apps/clock/main.wasm")).unwrap();
                assert_eq!(m.size, BIG_LEN as u64, "after {polls} polls");
                assert_eq!(
                    block_on(read_all(&s.fs, "/apps/clock/main.wasm")).unwrap(),
                    BIG,
                    "after {polls} polls"
                );
            }
        }
        assert_eq!(s.inner_handles(), 0, "open cancelled after {polls} polls");
        assert_eq!(s.fs.open_handles(), 0);

        // The lock is free again: the same open now succeeds.
        let fh = block_on(s.fs.open("/apps/clock/main.wasm", OpenFlags::CREATE_APPEND)).unwrap();
        block_on(s.fs.close(fh)).unwrap();
        assert_eq!(
            block_on(read_all(&s.fs, "/apps/clock/main.wasm")).unwrap(),
            BIG,
            "after {polls} polls"
        );
        // A stale temporary file may remain after a cancelled copy; it is
        // gone once a copy has completed.
        assert_eq!(
            block_on(
                s.upper
                    .0
                    .stat(&format!("/apps/clock/main.wasm{COW_SUFFIX}"))
            ),
            Err(Error::NotFound)
        );

        // Merged opendir (two inner handles), readdir, close.
        if let Some(fh) = poll_then_drop(s.fs.opendir("/apps/clock"), polls) {
            s.fs.release(fh.unwrap());
        }
        assert_eq!(
            s.inner_handles(),
            0,
            "opendir cancelled after {polls} polls"
        );
        let fh = block_on(s.fs.opendir("/apps/clock")).unwrap();
        assert_eq!(s.inner_handles(), 2);
        let _ = poll_then_drop(s.fs.readdir(fh), polls);
        let _ = poll_then_drop(s.fs.readdir(fh), polls);
        let closed = poll_then_drop(s.fs.close(fh), polls);
        if polls == 0 {
            // A close that never started: the VFS releases the handle. Once
            // a close has started the VFS does nothing more, so the overlay
            // must let go of both inner handles by itself.
            assert!(closed.is_none());
            s.fs.release(fh);
        }
        assert_eq!(s.inner_handles(), 0, "close cancelled after {polls} polls");
        assert_eq!(s.fs.open_handles(), 0);

        // remove/rename probing directories.
        let _ = poll_then_drop(s.fs.remove("/apps/clock"), polls);
        let _ = poll_then_drop(s.fs.rename("/apps/clock/sub", "/apps/notes"), polls);
        assert_eq!(
            s.inner_handles(),
            0,
            "remove/rename cancelled after {polls} polls"
        );
    }
    assert!(
        completed > 0,
        "the open never completed: raise the poll range"
    );
    assert!(
        cancelled > 20,
        "the open was cancelled only {cancelled} times"
    );
}

#[test]
fn concurrent_shadowing_of_one_file_is_serialised() {
    block_on(async {
        let s = yielding_setup();
        let fs = &s.fs;
        let a =
            async { write_file(fs, "/apps/clock/main.wasm", OpenFlags::CREATE_APPEND, b"A").await };
        let b =
            async { write_file(fs, "/apps/clock/main.wasm", OpenFlags::CREATE_APPEND, b"B").await };
        let c = async { read_all(fs, "/apps/clock/main.wasm").await };
        let (ra, rb, rc) = embassy_futures::join::join3(a, b, c).await;
        ra.unwrap();
        rb.unwrap();
        // The reader saw the ROM copy or a complete shadow, never a part.
        let seen = rc.unwrap();
        assert!(seen.len() >= BIG_LEN, "{}", seen.len());
        assert_eq!(&seen[..BIG_LEN], &BIG[..]);
        let got = read_all(fs, "/apps/clock/main.wasm").await.unwrap();
        assert_eq!(got.len(), BIG_LEN + 2);
        assert_eq!(&got[..BIG_LEN], &BIG[..]);
        let mut tail = got[BIG_LEN..].to_vec();
        tail.sort();
        assert_eq!(tail, b"AB");
        assert_eq!(
            list(&s.upper.0, "/apps/clock").await.unwrap(),
            ["main.wasm"]
        );

        // A truncating writer racing a copying one.
        let a = async { write_file(fs, "/README.md", OpenFlags::CREATE_APPEND, b"+a").await };
        let b = async { write_file(fs, "/README.md", OpenFlags::CREATE_TRUNC, b"fresh").await };
        let (ra, rb) = embassy_futures::join::join(a, b).await;
        ra.unwrap();
        rb.unwrap();
        let got = read_all(fs, "/README.md").await.unwrap();
        assert!(got == b"fresh" || got == b"fresh+a", "{got:?}");
        assert_eq!(s.inner_handles(), 0);
        assert_eq!(fs.open_handles(), 0);
    });
}
