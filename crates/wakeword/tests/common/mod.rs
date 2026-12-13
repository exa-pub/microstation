//! Helpers shared by the integration tests.
#![allow(dead_code)]

use std::path::PathBuf;

use wakeword::{Config, Detector, GateConfig, Model, Trace};

pub fn vectors() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("vectors")
}

/// Little-endian reader over a test-vector file.
pub struct Rd {
    b: Vec<u8>,
    at: usize,
}

impl Rd {
    pub fn open(name: &str) -> Self {
        let p = vectors().join(name);
        Self {
            b: std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display())),
            at: 0,
        }
    }
    pub fn done(&self) -> bool {
        self.at >= self.b.len()
    }
    pub fn u32(&mut self) -> usize {
        let v = u32::from_le_bytes(self.b[self.at..self.at + 4].try_into().unwrap());
        self.at += 4;
        v as usize
    }
    pub fn bytes(&mut self, n: usize) -> &[u8] {
        let s = &self.b[self.at..self.at + n];
        self.at += n;
        s
    }
    pub fn i16s(&mut self, n: usize) -> Vec<i16> {
        self.bytes(2 * n)
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_le_bytes(*c))
            .collect()
    }
    pub fn i32s(&mut self, n: usize) -> Vec<i32> {
        self.bytes(4 * n)
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| i32::from_le_bytes(*c))
            .collect()
    }
    pub fn i8s(&mut self, n: usize) -> Vec<i8> {
        self.bytes(n).iter().map(|&v| v as i8).collect()
    }
}

/// xorshift64*: deterministic test noise.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    pub fn i16(&mut self) -> i16 {
        (self.next() >> 48) as u16 as i16
    }
    /// Roughly Gaussian, standard deviation `amp`.
    pub fn gauss(&mut self, amp: f64) -> i16 {
        let s: f64 = (0..4)
            .map(|_| (self.next() >> 11) as f64 / (1u64 << 53) as f64 - 0.5)
            .sum();
        (s * 1.73 * amp).clamp(-32768.0, 32767.0) as i16
    }
}

pub fn no_gate() -> Config {
    Config {
        gate: GateConfig {
            enabled: false,
            ..GateConfig::default()
        },
        ..Config::default()
    }
}

/// Runs a detector over `pcm` in chunks of `chunk` samples; returns the per-frame traces and the
/// detection positions.
pub fn run(model: Model, cfg: Config, pcm: &[i16], chunk: usize) -> (Vec<Trace>, Vec<u64>) {
    let mut det = Detector::with_model(model, cfg);
    let mut traces = Vec::new();
    let mut hits = Vec::new();
    for c in pcm.chunks(chunk) {
        if let Some(h) = det.push_traced(c, |t| traces.push(*t)) {
            hits.push(h.position);
        }
    }
    if let Some(h) = det.flush_traced(|t| traces.push(*t)) {
        hits.push(h.position);
    }
    (traces, hits)
}

/// The clips of `e2e.bin`: (name, pcm, expected per-frame scores without the gate).
pub fn e2e_clips() -> Vec<(String, Vec<i16>, Vec<u8>)> {
    let mut rd = Rd::open("e2e.bin");
    let n = rd.u32();
    (0..n)
        .map(|_| {
            let name_len = rd.u32();
            let name = String::from_utf8(rd.bytes(name_len).to_vec()).unwrap();
            let ns = rd.u32();
            let pcm = rd.i16s(ns);
            let nf = rd.u32();
            let scores = rd.bytes(nf).to_vec();
            (name, pcm, scores)
        })
        .collect()
}
