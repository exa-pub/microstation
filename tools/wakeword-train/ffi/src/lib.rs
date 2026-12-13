//! C ABI over `crates/wakeword` for the Python side of the training pipeline (ctypes, see
//! `device.py`). Training features, evaluation scores and detections all come from the device
//! code through these functions.

use std::slice;

use wakeword::{
    Config, Detector, Frontend, GateConfig, Model, NetState, Sensitivity, Verifier, VerifierState,
    N_MEL,
};

/// Features of a whole buffer, starting from the reset state.
/// `out` holds `n / 320` frames of 32 int8; `levels` (optional) one i32 per frame. Returns frames.
///
/// # Safety
/// Pointers must be valid for the stated lengths.
#[no_mangle]
pub unsafe extern "C" fn ww_features(
    samples: *const i16,
    n: usize,
    out: *mut i8,
    levels: *mut i32,
) -> usize {
    let mut samples = slice::from_raw_parts(samples, n);
    let frames = n / wakeword::HOP;
    let out = slice::from_raw_parts_mut(out, frames * N_MEL);
    let mut fe = Frontend::new();
    let mut feat = [0i8; N_MEL];
    let mut t = 0;
    while !samples.is_empty() {
        let (used, info) = fe.push(samples, &mut feat);
        samples = &samples[used..];
        if let Some(info) = info {
            out[t * N_MEL..(t + 1) * N_MEL].copy_from_slice(&feat);
            if !levels.is_null() {
                *levels.add(t) = info.level_q8;
            }
            t += 1;
        }
    }
    t
}

/// Parses a model; the blob is copied and kept for the life of the process. Null on error.
///
/// # Safety
/// `blob` must be valid for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn ww_model_load(blob: *const u8, len: usize) -> *const Model {
    let copy: &'static [u8] =
        Box::leak(slice::from_raw_parts(blob, len).to_vec().into_boxed_slice());
    match Model::parse(copy) {
        Ok(m) => Box::leak(Box::new(m)),
        Err(_) => std::ptr::null(),
    }
}

/// Runs the network over feature frames from the all-zero state. Writes one logit (sixteenths)
/// per network step; returns the number of steps.
///
/// # Safety
/// `model` from `ww_model_load`; `feats` holds `frames * 32` values; `logits` holds `frames / stride`.
#[no_mangle]
pub unsafe extern "C" fn ww_model_run(
    model: *const Model,
    feats: *const i8,
    frames: usize,
    logits: *mut i8,
) -> usize {
    let model = &*model;
    let feats = slice::from_raw_parts(feats, frames * N_MEL);
    let mut st: NetState = NetState::new();
    let mut n = 0;
    for f in feats.as_chunks::<N_MEL>().0 {
        if let Some(q) = model.step(&mut st, f) {
            *logits.add(n) = q;
            n += 1;
        }
    }
    n
}

/// One row of the per-frame trace written by `ww_detect`.
#[repr(C)]
pub struct TraceRow {
    pub level_q8: i32,
    pub active_channels: i32,
    /// Raw probability of this frame, or -1 if the network did not run.
    pub raw: i16,
    pub score: u8,
    pub gate_open: u8,
}

/// Runs the complete streaming detector over a buffer, pushing `chunk` samples at a time.
/// Writes up to `trace_cap` trace rows and up to `det_cap` detection positions (in samples).
/// Returns the number of detections; `*frames_out` gets the number of trace rows, `*open_out`
/// the number of frames with the gate open.
///
/// # Safety
/// All pointers must be valid for the stated capacities.
#[no_mangle]
pub unsafe extern "C" fn ww_detect(
    model: *const Model,
    samples: *const i16,
    n: usize,
    chunk: usize,
    threshold: u8,
    gate_enabled: u8,
    gate_open_feat: i8,
    gate_min_channels: u8,
    gate_hang: u16,
    refractory_ms: u16,
    batch_steps: u8,
    trace: *mut TraceRow,
    trace_cap: usize,
    dets: *mut u64,
    det_cap: usize,
    frames_out: *mut usize,
    open_out: *mut usize,
) -> usize {
    let samples = slice::from_raw_parts(samples, n);
    let cfg = Config {
        sensitivity: Sensitivity::Default,
        threshold: if threshold == 0 {
            None
        } else {
            Some(threshold)
        },
        refractory_ms,
        batch_steps,
        gate: GateConfig {
            enabled: gate_enabled != 0,
            open_feat: gate_open_feat,
            min_channels: gate_min_channels,
            hang_frames: gate_hang,
        },
    };
    let mut det = Detector::with_model(*model, cfg);
    let mut rows = 0usize;
    let mut ndet = 0usize;
    let mut on_trace = |t: &wakeword::Trace| {
        if rows < trace_cap {
            *trace.add(rows) = TraceRow {
                level_q8: t.level_q8,
                active_channels: t.active_channels as i32,
                raw: t.raw.map_or(-1, |v| v as i16),
                score: t.score,
                gate_open: t.gate_open as u8,
            };
        }
        rows += 1;
    };
    let mut on_hit = |hit: Option<wakeword::Detection>| {
        if let Some(h) = hit {
            if ndet < det_cap {
                *dets.add(ndet) = h.position;
            }
            ndet += 1;
        }
    };
    for c in samples.chunks(chunk.max(1)) {
        on_hit(det.push_traced(c, &mut on_trace));
    }
    on_hit(det.flush_traced(&mut on_trace));
    if !frames_out.is_null() {
        *frames_out = rows.min(trace_cap);
    }
    if !open_out.is_null() {
        *open_out = det.gate_stats().open_frames as usize;
    }
    ndet
}

/// Parses a verifier model; the blob is kept for the life of the process. Null on error.
///
/// # Safety
/// `blob` must be valid for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn ww_verifier_load(blob: *const u8, len: usize) -> *const Verifier {
    let copy: &'static [u8] =
        Box::leak(slice::from_raw_parts(blob, len).to_vec().into_boxed_slice());
    match Verifier::new(copy) {
        Ok(v) => Box::leak(Box::new(v)),
        Err(_) => std::ptr::null(),
    }
}

/// Verifier score for windows of `frames` feature frames each (at most 96), `count` of them.
///
/// # Safety
/// `feats` holds `count * frames * 32` values, `scores` holds `count`.
#[no_mangle]
pub unsafe extern "C" fn ww_verifier_run(
    v: *const Verifier,
    feats: *const i8,
    frames: usize,
    count: usize,
    scores: *mut u8,
) {
    let v = &*v;
    let mut st = Box::new(VerifierState::new());
    let all = slice::from_raw_parts(feats, count * frames * N_MEL);
    for (i, w) in all.chunks(frames * N_MEL).enumerate() {
        *scores.add(i) = v.score(&mut st, w.as_chunks::<N_MEL>().0);
    }
}
