//! The key schedule's last steps (RFC 8446 §7.1–7.3): a traffic secret → the record key and IV,
//! the secret of the next generation (KeyUpdate), the per-record nonce.
use hkdf::Hkdf;
use sha2::Sha256;

/// A TLS 1.3 traffic secret of a SHA-256 suite.
pub type Secret = [u8; 32];

/// `HKDF-Expand-Label(secret, label, context, out.len())` with SHA-256 (RFC 8446 §7.1).
/// `label` without the `"tls13 "` prefix; `out` at most 255 × 32 bytes.
pub fn expand_label(secret: &Secret, label: &[u8], context: &[u8], out: &mut [u8]) {
    // struct { uint16 length; opaque label<7..255>; opaque context<0..255>; } HkdfLabel
    let mut info = [0u8; 2 + 1 + 255 + 1 + 255];
    let full = 6 + label.len();
    info[..2].copy_from_slice(&(out.len() as u16).to_be_bytes());
    info[2] = full as u8;
    info[3..9].copy_from_slice(b"tls13 ");
    info[9..9 + label.len()].copy_from_slice(label);
    let at = 3 + full;
    info[at] = context.len() as u8;
    info[at + 1..at + 1 + context.len()].copy_from_slice(context);
    let hk = Hkdf::<Sha256>::from_prk(secret).expect("a 32-byte PRK");
    hk.expand(&info[..at + 1 + context.len()], out)
        .expect("a length HKDF can give");
}

/// One direction of the record protection: its secret, key, IV and sequence number.
#[derive(Clone)]
pub struct Direction {
    secret: Secret,
    key: [u8; 32],
    iv: [u8; 12],
    /// Records protected (or opened) with the current key so far.
    pub seq: u64,
    /// KeyUpdates applied.
    pub generation: u32,
}

impl Direction {
    /// From a `client_/server_application_traffic_secret_0`.
    pub fn new(secret: &Secret) -> Self {
        let mut d = Self {
            secret: *secret,
            key: [0; 32],
            iv: [0; 12],
            seq: 0,
            generation: 0,
        };
        d.rekey();
        d
    }

    fn rekey(&mut self) {
        expand_label(&self.secret, b"key", b"", &mut self.key);
        expand_label(&self.secret, b"iv", b"", &mut self.iv);
    }

    /// The next generation (RFC 8446 §7.2: `"traffic upd"`); the sequence number starts again.
    pub fn update(&mut self) {
        let mut next = [0u8; 32];
        expand_label(&self.secret, b"traffic upd", b"", &mut next);
        self.secret = next;
        self.rekey();
        self.seq = 0;
        self.generation += 1;
    }

    /// The nonce of the record with sequence number `self.seq` (RFC 8446 §5.3).
    pub fn nonce(&self) -> [u8; 12] {
        let mut n = self.iv;
        for (b, s) in n[4..].iter_mut().zip(self.seq.to_be_bytes()) {
            *b ^= s;
        }
        n
    }

    /// The ChaCha20 state of the current record at block `counter` (0: the Poly1305 key,
    /// 1: the first block of the record's data).
    pub fn chacha(&self, counter: u32) -> [u32; 16] {
        chachapoly::state(&self.key, counter, &self.nonce())
    }

    pub fn key(&self) -> &[u8; 32] {
        &self.key
    }

    pub fn iv(&self) -> &[u8; 12] {
        &self.iv
    }
}
