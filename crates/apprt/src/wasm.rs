//! A small reader for the outer structure of a `.wasm` binary.
//!
//! It does not validate code (the engine does that); it extracts what the embedder needs
//! *before* paying for translation: the manifest, the memory request, counts for the limit
//! checks and the import list. It never allocates more than the import list.

use crate::abi::{ENTRY, MANIFEST_SECTION, MEMORY_IMPORT};
use alloc::string::String;
use alloc::vec::Vec;

/// Why a binary could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// Not a wasm binary (bad magic or version).
    NotWasm,
    /// Truncated or inconsistent section structure.
    Malformed,
}

/// Kind of an import.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportKind {
    Func,
    Table,
    Memory,
    Global,
    Tag,
}

/// One import of the module.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Import<'a> {
    pub module: &'a str,
    pub name: &'a str,
    pub kind: ImportKind,
}

/// The linear memory a module asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryInfo {
    /// Initial size in bytes.
    pub initial_bytes: u64,
    /// Declared maximum in bytes, if any.
    pub max_bytes: Option<u64>,
    /// Page size in bytes: 65536, or 1 with the custom-page-sizes proposal.
    pub page_size: u32,
    /// The memory is imported as `env.memory` (the embedder may supply the buffer).
    pub imported: bool,
}

/// Summary of a module, produced by [`inspect`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleInfo<'a> {
    pub wasm_bytes: usize,
    pub manifest: Manifest,
    pub memory: Option<MemoryInfo>,
    pub memories: u32,
    pub imports: Vec<Import<'a>>,
    /// Functions defined in the module (imports not counted).
    pub functions: u32,
    pub globals: u32,
    pub tables: u32,
    /// Sum of the initial sizes of all tables.
    pub table_elements: u32,
    pub data_segments: u32,
    pub element_segments: u32,
    /// Size of the code section in bytes.
    pub code_bytes: u32,
    /// Size of the data section in bytes.
    pub data_bytes: u32,
    pub has_start: bool,
    /// The module exports a function named `app_main`.
    pub has_entry: bool,
}

/// App metadata from the `m5.manifest` custom section: `key=value` lines.
///
/// Known keys: `name` (short identifier), `version`, `api` (minimum API minor version the app
/// needs), `fullscreen` (`1`: the app wants the whole screen, e.g. a screensaver), `desc`.
/// Unknown keys are kept and available through [`Manifest::get`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Manifest {
    raw: String,
}

impl Manifest {
    /// Longest manifest kept, in bytes.
    pub const MAX_BYTES: usize = 1024;

    /// Builds a manifest from the raw section text.
    pub fn parse(text: &str) -> Manifest {
        let mut end = text.len().min(Self::MAX_BYTES);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        Manifest {
            raw: String::from(&text[..end]),
        }
    }

    /// The raw `key=value` text.
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// Value of a key (the last occurrence wins).
    pub fn get(&self, key: &str) -> Option<&str> {
        self.raw
            .split(['\n', '\0'])
            .filter_map(|l| l.split_once('='))
            .filter(|(k, _)| k.trim() == key)
            .map(|(_, v)| v.trim())
            .next_back()
    }

    /// App name, empty if not declared.
    pub fn name(&self) -> &str {
        self.get("name").unwrap_or("")
    }

    /// Minimum API minor version the app requires (1 if not declared).
    pub fn api(&self) -> i32 {
        self.get("api").and_then(|v| v.parse().ok()).unwrap_or(1)
    }

    /// The app asks for the whole screen.
    pub fn fullscreen(&self) -> bool {
        matches!(self.get("fullscreen"), Some("1" | "true" | "yes"))
    }
}

pub(crate) struct Reader<'a> {
    pub buf: &'a [u8],
    pub pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }
    pub fn done(&self) -> bool {
        self.pos >= self.buf.len()
    }
    pub fn byte(&mut self) -> Result<u8, ParseError> {
        let b = *self.buf.get(self.pos).ok_or(ParseError::Malformed)?;
        self.pos += 1;
        Ok(b)
    }
    pub fn bytes(&mut self, n: usize) -> Result<&'a [u8], ParseError> {
        let end = self.pos.checked_add(n).ok_or(ParseError::Malformed)?;
        let s = self.buf.get(self.pos..end).ok_or(ParseError::Malformed)?;
        self.pos = end;
        Ok(s)
    }
    pub fn leb_u64(&mut self) -> Result<u64, ParseError> {
        let mut v = 0u64;
        let mut shift = 0;
        loop {
            let b = self.byte()?;
            if shift >= 64 {
                return Err(ParseError::Malformed);
            }
            v |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 {
                return Ok(v);
            }
            shift += 7;
        }
    }
    pub fn leb_u32(&mut self) -> Result<u32, ParseError> {
        u32::try_from(self.leb_u64()?).map_err(|_| ParseError::Malformed)
    }
    pub fn name(&mut self) -> Result<&'a str, ParseError> {
        let n = self.leb_u32()? as usize;
        core::str::from_utf8(self.bytes(n)?).map_err(|_| ParseError::Malformed)
    }
    /// Parses `limits` and returns (min, max, page_size).
    fn limits(&mut self) -> Result<(u64, Option<u64>, u32), ParseError> {
        let flags = self.byte()?;
        let min = self.leb_u64()?;
        let max = if flags & 1 != 0 {
            Some(self.leb_u64()?)
        } else {
            None
        };
        let page = if flags & 8 != 0 {
            let log2 = self.leb_u32()?;
            if log2 > 16 {
                return Err(ParseError::Malformed);
            }
            1u32 << log2
        } else {
            65536
        };
        Ok((min, max, page))
    }
    fn table_type(&mut self) -> Result<u32, ParseError> {
        let mut b = self.byte()?;
        if b == 0x40 {
            // table with an initialiser expression: `0x40 0x00 reftype limits expr`
            self.byte()?;
            b = self.byte()?;
        }
        if b == 0x63 || b == 0x64 {
            self.leb_u64()?; // (ref null? ht)
        }
        let (min, _, _) = self.limits()?;
        Ok(u32::try_from(min).unwrap_or(u32::MAX))
    }
}

fn memory_info(r: &mut Reader<'_>, imported: bool) -> Result<MemoryInfo, ParseError> {
    let (min, max, page) = r.limits()?;
    Ok(MemoryInfo {
        initial_bytes: min.saturating_mul(page as u64),
        max_bytes: max.map(|m| m.saturating_mul(page as u64)),
        page_size: page,
        imported,
    })
}

/// `(section id, payload, start offset of the section)`.
type Section<'a> = Result<(u8, &'a [u8], usize), ParseError>;

/// Iterates the sections of a binary.
pub(crate) fn sections(wasm: &[u8]) -> Result<impl Iterator<Item = Section<'_>>, ParseError> {
    if wasm.len() < 8 || &wasm[0..4] != b"\0asm" || wasm[4..8] != [1, 0, 0, 0] {
        return Err(ParseError::NotWasm);
    }
    let mut r = Reader::new(wasm);
    r.pos = 8;
    let mut failed = false;
    Ok(core::iter::from_fn(move || {
        if failed || r.done() {
            return None;
        }
        let start = r.pos;
        let item = (|| {
            let id = r.byte()?;
            let size = r.leb_u32()? as usize;
            Ok((id, r.bytes(size)?, start))
        })();
        failed = item.is_err();
        Some(item)
    }))
}

/// Reads the summary of a module without translating it. Cheap: one pass over the section
/// headers plus the import, memory and export sections.
pub fn inspect(wasm: &[u8]) -> Result<ModuleInfo<'_>, ParseError> {
    let mut info = ModuleInfo {
        wasm_bytes: wasm.len(),
        manifest: Manifest::default(),
        memory: None,
        memories: 0,
        imports: Vec::new(),
        functions: 0,
        globals: 0,
        tables: 0,
        table_elements: 0,
        data_segments: 0,
        element_segments: 0,
        code_bytes: 0,
        data_bytes: 0,
        has_start: false,
        has_entry: false,
    };
    let mut manifest = String::new();
    for section in sections(wasm)? {
        let (id, payload, _) = section?;
        let mut r = Reader::new(payload);
        match id {
            0 => {
                if r.name()? == MANIFEST_SECTION {
                    let text = core::str::from_utf8(&payload[r.pos..])
                        .map_err(|_| ParseError::Malformed)?;
                    manifest.push_str(text);
                    if !manifest.ends_with('\n') {
                        manifest.push('\n');
                    }
                }
            }
            2 => {
                let n = r.leb_u32()?;
                for _ in 0..n {
                    let module = r.name()?;
                    let name = r.name()?;
                    let kind = match r.byte()? {
                        0 => {
                            r.leb_u32()?;
                            ImportKind::Func
                        }
                        1 => {
                            let min = r.table_type()?;
                            info.tables += 1;
                            info.table_elements = info.table_elements.saturating_add(min);
                            ImportKind::Table
                        }
                        2 => {
                            let m = memory_info(&mut r, (module, name) == MEMORY_IMPORT)?;
                            info.memories += 1;
                            info.memory.get_or_insert(m);
                            ImportKind::Memory
                        }
                        3 => {
                            r.bytes(2)?;
                            info.globals += 1;
                            ImportKind::Global
                        }
                        4 => {
                            r.byte()?;
                            r.leb_u32()?;
                            ImportKind::Tag
                        }
                        _ => return Err(ParseError::Malformed),
                    };
                    info.imports.push(Import { module, name, kind });
                }
            }
            3 => info.functions = r.leb_u32()?,
            4 => {
                let n = r.leb_u32()?;
                info.tables = info.tables.saturating_add(n);
                // Only the first table's size is read precisely (initialiser expressions of
                // later ones would need an expression parser); the engine re-checks at run time.
                if n > 0 {
                    let min = r.table_type()?;
                    info.table_elements = info.table_elements.saturating_add(min);
                }
            }
            5 => {
                let n = r.leb_u32()?;
                info.memories = info.memories.saturating_add(n);
                if n > 0 {
                    let m = memory_info(&mut r, false)?;
                    info.memory.get_or_insert(m);
                }
            }
            6 => info.globals = info.globals.saturating_add(r.leb_u32()?),
            7 => {
                let n = r.leb_u32()?;
                for _ in 0..n {
                    let name = r.name()?;
                    let kind = r.byte()?;
                    r.leb_u32()?;
                    if kind == 0 && name == ENTRY {
                        info.has_entry = true;
                    }
                }
            }
            8 => info.has_start = true,
            9 => info.element_segments = r.leb_u32()?,
            10 => info.code_bytes = payload.len() as u32,
            11 => {
                info.data_segments = r.leb_u32()?;
                info.data_bytes = payload.len() as u32;
            }
            _ => {}
        }
    }
    info.manifest = Manifest::parse(&manifest);
    Ok(info)
}

/// Returns a copy of the binary without custom sections, except those named in `keep`
/// (used by the build server to drop `name`, `producers`, ... but keep `m5.manifest`).
pub fn strip_custom_sections(wasm: &[u8], keep: &[&str]) -> Result<Vec<u8>, ParseError> {
    let mut out = Vec::with_capacity(wasm.len());
    out.extend_from_slice(wasm.get(..8).ok_or(ParseError::NotWasm)?);
    let mut prev_end = 8;
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for section in sections(wasm)? {
        let (id, payload, start) = section?;
        let end = payload.as_ptr() as usize - wasm.as_ptr() as usize + payload.len();
        let keep_it = if id == 0 {
            let mut r = Reader::new(payload);
            let name = r.name()?;
            keep.contains(&name)
        } else {
            true
        };
        if keep_it {
            ranges.push((start, end));
        }
        prev_end = end;
    }
    if prev_end != wasm.len() {
        return Err(ParseError::Malformed);
    }
    for (s, e) in ranges {
        out.extend_from_slice(&wasm[s..e]);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leb(mut v: u32, out: &mut Vec<u8>) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
    }

    fn section(id: u8, body: &[u8], out: &mut Vec<u8>) {
        out.push(id);
        leb(body.len() as u32, out);
        out.extend_from_slice(body);
    }

    fn sample() -> Vec<u8> {
        let mut w = b"\0asm\x01\0\0\0".to_vec();
        // import section: m5_v1.frame (func type 0), env.memory {min 8192, max 8192, page 1}
        let mut imp = alloc::vec![2];
        imp.extend_from_slice(b"\x05m5_v1\x05frame\x00\x00");
        imp.extend_from_slice(b"\x03env\x06memory\x02\x09");
        leb(8192, &mut imp);
        leb(8192, &mut imp);
        imp.push(0);
        section(2, &imp, &mut w);
        section(3, &[2, 0, 0], &mut w);
        // export "app_main" func 1
        section(7, b"\x01\x08app_main\x00\x01", &mut w);
        section(0, b"\x04namejunk", &mut w);
        section(0, b"\x0bm5.manifestname=demo\nfullscreen=1\n", &mut w);
        section(0, b"\x0bm5.manifestapi=1\n", &mut w);
        w
    }

    #[test]
    fn inspects_header() {
        let w = sample();
        let i = inspect(&w).unwrap();
        assert_eq!(i.functions, 2);
        assert!(i.has_entry && !i.has_start);
        assert_eq!(
            i.memory,
            Some(MemoryInfo {
                initial_bytes: 8192,
                max_bytes: Some(8192),
                page_size: 1,
                imported: true
            })
        );
        assert_eq!(i.imports.len(), 2);
        assert_eq!(i.imports[0].name, "frame");
        assert_eq!(i.manifest.name(), "demo");
        assert!(i.manifest.fullscreen());
        assert_eq!(i.manifest.api(), 1);
        assert_eq!(i.manifest.get("nope"), None);
    }

    #[test]
    fn strips_custom_sections() {
        let w = sample();
        let s = strip_custom_sections(&w, &[MANIFEST_SECTION]).unwrap();
        assert!(s.len() < w.len());
        let i = inspect(&s).unwrap();
        assert_eq!(i.manifest.name(), "demo");
        assert!(!s.windows(4).any(|x| x == b"junk"));
        let bare = strip_custom_sections(&w, &[]).unwrap();
        assert_eq!(bare.len(), w.len() - 11 - 37 - 20);
        assert_eq!(inspect(&bare).unwrap().manifest.raw(), "");
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(inspect(b"hello").unwrap_err(), ParseError::NotWasm);
        assert_eq!(
            inspect(b"\0asm\x02\0\0\0").unwrap_err(),
            ParseError::NotWasm
        );
        let mut w = sample();
        w.truncate(w.len() - 3);
        assert_eq!(inspect(&w).unwrap_err(), ParseError::Malformed);
        // fuzz: no panics on arbitrary truncation / bit flips
        let w = sample();
        for cut in 0..w.len() {
            let _ = inspect(&w[..cut]);
            let mut m = w.clone();
            m[cut] ^= 0xff;
            let _ = inspect(&m);
            let _ = strip_custom_sections(&m, &[]);
        }
    }
}
