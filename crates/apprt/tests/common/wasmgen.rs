//! Minimal writer for wasm binaries, to build exact (often invalid or hostile) modules.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum T {
    I32,
    I64,
}

impl T {
    fn byte(self) -> u8 {
        match self {
            T::I32 => 0x7f,
            T::I64 => 0x7e,
        }
    }
}

pub fn leb_u(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

pub fn leb_i(mut v: i64, out: &mut Vec<u8>) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        let done = (v == 0 && b & 0x40 == 0) || (v == -1 && b & 0x40 != 0);
        out.push(if done { b } else { b | 0x80 });
        if done {
            return;
        }
    }
}

fn name(s: &str, out: &mut Vec<u8>) {
    leb_u(s.len() as u64, out);
    out.extend_from_slice(s.as_bytes());
}

fn section(id: u8, body: &[u8], out: &mut Vec<u8>) {
    out.push(id);
    leb_u(body.len() as u64, out);
    out.extend_from_slice(body);
}

/// Where the linear memory comes from.
#[derive(Clone, Copy, Debug)]
pub enum Mem {
    None,
    /// Defined by the module: `(min, max)` in units of `page` bytes (65536 or 1).
    Defined {
        min: u32,
        max: Option<u32>,
        page: u32,
    },
    /// Imported as `env.memory`.
    Imported {
        min: u32,
        max: Option<u32>,
        page: u32,
    },
}

#[derive(Clone, Debug)]
pub struct Import {
    pub module: String,
    pub name: String,
    pub params: Vec<T>,
    pub result: Option<T>,
}

/// A module with any number of function imports and local functions. Function indices: imports
/// first (in order), then local functions (in order).
#[derive(Clone, Debug)]
pub struct Module {
    pub imports: Vec<Import>,
    pub mem: Mem,
    /// Local functions of type `() -> ()`: raw body bytes (locals vector + code, without the
    /// size prefix and with the final `end`).
    pub funcs: Vec<Vec<u8>>,
    /// `(export name, local function index)`.
    pub exports: Vec<(String, u32)>,
    pub start: Option<u32>,
    pub globals: u32,
    /// `(initial, max)` elements of a funcref table.
    pub table: Option<(u32, Option<u32>)>,
    pub customs: Vec<(String, Vec<u8>)>,
    /// Active data segments `(offset, bytes)`.
    pub data: Vec<(u32, Vec<u8>)>,
}

impl Default for Module {
    fn default() -> Self {
        Module {
            imports: Vec::new(),
            mem: Mem::Defined {
                min: 1,
                max: Some(1),
                page: 65536,
            },
            funcs: Vec::new(),
            exports: Vec::new(),
            start: None,
            globals: 0,
            table: None,
            customs: Vec::new(),
            data: Vec::new(),
        }
    }
}

fn limits(min: u32, max: Option<u32>, page: u32, out: &mut Vec<u8>) {
    let custom = page != 65536;
    out.push(max.is_some() as u8 | if custom { 8 } else { 0 });
    leb_u(min as u64, out);
    if let Some(m) = max {
        leb_u(m as u64, out);
    }
    if custom {
        leb_u(page.trailing_zeros() as u64, out);
    }
}

impl Module {
    /// A module whose `app_main` has the given body.
    pub fn with_main(body: Vec<u8>) -> Module {
        Module {
            funcs: vec![body],
            exports: vec![("app_main".into(), 0)],
            ..Module::default()
        }
    }

    /// Adds an `m5_v1` import and returns its function index.
    pub fn import(&mut self, name: &str, params: &[T], result: Option<T>) -> u32 {
        self.imports.push(Import {
            module: "m5_v1".into(),
            name: name.into(),
            params: params.to_vec(),
            result,
        });
        self.imports.len() as u32 - 1
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut w = b"\0asm\x01\0\0\0".to_vec();
        // types: one per import, plus `() -> ()` last
        let mut b = Vec::new();
        leb_u(self.imports.len() as u64 + 1, &mut b);
        for i in &self.imports {
            b.push(0x60);
            leb_u(i.params.len() as u64, &mut b);
            b.extend(i.params.iter().map(|t| t.byte()));
            leb_u(i.result.is_some() as u64, &mut b);
            b.extend(i.result.iter().map(|t| t.byte()));
        }
        b.extend_from_slice(&[0x60, 0, 0]);
        section(1, &b, &mut w);
        let unit_type = self.imports.len() as u64;

        let mut b = Vec::new();
        let n_imports = self.imports.len() + matches!(self.mem, Mem::Imported { .. }) as usize;
        leb_u(n_imports as u64, &mut b);
        for (idx, i) in self.imports.iter().enumerate() {
            name(&i.module, &mut b);
            name(&i.name, &mut b);
            b.push(0);
            leb_u(idx as u64, &mut b);
        }
        if let Mem::Imported { min, max, page } = self.mem {
            name("env", &mut b);
            name("memory", &mut b);
            b.push(2);
            limits(min, max, page, &mut b);
        }
        if n_imports > 0 {
            section(2, &b, &mut w);
        }

        let mut b = Vec::new();
        leb_u(self.funcs.len() as u64, &mut b);
        for _ in &self.funcs {
            leb_u(unit_type, &mut b);
        }
        section(3, &b, &mut w);

        if let Some((min, max)) = self.table {
            let mut b = vec![1, 0x70];
            limits(min, max, 65536, &mut b);
            section(4, &b, &mut w);
        }
        if let Mem::Defined { min, max, page } = self.mem {
            let mut b = vec![1];
            limits(min, max, page, &mut b);
            section(5, &b, &mut w);
        }
        if self.globals > 0 {
            let mut b = Vec::new();
            leb_u(self.globals as u64, &mut b);
            for _ in 0..self.globals {
                b.extend_from_slice(&[0x7f, 1, 0x41, 0, 0x0b]); // (mut i32) = 0
            }
            section(6, &b, &mut w);
        }
        let mut b = Vec::new();
        let export_mem = matches!(self.mem, Mem::Defined { .. });
        leb_u(self.exports.len() as u64 + export_mem as u64, &mut b);
        for (n, f) in &self.exports {
            name(n, &mut b);
            b.push(0);
            leb_u(self.imports.len() as u64 + *f as u64, &mut b);
        }
        if export_mem {
            name("memory", &mut b);
            b.extend_from_slice(&[2, 0]);
        }
        section(7, &b, &mut w);
        if let Some(f) = self.start {
            let mut b = Vec::new();
            leb_u(self.imports.len() as u64 + f as u64, &mut b);
            section(8, &b, &mut w);
        }
        let mut b = Vec::new();
        leb_u(self.funcs.len() as u64, &mut b);
        for f in &self.funcs {
            leb_u(f.len() as u64, &mut b);
            b.extend_from_slice(f);
        }
        section(10, &b, &mut w);
        if !self.data.is_empty() {
            let mut b = Vec::new();
            leb_u(self.data.len() as u64, &mut b);
            for (off, bytes) in &self.data {
                b.extend_from_slice(&[0, 0x41]);
                leb_i(*off as i64, &mut b);
                b.push(0x0b);
                leb_u(bytes.len() as u64, &mut b);
                b.extend_from_slice(bytes);
            }
            section(11, &b, &mut w);
        }
        for (n, data) in &self.customs {
            let mut b = Vec::new();
            name(n, &mut b);
            b.extend_from_slice(data);
            section(0, &b, &mut w);
        }
        w
    }
}

/// Code builder for function bodies.
#[derive(Default, Clone)]
pub struct Code(pub Vec<u8>);

impl Code {
    pub fn new() -> Code {
        Code(vec![0]) // no locals
    }
    pub fn i32(mut self, v: i32) -> Self {
        self.0.push(0x41);
        leb_i(v as i64, &mut self.0);
        self
    }
    pub fn i64(mut self, v: i64) -> Self {
        self.0.push(0x42);
        leb_i(v, &mut self.0);
        self
    }
    pub fn call(mut self, func: u32) -> Self {
        self.0.push(0x10);
        leb_u(func as u64, &mut self.0);
        self
    }
    pub fn drop_(mut self) -> Self {
        self.0.push(0x1a);
        self
    }
    /// `loop ... br 0 end`: wraps what `f` emits in an endless loop.
    pub fn forever(mut self, f: impl FnOnce(Code) -> Code) -> Self {
        self.0.extend_from_slice(&[0x03, 0x40]);
        self = f(self);
        self.0.extend_from_slice(&[0x0c, 0x00, 0x0b]);
        self
    }
    pub fn raw(mut self, bytes: &[u8]) -> Self {
        self.0.extend_from_slice(bytes);
        self
    }
    pub fn end(mut self) -> Vec<u8> {
        self.0.push(0x0b);
        self.0
    }
}
