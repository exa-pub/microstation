//! Build step of the station's own receive path (`src/wifi/ownrx.rs`, ESP32 only, off with the
//! feature `blob-rx`): copies of two objects of Espressif's WiFi libraries in which a few
//! symbols are weakened or renamed, so that functions of ours take their place at link time.
//!
//! * weakened: the object's own definition stays but loses against a strong one of ours, and
//!   every reference to the name — also the object's calls to itself — reaches ours;
//! * renamed (same length, in place in the string table): the library's function stays
//!   callable under the new name, and the old name is free for a wrapper of ours.
//!
//! The patched objects are given to the linker as `-l:NAME.o` ahead of the libraries; every
//! symbol they define is then defined before the linker looks into the archives, so it never
//! takes the original members out of them. Nothing else
//! of the libraries changes. The libraries are read from cargo's registry copy of
//! `esp-wifi-sys-esp32` (the version below); a library that is not the analysed one is refused
//! by the sizes of the patched functions.
use std::{
    fs,
    path::{Path, PathBuf},
};

/// The crate whose libraries are patched (must be the version in the lock file).
const SYS_CRATE: &str = "esp-wifi-sys-esp32-0.3.0";

enum Kind {
    Weaken,
    Rename(&'static str),
}

struct Op {
    lib: &'static str,
    member: &'static str,
    symbol: &'static str,
    /// The function's size in the analysed library (a guard against another version).
    size: u32,
    kind: Kind,
}

const OPS: &[Op] = &[
    // the descriptor ring: ours (allocation, recycling) and its processing (`ownrx`)
    Op {
        lib: "pp",
        member: "wdev.o",
        symbol: "wdevProcessRxSucDataAll",
        size: 0xd2,
        kind: Kind::Weaken,
    },
    Op {
        lib: "pp",
        member: "wdev.o",
        symbol: "wDev_AppendRxBlocks",
        size: 0x128,
        kind: Kind::Weaken,
    },
    Op {
        lib: "pp",
        member: "wdev.o",
        symbol: "wDev_Rxbuf_Init",
        size: 0x1f2,
        kind: Kind::Weaken,
    },
    Op {
        lib: "pp",
        member: "wdev.o",
        symbol: "wDev_Rxbuf_Deinit",
        size: 0x61,
        kind: Kind::Weaken,
    },
    // the supplicant installs a key: wrapped, to reset the replay counters of the fast path
    Op {
        lib: "net80211",
        member: "ieee80211_supplicant.o",
        symbol: "esp_wifi_set_sta_key_internal",
        size: 0x60,
        kind: Kind::Rename("blb_wifi_set_sta_key_internal"),
    },
];

/// Writes the patched objects to `out` and returns their paths.
pub fn run(out: &Path) -> Result<Vec<PathBuf>, String> {
    let libs = find_libs()?;
    let mut done = Vec::new();
    let mut members: Vec<(&str, &str)> = OPS.iter().map(|o| (o.lib, o.member)).collect();
    members.dedup();
    for (lib, member) in members {
        let path = libs.join(format!("lib{lib}.a"));
        println!("cargo:rerun-if-changed={}", path.display());
        let archive = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut obj = ar_member(&archive, member)
            .ok_or_else(|| format!("{member} not in {}", path.display()))?
            .to_vec();
        for op in OPS.iter().filter(|o| o.lib == lib && o.member == member) {
            patch(&mut obj, op).map_err(|e| format!("{member}: {}: {e}", op.symbol))?;
        }
        let dst = out.join(format!("ownrx-{lib}-{member}"));
        fs::write(&dst, &obj).map_err(|e| format!("{}: {e}", dst.display()))?;
        done.push(dst);
    }
    Ok(done)
}

fn find_libs() -> Result<PathBuf, String> {
    let home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo")))
        .ok_or("neither CARGO_HOME nor HOME is set")?;
    let src = home.join("registry").join("src");
    let dirs = fs::read_dir(&src).map_err(|e| format!("{}: {e}", src.display()))?;
    for d in dirs.flatten() {
        let libs = d.path().join(SYS_CRATE).join("libs");
        if libs.join("libpp.a").is_file() {
            return Ok(libs);
        }
    }
    Err(format!(
        "{SYS_CRATE} not found under {} (the own receive path patches its libraries; \
         build with the feature `blob-rx` to do without)",
        src.display()
    ))
}

/// The data of member `name` of a GNU archive.
fn ar_member<'a>(ar: &'a [u8], name: &str) -> Option<&'a [u8]> {
    if !ar.starts_with(b"!<arch>\n") {
        return None;
    }
    let mut pos = 8;
    // GNU long names: "//" holds them, a member named "/N" has the one at offset N
    let mut long: &[u8] = &[];
    while pos + 60 <= ar.len() {
        let hdr = &ar[pos..pos + 60];
        let id = core::str::from_utf8(&hdr[..16]).ok()?.trim_end();
        let size: usize = core::str::from_utf8(&hdr[48..58])
            .ok()?
            .trim()
            .parse()
            .ok()?;
        let data = ar.get(pos + 60..pos + 60 + size)?;
        let member = if id == "//" {
            long = data;
            None
        } else if let Some(n) = id.strip_prefix('/').and_then(|n| n.parse::<usize>().ok()) {
            let s = long.get(n..)?;
            let end = s.iter().position(|&c| c == b'/' || c == b'\n')?;
            core::str::from_utf8(&s[..end]).ok()
        } else {
            id.strip_suffix('/')
        };
        if member == Some(name) {
            return Some(data);
        }
        pos += 60 + size + (size & 1);
    }
    None
}

fn u16_at(b: &[u8], o: usize) -> usize {
    u16::from_le_bytes([b[o], b[o + 1]]) as usize
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// Applies one operation to a relocatable ELF32 little-endian object.
fn patch(obj: &mut [u8], op: &Op) -> Result<(), String> {
    if !obj.starts_with(b"\x7fELF\x01\x01") {
        return Err("not an ELF32 LE object".into());
    }
    let shoff = u32_at(obj, 0x20) as usize;
    let shentsize = u16_at(obj, 0x2e);
    let shnum = u16_at(obj, 0x30);
    let sh = |i: usize| shoff + i * shentsize;
    let symtab = (0..shnum)
        .find(|&i| u32_at(obj, sh(i) + 4) == 2)
        .ok_or("no symbol table")?;
    let (sym_off, sym_size) = (
        u32_at(obj, sh(symtab) + 16) as usize,
        u32_at(obj, sh(symtab) + 20) as usize,
    );
    let strtab = u32_at(obj, sh(symtab) + 24) as usize;
    let (str_off, str_size) = (
        u32_at(obj, sh(strtab) + 16) as usize,
        u32_at(obj, sh(strtab) + 20) as usize,
    );
    let name_at = |obj: &[u8], n: usize| -> String {
        let s = &obj[str_off + n..str_off + str_size];
        let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
        String::from_utf8_lossy(&s[..end]).into_owned()
    };
    let count = sym_size / 16;
    let mut found = None;
    for i in 0..count {
        let e = sym_off + i * 16;
        if name_at(obj, u32_at(obj, e) as usize) == op.symbol {
            found = Some(e);
        }
    }
    let e = found.ok_or("symbol not found")?;
    let info = obj[e + 12];
    let (bind, typ) = (info >> 4, info & 0xf);
    if bind != 1 || typ != 2 || u16_at(obj, e + 14) == 0 {
        return Err(format!("not a defined global function (info {info:#x})"));
    }
    let size = u32_at(obj, e + 8);
    if size != op.size {
        return Err(format!(
            "size {size:#x}, the analysed library has {:#x}: another library version",
            op.size
        ));
    }
    match op.kind {
        Kind::Weaken => obj[e + 12] = (2 << 4) | typ,
        Kind::Rename(new) => {
            if new.len() != op.symbol.len() {
                return Err("a rename must keep the length".into());
            }
            let n = u32_at(obj, e) as usize;
            // no other symbol may share these bytes of the string table (suffix merging), and
            // the new name must not exist
            for i in 0..count {
                let o = sym_off + i * 16;
                let m = u32_at(obj, o) as usize;
                if o != e && m >= n && m < n + op.symbol.len() {
                    return Err("its name is shared with another symbol".into());
                }
                if name_at(obj, m) == new {
                    return Err(format!("{new} exists already"));
                }
            }
            obj[str_off + n..str_off + n + new.len()].copy_from_slice(new.as_bytes());
        }
    }
    Ok(())
}
