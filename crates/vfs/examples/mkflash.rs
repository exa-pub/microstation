//! A flash file system image with files in it, as a station's `storage` partition holds them
//! (4 KiB blocks, the default configuration): what the emulator tests put on the flash.
//!
//!     cargo run --example mkflash --features flash -- OUT BYTES [NAME=FILE ...]
//!
//! `BYTES`: the partition's size; each `NAME=FILE` becomes `/NAME`.
use std::rc::Rc;

use futures_executor::block_on;
use vfs::flashfs::{FlashConfig, FlashFs};
use vfs::nor::RamNor;
use vfs::{FileSystem, NoClock, OpenFlags};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [out, bytes, files @ ..] = args.as_slice() else {
        eprintln!("usage: mkflash OUT BYTES [NAME=FILE ...]");
        std::process::exit(2);
    };
    let bytes = parse_size(bytes).expect("BYTES: a number (0x... or decimal)");
    let cfg = FlashConfig::default();
    let mut dev = RamNor::new(4096, bytes / 4096);
    FlashFs::format(&mut dev, &cfg).expect("format");
    let fs = match FlashFs::mount(dev, cfg, Rc::new(NoClock)) {
        Ok(fs) => fs,
        Err((e, _)) => panic!("mount: {e:?}"),
    };
    for spec in files {
        let (name, path) = spec.split_once('=').expect("NAME=FILE");
        let data = std::fs::read(path).unwrap_or_else(|e| panic!("{path}: {e}"));
        block_on(async {
            let fh = fs.open(&format!("/{name}"), OpenFlags::CREATE_TRUNC).await.unwrap();
            for chunk in data.chunks(4096) {
                let mut at = 0;
                while at < chunk.len() {
                    at += fs.write(fh, &chunk[at..]).await.unwrap();
                }
            }
            fs.close(fh).await.unwrap();
        });
    }
    std::fs::write(out, fs.unmount().image()).expect("write OUT");
}

fn parse_size(text: &str) -> Option<u32> {
    match text.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}
