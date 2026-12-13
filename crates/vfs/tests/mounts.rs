//! All backends mounted in one `Vfs`: routing, listings and handle lifetime.

use std::rc::Rc;

use futures_executor::block_on;
use vfs::devfs::mock::{MockNodes, PlayState};
use vfs::{
    DevConfig, DevFs, Error, FileSystem, FileType, InputEvent, MemFs, OpenFlags, OverlayFs, ProcFs,
    RomFile, RomFs, SeekFrom, Vfs,
};

static ROM: [RomFile; 3] = [
    RomFile {
        path: "/README.md",
        data: b"# Station\n",
    },
    RomFile {
        path: "/apps/clock/main.wasm",
        data: b"\0asm clock",
    },
    RomFile {
        path: "/dev/README",
        data: b"hidden by the /dev mount",
    },
];

struct Station {
    vfs: Vfs,
    mock: Rc<MockNodes>,
    flash: Rc<MemFs>,
    rom: Rc<RomFs>,
    tmp: Rc<MemFs>,
    dev: Rc<DevFs>,
    proc: Rc<ProcFs>,
}

/// The layout of the firmware: `/` = ROM overlaid by flash, `/tmp` = RAM,
/// `/dev` and `/proc` = device files.
fn station() -> Station {
    let mock = Rc::new(MockNodes::new());
    let flash = Rc::new(MemFs::new(1 << 20));
    let rom = Rc::new(RomFs::new(&ROM));
    let tmp = Rc::new(MemFs::new(1 << 20));
    let dev = Rc::new(DevFs::new(
        mock.clone(),
        DevConfig {
            mic_default_ms: 100,
            ..DevConfig::default()
        },
    ));
    let proc = Rc::new(ProcFs::new(mock.clone()));
    let vfs = Vfs::new(Rc::new(OverlayFs::new(flash.clone(), rom.clone())));
    vfs.mount("/tmp", tmp.clone());
    vfs.mount("/dev", dev.clone());
    vfs.mount("/proc", proc.clone());
    Station {
        vfs,
        mock,
        flash,
        rom,
        tmp,
        dev,
        proc,
    }
}

impl Station {
    fn assert_no_handles(&self) {
        assert_eq!(self.flash.open_handles(), 0, "flash");
        assert_eq!(self.rom.open_handles(), 0, "rom");
        assert_eq!(self.tmp.open_handles(), 0, "tmp");
        assert_eq!(self.dev.open_handles(), 0, "dev");
        assert_eq!(self.proc.open_handles(), 0, "proc");
        assert_eq!(self.mock.screen_holds(), 0);
        assert!(!self.mock.mic_active());
        assert!(!self.mock.speaker_active());
    }
}

async fn list(vfs: &Vfs, path: &str) -> Vec<(String, FileType)> {
    let mut dir = vfs.read_dir(path).await.unwrap();
    let mut v = Vec::new();
    while let Some(e) = dir.next().await.unwrap() {
        v.push((e.name, e.meta.kind));
    }
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

async fn cat(vfs: &Vfs, path: &str) -> Result<Vec<u8>, Error> {
    let f = vfs.open(path, OpenFlags::READ).await?;
    let mut out = Vec::new();
    let mut buf = [0u8; 300];
    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    f.close().await?;
    Ok(out)
}

/// `echo -n data > path` / `>> path`.
async fn redirect(vfs: &Vfs, path: &str, flags: OpenFlags, data: &[u8]) -> Result<(), Error> {
    let f = vfs.open(path, flags).await?;
    let written = f.write_all(data).await;
    let closed = f.close().await;
    written.and(closed)
}

/// `cp from to`, streamed.
async fn copy(vfs: &Vfs, from: &str, to: &str) -> Result<u64, Error> {
    let src = vfs.open(from, OpenFlags::READ).await?;
    let dst = vfs.open(to, OpenFlags::CREATE_TRUNC).await?;
    let mut buf = [0u8; 512];
    let mut total = 0;
    loop {
        let n = src.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        dst.write_all(&buf[..n]).await?;
        total += n as u64;
    }
    dst.close().await?;
    src.close().await?;
    Ok(total)
}

#[test]
fn root_listing_and_routing() {
    block_on(async {
        let s = station();
        let vfs = &s.vfs;
        use FileType::{Device, Dir, File};
        assert_eq!(
            list(vfs, "/").await,
            [
                ("README.md".to_string(), File),
                ("apps".to_string(), Dir),
                ("dev".to_string(), Dir),
                ("proc".to_string(), Dir),
                ("tmp".to_string(), Dir),
            ]
        );
        let dev = list(vfs, "/dev").await;
        assert_eq!(dev.len(), 12);
        assert!(dev.iter().all(|(_, k)| *k == Device));
        assert!(dev.iter().any(|(n, _)| n == "screen.png"));
        assert!(
            !dev.iter().any(|(n, _)| n == "README"),
            "the mount hides the ROM directory"
        );
        let proc = list(vfs, "/proc").await;
        assert_eq!(proc.len(), 6);
        assert!(proc.iter().all(|(_, k)| *k == Device));
        assert_eq!(list(vfs, "/tmp").await, []);
        assert_eq!(
            list(vfs, "/apps/clock").await,
            [("main.wasm".to_string(), File)]
        );

        assert!(vfs.stat("/dev").await.unwrap().is_dir());
        assert!(vfs.stat("/proc").await.unwrap().is_dir());
        assert_eq!(vfs.stat("/dev/null").await.unwrap().kind, Device);
        assert_eq!(vfs.stat("/proc/uptime").await.unwrap().kind, Device);
        assert_eq!(vfs.stat("/README.md").await.unwrap().kind, File);
        assert_eq!(vfs.stat("/dev/README").await, Err(Error::NotFound));
        assert_eq!(vfs.stat("/proc/nope").await, Err(Error::NotFound));
        assert_eq!(vfs.stat("/dev/../README.md").await.unwrap().size, 10);

        let names: Vec<_> = vfs
            .mounts()
            .into_iter()
            .map(|m| (m.path, m.fs_name))
            .collect();
        assert_eq!(
            names,
            [
                ("/".to_string(), "tmpfs"),
                ("/dev".to_string(), "devfs"),
                ("/proc".to_string(), "proc"),
                ("/tmp".to_string(), "tmpfs"),
            ]
        );
        assert_eq!(vfs.statvfs("/dev/null").await.unwrap().1.fs_name, "devfs");
        assert_eq!(vfs.statvfs("/proc/x").await.unwrap().1.fs_name, "proc");
        assert_eq!(vfs.statvfs("/apps").await.unwrap().0.total_bytes, 1 << 20);
        assert_eq!(vfs.mount_of("/dev/screen.bmp"), "/dev");

        // Structure changes are refused by the device mounts.
        assert_eq!(vfs.mkdir("/dev/x").await, Err(Error::PermissionDenied));
        assert_eq!(vfs.remove("/dev/null").await, Err(Error::PermissionDenied));
        assert_eq!(
            vfs.remove("/proc/uptime").await,
            Err(Error::PermissionDenied)
        );
        assert_eq!(
            vfs.rename("/dev/null", "/dev/void").await,
            Err(Error::PermissionDenied)
        );
        assert_eq!(
            vfs.rename("/dev/null", "/tmp/null").await,
            Err(Error::CrossDevice)
        );
        assert_eq!(
            vfs.rename("/README.md", "/tmp/r").await,
            Err(Error::CrossDevice)
        );
        assert_eq!(vfs.remove("/dev").await, Err(Error::Busy));
        assert_eq!(vfs.mkdir("/dev").await, Err(Error::Exists));
        assert_eq!(
            vfs.open("/dev/newnode", OpenFlags::CREATE_TRUNC)
                .await
                .err(),
            Some(Error::NotFound)
        );
        assert_eq!(
            vfs.open("/proc/uptime", OpenFlags::CREATE_TRUNC)
                .await
                .err(),
            Some(Error::PermissionDenied)
        );
        s.assert_no_handles();
    });
}

#[test]
fn shell_style_use_of_device_files() {
    block_on(async {
        let s = station();
        let vfs = &s.vfs;

        // echo "10 20" > /dev/touch ; echo b >> /dev/keys ; echo 40 > /dev/backlight
        redirect(vfs, "/dev/touch", OpenFlags::CREATE_TRUNC, b"10 20\n")
            .await
            .unwrap();
        redirect(vfs, "/dev/keys", OpenFlags::CREATE_APPEND, b"b\n")
            .await
            .unwrap();
        redirect(vfs, "/dev/backlight", OpenFlags::CREATE_TRUNC, b"40\n")
            .await
            .unwrap();
        assert_eq!(
            s.mock.inputs(),
            [
                InputEvent::Tap {
                    x: 10,
                    y: 20,
                    ms: 60
                },
                InputEvent::Key {
                    key: vfs::Key::B,
                    ms: 60
                }
            ]
        );
        assert_eq!(cat(vfs, "/dev/backlight").await.unwrap(), b"40\n");
        assert_eq!(
            redirect(vfs, "/dev/touch", OpenFlags::CREATE_TRUNC, b"999 0\n").await,
            Err(Error::Invalid)
        );

        // cp /dev/screen.bmp /tmp/s.bmp ; cp /dev/screen.png /shot.png (flash)
        assert_eq!(
            copy(vfs, "/dev/screen.bmp", "/tmp/s.bmp").await,
            Ok(230_454)
        );
        assert_eq!(vfs.stat("/tmp/s.bmp").await.unwrap().size, 230_454);
        let n = copy(vfs, "/dev/screen.png", "/shot.png").await.unwrap();
        assert!(n > 100 && n < 5_000, "{n}");
        assert_eq!(s.flash.stat("/shot.png").await.unwrap().size, n);
        let png = cat(vfs, "/shot.png").await.unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[png.len() - 8..], b"IEND\xAE\x42\x60\x82");

        // rec: echo 0.2 > /dev/mic.wav ; cp /dev/mic.wav /tmp/r.wav ; play it back.
        redirect(vfs, "/dev/mic.wav", OpenFlags::CREATE_TRUNC, b"0.2\n")
            .await
            .unwrap();
        assert_eq!(copy(vfs, "/dev/mic.wav", "/tmp/r.wav").await, Ok(44 + 6400));
        assert_eq!(copy(vfs, "/tmp/r.wav", "/dev/speaker").await, Ok(44 + 6400));
        let plays = s.mock.playbacks();
        assert_eq!(plays.len(), 1);
        assert_eq!(
            (plays[0].rate, plays[0].samples.len(), plays[0].state),
            (16_000, 3200, PlayState::Finished)
        );
        assert_eq!(plays[0].samples[100], s.mock.mic_sample(100));
        // The default duration (100 ms here) is back.
        assert_eq!(copy(vfs, "/dev/mic.wav", "/dev/null").await, Ok(44 + 3200));

        // /proc and the usual suspects.
        assert_eq!(cat(vfs, "/proc/uptime").await.unwrap(), b"123.45\n");
        assert!(cat(vfs, "/proc/meminfo")
            .await
            .unwrap()
            .starts_with(b"heap_internal_total"));
        assert_eq!(cat(vfs, "/dev/null").await.unwrap(), b"");
        assert_eq!(cat(vfs, "/dev/speaker").await, Err(Error::PermissionDenied));
        let f = vfs.open("/dev/urandom", OpenFlags::READ).await.unwrap();
        let mut key = [0u8; 16];
        assert_eq!(f.read_full(&mut key).await, Ok(16));
        assert_ne!(key, [0u8; 16]);
        assert_eq!(f.stat().await.unwrap().kind, FileType::Device);
        f.close().await.unwrap();

        // A seekable device through the File wrapper.
        let f = vfs.open("/dev/screen.raw", OpenFlags::READ).await.unwrap();
        assert_eq!(f.stat().await.unwrap().size, 153_600);
        assert_eq!(f.seek(SeekFrom::End(-2)).await, Ok(153_598));
        let mut px = [0u8; 4];
        assert_eq!(f.read_full(&mut px).await, Ok(2));
        assert_eq!(u16::from_le_bytes([px[0], px[1]]), s.mock.pixel(319, 239));
        f.close().await.unwrap();

        // The ROM overlay next to it: a built-in file is edited and reset.
        assert_eq!(cat(vfs, "/README.md").await.unwrap(), b"# Station\n");
        redirect(vfs, "/README.md", OpenFlags::CREATE_APPEND, b"more\n")
            .await
            .unwrap();
        assert_eq!(cat(vfs, "/README.md").await.unwrap(), b"# Station\nmore\n");
        vfs.remove("/README.md").await.unwrap();
        assert_eq!(cat(vfs, "/README.md").await.unwrap(), b"# Station\n");
        assert_eq!(vfs.remove("/README.md").await, Err(Error::ReadOnly));
        vfs.mkdir_all("/apps/clock/data/cache").await.unwrap();
        redirect(
            vfs,
            "/apps/clock/data/cache/x",
            OpenFlags::CREATE_TRUNC,
            b"1",
        )
        .await
        .unwrap();
        assert_eq!(
            list(vfs, "/apps/clock").await,
            [
                ("data".to_string(), FileType::Dir),
                ("main.wasm".to_string(), FileType::File)
            ]
        );
        s.assert_no_handles();
    });
}

#[test]
fn dropped_files_release_the_hardware() {
    block_on(async {
        let s = station();
        let vfs = &s.vfs;
        // A task that is cancelled drops its File without closing it.
        let rec = vfs.open("/dev/mic.wav", OpenFlags::READ).await.unwrap();
        let mut buf = [0u8; 100];
        rec.read(&mut buf).await.unwrap();
        rec.read(&mut buf).await.unwrap();
        assert!(s.mock.mic_active());
        assert_eq!(
            vfs.open("/dev/mic.wav", OpenFlags::READ).await.err(),
            Some(Error::Busy)
        );
        drop(rec);
        assert!(!s.mock.mic_active());

        let play = vfs
            .open("/dev/speaker", OpenFlags::CREATE_TRUNC)
            .await
            .unwrap();
        play.write_all(&[1, 0, 2, 0, 3, 0, 4, 0]).await.unwrap();
        assert!(s.mock.speaker_active());
        drop(play);
        assert!(!s.mock.speaker_active());
        assert_eq!(s.mock.playbacks()[0].state, PlayState::Aborted);

        let shot = vfs.open("/dev/screen.png", OpenFlags::READ).await.unwrap();
        let bmp = vfs.open("/dev/screen.bmp", OpenFlags::READ).await.unwrap();
        shot.read(&mut buf).await.unwrap();
        assert_eq!(s.mock.screen_holds(), 2);
        drop(shot);
        drop(bmp);
        let dir = vfs.read_dir("/dev").await.unwrap();
        let proc_dir = vfs.read_dir("/proc").await.unwrap();
        let root = vfs.read_dir("/").await.unwrap();
        let uptime = vfs.open("/proc/uptime", OpenFlags::READ).await.unwrap();
        drop((dir, proc_dir, root, uptime));
        s.assert_no_handles();

        // Everything is usable again.
        assert_eq!(copy(vfs, "/dev/mic.wav", "/dev/null").await, Ok(44 + 3200));
        redirect(vfs, "/dev/speaker", OpenFlags::CREATE_TRUNC, &[5, 0, 6, 0])
            .await
            .unwrap();
        assert_eq!(s.mock.playbacks()[1].samples, [5, 6]);
        s.assert_no_handles();
    });
}

#[test]
fn plain_memfs_root() {
    block_on(async {
        // Without an overlay: a MemFs root with the device mounts.
        let mock = Rc::new(MockNodes::with_screen(16, 8));
        let root = Rc::new(MemFs::new(1 << 16));
        let vfs = Vfs::new(root.clone());
        vfs.mount(
            "/dev",
            Rc::new(DevFs::new(mock.clone(), DevConfig::default())),
        );
        vfs.mount("/proc", Rc::new(ProcFs::new(mock.clone())));
        vfs.mount("/rom", Rc::new(RomFs::new(&ROM)));
        redirect(&vfs, "/note.txt", OpenFlags::CREATE_TRUNC, b"hi")
            .await
            .unwrap();
        let names: Vec<String> = list(&vfs, "/").await.into_iter().map(|e| e.0).collect();
        assert_eq!(names, ["dev", "note.txt", "proc", "rom"]);
        assert_eq!(copy(&vfs, "/dev/screen.raw", "/screen.raw").await, Ok(256));
        assert_eq!(root.stat("/screen.raw").await.unwrap().size, 256);
        assert_eq!(cat(&vfs, "/rom/README.md").await.unwrap(), b"# Station\n");
        assert_eq!(
            cat(&vfs, "/rom/dev/README").await.unwrap(),
            b"hidden by the /dev mount"
        );
        assert_eq!(
            redirect(&vfs, "/rom/README.md", OpenFlags::CREATE_TRUNC, b"x").await,
            Err(Error::ReadOnly)
        );
        assert_eq!(vfs.remove("/rom/README.md").await, Err(Error::ReadOnly));
        assert_eq!(
            cat(&vfs, "/proc/version").await.unwrap(),
            b"station-mock 0.0.0\n"
        );
        redirect(&vfs, "/dev/touch", OpenFlags::CREATE_TRUNC, b"15 7")
            .await
            .unwrap();
        assert_eq!(
            mock.inputs(),
            [InputEvent::Tap {
                x: 15,
                y: 7,
                ms: 60
            }]
        );
        assert_eq!(
            redirect(&vfs, "/dev/touch", OpenFlags::CREATE_TRUNC, b"16 7").await,
            Err(Error::Invalid)
        );
        assert!(vfs.unmount("/dev"));
        assert_eq!(vfs.stat("/dev/null").await, Err(Error::NotFound));
    });
}
