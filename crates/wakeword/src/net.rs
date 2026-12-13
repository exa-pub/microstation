//! The streaming int8 network and its weight container.
//!
//! Topology (all 1-D over time, the mel channels are the input channels):
//!
//! ```text
//! features i8[32] @50/s -> conv1 (k frames, stride 2, ReLU6) -> u8[C] @25/s
//!   -> N x { depthwise (k taps, dilation d, ReLU6) -> pointwise (ReLU6) }
//!   -> head: linear over the last T steps -> logit
//! ```
//!
//! Activations are u8 with a fixed scale (6/255), weights i8 with one scale per output channel;
//! every layer is `out = clamp((sum(w * x) + bias) * mult >> 24)`. The same arithmetic runs in
//! the trainer's integer reference, so scores are bit-identical.
//!
//! Streaming state: conv1 keeps the last `k - stride` feature frames (plus room for the frames
//! of one batch), every depthwise layer a ring of `(k - 1) * d + 1` input vectors, the head a
//! ring of `T` vectors. All of it lives in one byte arena inside [`NetState`]; nothing is
//! allocated.
//!
//! Steps can be run in batches of up to [`MAX_BATCH`] ([`Model::feed`]): the batch goes through
//! the network layer by layer, so the weights of a layer are fetched from flash once per batch.
//! The outputs do not depend on the batching.

use crate::frontend::N_MEL;

/// Largest channel count a model may use.
pub const MAX_CHANNELS: usize = 128;
/// Largest number of depthwise-separable blocks.
pub const MAX_BLOCKS: usize = 6;
/// Largest number of network steps run in one batch.
pub const MAX_BATCH: usize = 4;
/// Bytes of streaming state available to a model.
pub const MAX_STATE: usize = 4800;
/// Bytes of state available to a second-stage verifier model ([`Model::parse_verifier`]).
pub const VERIFIER_STATE: usize = 16384;

const MAGIC: &[u8; 4] = b"WWM1";
const HEADER: usize = 40;
const REQ_SHIFT: u32 = 24;

/// Why a weight blob was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelError {
    /// Not a `WWM1` container or an unknown version.
    BadMagic,
    /// The blob is shorter or longer than its header says.
    BadLength,
    /// The checksum over the payload does not match.
    BadChecksum,
    /// The topology exceeds what this build supports (channels, blocks, state bytes, mel count).
    Unsupported,
}

impl core::fmt::Display for ModelError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            ModelError::BadMagic => "not a wake-word model (bad magic or version)",
            ModelError::BadLength => "model length does not match its header",
            ModelError::BadChecksum => "model checksum mismatch",
            ModelError::Unsupported => "model topology not supported by this build",
        })
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Conv {
    w: usize,
    bias: usize,
    mult: usize,
}

#[derive(Clone, Copy, Debug, Default)]
struct Block {
    k: usize,
    dil: usize,
    c_in: usize,
    c_out: usize,
    /// Ring length in frames and its offset in the state arena.
    span: usize,
    ring: usize,
    dw: Conv,
    pw: Conv,
}

/// Decision parameters stored with the weights by the trainer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OperatingPoints {
    /// Score thresholds (0..=255) for the relaxed, default and strict presets.
    pub thresholds: [u8; 3],
    /// Number of consecutive network steps (40 ms each) the score is averaged over.
    pub smooth: u8,
}

/// A parsed weight container. Borrowing the blob, typically a `static` in flash.
#[derive(Clone, Copy, Debug)]
pub struct Model {
    blob: &'static [u8],
    conv1_k: usize,
    stride: usize,
    c0: usize,
    conv1: Conv,
    n_blocks: usize,
    blocks: [Block; MAX_BLOCKS],
    head_t: usize,
    head_c: usize,
    head_w: usize,
    head_ring: usize,
    head_bias: i32,
    head_mult: i32,
    head_shift: u32,
    state_bytes: usize,
    ops: OperatingPoints,
}

fn u16_at(b: &[u8], i: usize) -> usize {
    u16::from_le_bytes([b[i], b[i + 1]]) as usize
}

fn i32_at(b: &[u8], i: usize) -> i32 {
    i32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

impl Model {
    /// Validates a weight container and indexes its sections.
    pub fn parse(blob: &'static [u8]) -> Result<Self, ModelError> {
        Self::parse_limit(blob, MAX_STATE)
    }

    /// Like [`Model::parse`] for a second-stage verifier, which may use up to
    /// [`VERIFIER_STATE`] bytes of state (a `NetState<VERIFIER_STATE>`).
    pub fn parse_verifier(blob: &'static [u8]) -> Result<Self, ModelError> {
        Self::parse_limit(blob, VERIFIER_STATE)
    }

    /// For a verifier container: the stage-1 score at which a candidate is handed to it.
    pub fn candidate_threshold(&self) -> u8 {
        self.blob[25]
    }

    fn parse_limit(blob: &'static [u8], max_state: usize) -> Result<Self, ModelError> {
        if blob.len() < HEADER || &blob[..4] != MAGIC || blob[4] != 1 {
            return Err(ModelError::BadMagic);
        }
        let n_mel = blob[5] as usize;
        let n_blocks = blob[6] as usize;
        let head_t = blob[7] as usize;
        let conv1_k = blob[8] as usize;
        let stride = blob[9] as usize;
        let c0 = u16_at(blob, 10);
        let ops = OperatingPoints {
            thresholds: [blob[12], blob[13], blob[14]],
            smooth: blob[15],
        };
        let head_bias = i32_at(blob, 16);
        let head_mult = i32_at(blob, 20);
        let head_shift = blob[24] as u32;
        let total = i32_at(blob, 28) as usize;
        let checksum = i32_at(blob, 32) as u32;
        if total != blob.len() {
            return Err(ModelError::BadLength);
        }
        if n_mel != N_MEL
            || n_blocks > MAX_BLOCKS
            || c0 == 0
            || c0 > MAX_CHANNELS
            || !(1..=8).contains(&conv1_k)
            || !(1..=4).contains(&stride)
            || stride > conv1_k
            || !(1..=32).contains(&head_t)
            || !(1..=40).contains(&head_shift)
            || !(1..=4).contains(&ops.smooth)
        {
            return Err(ModelError::Unsupported);
        }
        let mut at = HEADER + 8 * n_blocks;
        if blob.len() < at {
            return Err(ModelError::BadLength);
        }
        let mut sum = 0u32;
        for &b in &blob[HEADER..] {
            sum = sum.wrapping_mul(31).wrapping_add(b as u32);
        }
        if sum != checksum {
            return Err(ModelError::BadChecksum);
        }
        let mut take = |n: usize| {
            let o = at;
            at += n;
            o
        };
        let mut conv = |n_w: usize, ch: usize| Conv {
            w: take(n_w),
            bias: take(4 * ch),
            mult: take(4 * ch),
        };
        let conv1 = conv(c0 * conv1_k * N_MEL, c0);
        // conv1 input: the history plus room for the frames of a whole batch, contiguous.
        let mut state = (conv1_k - stride + MAX_BATCH * stride) * N_MEL;
        let mut blocks = [Block::default(); MAX_BLOCKS];
        let mut c = c0;
        for (i, blk) in blocks.iter_mut().enumerate().take(n_blocks) {
            let d = HEADER + 8 * i;
            let (k, dil) = (blob[d] as usize, blob[d + 1] as usize);
            let (c_in, c_out) = (u16_at(blob, d + 2), u16_at(blob, d + 4));
            if c_in != c
                || c_out == 0
                || c_out > MAX_CHANNELS
                || !(1..=9).contains(&k)
                || !(1..=16).contains(&dil)
            {
                return Err(ModelError::Unsupported);
            }
            let span = (k - 1) * dil + 1;
            *blk = Block {
                k,
                dil,
                c_in,
                c_out,
                span,
                ring: state,
                dw: conv(k * c_in, c_in),
                pw: conv(c_out * c_in, c_out),
            };
            state += span * c_in;
            c = c_out;
        }
        let head_w = take(head_t * c);
        let head_ring = state;
        state += head_t * c;
        if at != blob.len() {
            return Err(ModelError::BadLength);
        }
        if state > max_state {
            return Err(ModelError::Unsupported);
        }
        Ok(Self {
            blob,
            conv1_k,
            stride,
            c0,
            conv1,
            n_blocks,
            blocks,
            head_t,
            head_c: c,
            head_w,
            head_ring,
            head_bias,
            head_mult,
            head_shift,
            state_bytes: state,
            ops,
        })
    }

    /// Size of the container in bytes (weights, biases, multipliers, header).
    pub fn size_bytes(&self) -> usize {
        self.blob.len()
    }

    /// Bytes of streaming state this model uses (of [`MAX_STATE`]).
    pub fn state_bytes(&self) -> usize {
        self.state_bytes
    }

    /// Feature frames per network step.
    pub fn stride(&self) -> usize {
        self.stride
    }

    /// Thresholds and smoothing chosen by the trainer.
    pub fn operating_points(&self) -> OperatingPoints {
        self.ops
    }

    /// Multiply-accumulates per network step, for cost estimates.
    pub fn macs_per_step(&self) -> usize {
        let mut n = self.c0 * self.conv1_k * N_MEL;
        for b in &self.blocks[..self.n_blocks] {
            n += b.k * b.c_in + b.c_in * b.c_out;
        }
        n + self.head_t * self.head_c
    }

    /// Time span the network sees, in feature frames.
    pub fn receptive_frames(&self) -> usize {
        let mut steps = self.head_t;
        for b in &self.blocks[..self.n_blocks] {
            steps += (b.k - 1) * b.dil;
        }
        (steps - 1) * self.stride + self.conv1_k
    }

    /// Feeds one feature frame. Every `stride`-th frame the network runs and returns its logit
    /// in sixteenths (-128..=127, i.e. -8.0..+7.94).
    pub fn step<const N: usize>(&self, st: &mut NetState<N>, feat: &[i8; N_MEL]) -> Option<i8> {
        let mut out = [0i8; MAX_BATCH];
        (self.feed(st, core::slice::from_ref(feat), &mut out) == 1).then_some(out[0])
    }

    /// Feeds several feature frames at once and runs every network step they complete (at most
    /// [`MAX_BATCH`]; `frames.len()` must not exceed `MAX_BATCH * stride`). Returns the number of
    /// logits written to `logits`, oldest first.
    ///
    /// The result is identical to calling [`Model::step`] frame by frame; the point of batching
    /// is cost: each layer's weights are read from flash once per batch instead of once per
    /// step, which matters when the flash cache is shared with the rest of the firmware.
    pub fn feed<const N: usize>(
        &self,
        st: &mut NetState<N>,
        frames: &[[i8; N_MEL]],
        logits: &mut [i8; MAX_BATCH],
    ) -> usize {
        if self.state_bytes > N {
            return 0; // a verifier model on a detector-sized state: refuse rather than panic
        }
        let hist = self.conv1_k - self.stride;
        let pending = st.phase as usize;
        let room = MAX_BATCH * self.stride - pending;
        let frames = &frames[..frames.len().min(room)];
        let mut at = (hist + pending) * N_MEL;
        for f in frames {
            for (d, &v) in st.arena[at..at + N_MEL].iter_mut().zip(f.iter()) {
                *d = v as u8;
            }
            at += N_MEL;
        }
        let total = pending + frames.len();
        let n = total / self.stride;
        if n > 0 {
            self.run(st, n, logits);
            // Keep the history and the frames of an incomplete step at the front.
            let used = n * self.stride * N_MEL;
            st.arena.copy_within(used..(hist + total) * N_MEL, 0);
        }
        st.phase = (total - n * self.stride) as u8;
        n
    }

    /// Runs `n` consecutive steps layer by layer.
    #[cfg_attr(feature = "ram-hot", allow(unsafe_code))]
    #[cfg_attr(feature = "ram-hot", link_section = ".rwtext")]
    #[inline(never)]
    fn run<const N: usize>(&self, st: &mut NetState<N>, n: usize, logits: &mut [i8; MAX_BATCH]) {
        let blob = self.blob;
        let mut cur = [[0u8; MAX_CHANNELS]; MAX_BATCH];
        let mut tmp = [0u8; MAX_CHANNELS];
        let mut acc = [0i32; MAX_CHANNELS];
        // conv1 over k feature frames per step (signed inputs), stepping by `stride` frames.
        let k1 = self.conv1_k * N_MEL;
        let hop = self.stride * N_MEL;
        let cv = &self.conv1;
        for o in 0..self.c0 {
            let w = &blob[cv.w + o * k1..cv.w + (o + 1) * k1];
            let bias = i32_at(blob, cv.bias + 4 * o);
            let mult = i32_at(blob, cv.mult + 4 * o);
            for (s, row) in cur[..n].iter_mut().enumerate() {
                row[o] = requant(bias + dot_i8_i8(w, &st.arena[s * hop..s * hop + k1]), mult);
            }
        }
        for (bi, b) in self.blocks[..self.n_blocks].iter().enumerate() {
            let c = b.c_in;
            let ring = &mut st.arena[b.ring..b.ring + b.span * c];
            let mut pos = st.pos[bi] as usize;
            for row in cur[..n].iter_mut() {
                ring[pos * c..(pos + 1) * c].copy_from_slice(&row[..c]);
                // depthwise: tap j reads the frame (k-1-j)*dil steps back.
                for (ch, a) in acc[..c].iter_mut().enumerate() {
                    *a = i32_at(blob, b.dw.bias + 4 * ch);
                }
                for j in 0..b.k {
                    let back = (b.k - 1 - j) * b.dil;
                    let f = (pos + b.span - back) % b.span;
                    madd_i8_u8(
                        &mut acc[..c],
                        &blob[b.dw.w + j * c..b.dw.w + (j + 1) * c],
                        &ring[f * c..(f + 1) * c],
                    );
                }
                for (ch, t) in tmp[..c].iter_mut().enumerate() {
                    *t = requant(acc[ch], i32_at(blob, b.dw.mult + 4 * ch));
                }
                pos = (pos + 1) % b.span;
                // pointwise
                let x = &tmp[..c];
                for (o, out) in row[..b.c_out].iter_mut().enumerate() {
                    let w = &blob[b.pw.w + o * c..b.pw.w + (o + 1) * c];
                    let a = i32_at(blob, b.pw.bias + 4 * o) + dot_i8_u8(w, x);
                    *out = requant(a, i32_at(blob, b.pw.mult + 4 * o));
                }
            }
            st.pos[bi] = pos as u16;
        }
        // head: linear over the last T steps, oldest first.
        let c = self.head_c;
        let t = self.head_t;
        let ring = &mut st.arena[self.head_ring..self.head_ring + t * c];
        let w = &blob[self.head_w..self.head_w + t * c];
        let mut pos = st.head_pos as usize;
        for (row, out) in cur[..n].iter().zip(logits.iter_mut()) {
            ring[pos * c..(pos + 1) * c].copy_from_slice(&row[..c]);
            pos = (pos + 1) % t; // now the oldest frame
            let split = (t - pos) * c;
            let a = self.head_bias
                + dot_i8_u8(&w[..split], &ring[pos * c..])
                + dot_i8_u8(&w[split..], &ring[..pos * c]);
            let q = ((a as i64 * self.head_mult as i64) + (1i64 << (self.head_shift - 1)))
                >> self.head_shift;
            *out = q.clamp(-128, 127) as i8;
        }
        st.head_pos = pos as u16;
    }
}

#[inline(always)]
fn requant(acc: i32, mult: i32) -> u8 {
    (((acc as i64 * mult as i64) + (1 << (REQ_SHIFT - 1))) >> REQ_SHIFT).clamp(0, 255) as u8
}

#[inline(always)]
fn wx(w: u8, x: u8) -> i32 {
    (w as i8 as i32) * x as i32
}

#[inline(always)]
fn ww(w: u8, x: u8) -> i32 {
    (w as i8 as i32) * (x as i8 as i32)
}

/// Sum of i8 weights (stored as bytes) times u8 activations. Four products per iteration: on
/// Xtensa the loop overhead would otherwise cost as much as the arithmetic.
#[cfg_attr(feature = "ram-hot", allow(unsafe_code))]
#[cfg_attr(feature = "ram-hot", link_section = ".rwtext")]
#[inline(never)]
fn dot_i8_u8(w: &[u8], x: &[u8]) -> i32 {
    let (wq, wr) = w.as_chunks::<4>();
    let (xq, xr) = x.as_chunks::<4>();
    let mut a = 0i32;
    for (w, x) in wq.iter().zip(xq) {
        a += wx(w[0], x[0]) + wx(w[1], x[1]) + wx(w[2], x[2]) + wx(w[3], x[3]);
    }
    for (&w, &x) in wr.iter().zip(xr) {
        a += wx(w, x);
    }
    a
}

/// Sum of i8 weights times i8 inputs (both stored as bytes).
#[cfg_attr(feature = "ram-hot", allow(unsafe_code))]
#[cfg_attr(feature = "ram-hot", link_section = ".rwtext")]
#[inline(never)]
fn dot_i8_i8(w: &[u8], x: &[u8]) -> i32 {
    let (wq, wr) = w.as_chunks::<4>();
    let (xq, xr) = x.as_chunks::<4>();
    let mut a = 0i32;
    for (w, x) in wq.iter().zip(xq) {
        a += ww(w[0], x[0]) + ww(w[1], x[1]) + ww(w[2], x[2]) + ww(w[3], x[3]);
    }
    for (&w, &x) in wr.iter().zip(xr) {
        a += ww(w, x);
    }
    a
}

/// `acc[i] += w[i] * x[i]` for i8 weights and u8 activations.
#[cfg_attr(feature = "ram-hot", allow(unsafe_code))]
#[cfg_attr(feature = "ram-hot", link_section = ".rwtext")]
#[inline(never)]
fn madd_i8_u8(acc: &mut [i32], w: &[u8], x: &[u8]) {
    for ((a, &w), &x) in acc.iter_mut().zip(w).zip(x) {
        *a += wx(w, x);
    }
}

/// Streaming state of the network: `N` bytes ([`MAX_STATE`] by default) plus a few indices.
#[derive(Clone)]
pub struct NetState<const N: usize = MAX_STATE> {
    arena: [u8; N],
    pos: [u16; MAX_BLOCKS],
    head_pos: u16,
    phase: u8,
}

impl<const N: usize> Default for NetState<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> NetState<N> {
    /// All-zero state: as if the network had seen silence at the running mean forever.
    pub const fn new() -> Self {
        Self {
            arena: [0; N],
            pos: [0; MAX_BLOCKS],
            head_pos: 0,
            phase: 0,
        }
    }

    /// Back to the all-zero state.
    pub fn reset(&mut self) {
        self.arena = [0; N];
        self.pos = [0; MAX_BLOCKS];
        self.head_pos = 0;
        self.phase = 0;
    }
}
