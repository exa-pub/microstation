//! End-to-end: device session ⇄ page-side encoder through the simulated channel.
use sonic::sim::*;
use sonic::{encode_for_url, DeviceSession, Modulator, RxPhase, DEFAULT_BASE_URL};

struct TestRng(SimRng);
impl sonic::rand_core::TryRng for TestRng {
    type Error = core::convert::Infallible;
    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        Ok(self.0.next_u64() as u32)
    }
    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        Ok(self.0.next_u64())
    }
    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Self::Error> {
        self.0.bytes(dst);
        Ok(())
    }
}
// test-only: deterministic generator standing in for the hardware RNG
impl sonic::rand_core::TryCryptoRng for TestRng {}

fn eph(rng: &mut SimRng) -> [u8; 32] {
    let mut s = [0u8; 32];
    rng.bytes(&mut s);
    s
}

fn transmit(session: &mut DeviceSession, pcm: &[i16], rng: &mut SimRng) -> Option<sonic::Password> {
    let mut got = None;
    let mut i = 0;
    while i < pcm.len() {
        let n = (100 + rng.below(700)).min(pcm.len() - i);
        if let Some(pw) = session.push(&pcm[i..i + n]) {
            got = Some(pw);
        }
        i += n;
    }
    got
}

#[test]
fn password_travels_from_page_to_device() {
    let mut rng = SimRng::new(11);
    let passwords: [&[u8]; 6] = [
        b"",
        b"12345678",
        b"correct horse",
        "пароль-от-вайфая".as_bytes(),
        b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde",
        &[0xff; 64],
    ];
    for (i, pw) in passwords.iter().enumerate() {
        let ssid: &[u8] = if i % 2 == 0 { b"Home Net 5G" } else { b"" };
        let mut device = DeviceSession::new(&mut TestRng(SimRng::new(50 + i as u64)), ssid).unwrap();
        let url = device.url(DEFAULT_BASE_URL);
        assert!(url.len() <= DEFAULT_BASE_URL.len() + 48 + 3 * ssid.len());

        // --- phone side: only the URL and the typed password
        let frame = encode_for_url(&url, pw, eph(&mut rng)).unwrap();
        let ch = typical_room();
        let tx: Vec<f32> = Modulator::new(&frame, ch.tx_rate).unwrap().collect();

        // --- air
        let pcm = ch.apply(&tx, &mut rng);

        // --- device side
        let got = transmit(&mut device, &pcm, &mut rng).unwrap_or_else(|| panic!("password {i} not received"));
        assert_eq!(got.as_bytes(), *pw);
        assert_eq!(device.auth_failures(), 0);
        assert_eq!(device.status().phase, RxPhase::Searching);
    }
}

#[test]
fn recording_is_useless_for_another_session() {
    let mut rng = SimRng::new(12);
    let mut alice = DeviceSession::new(&mut TestRng(SimRng::new(1)), b"net").unwrap();
    let mut later = DeviceSession::new(&mut TestRng(SimRng::new(2)), b"net").unwrap();
    let frame = encode_for_url(&alice.url(DEFAULT_BASE_URL), b"secret-pass", eph(&mut rng)).unwrap();
    let mut pcm = vec![0i16; 4000];
    pcm.extend(sonic::Modem::Chime.modulate_i16(&frame, 16_000).unwrap());
    pcm.extend([0i16; 3000]);

    // replay of the recording to a later session (new key): demodulates, never decrypts
    assert!(transmit(&mut later, &pcm, &mut rng).is_none());
    assert_eq!(later.auth_failures(), 1);
    assert_eq!(later.status().frames_ok, 1);

    // same key but the device believes it is setting up a different network
    let mut other_ssid = DeviceSession::from_secret_bytes(alice.key().secret_bytes(), b"net2").unwrap();
    assert!(transmit(&mut other_ssid, &pcm, &mut rng).is_none());
    assert_eq!(other_ssid.auth_failures(), 1);

    // the intended session still gets it, and keeps listening after a foreign frame
    let foreign = encode_for_url(&later.url(DEFAULT_BASE_URL), b"not for alice", eph(&mut rng)).unwrap();
    let mut both = vec![0i16; 2000];
    both.extend(sonic::Modem::Chime.modulate_i16(&foreign, 16_000).unwrap());
    both.extend(&pcm);
    let got = transmit(&mut alice, &both, &mut rng).unwrap();
    assert_eq!(got.as_str(), Some("secret-pass"));
    assert_eq!(alice.auth_failures(), 1);
}

#[test]
fn eavesdropper_view_has_no_plaintext() {
    // The frame (what an eavesdropper demodulates) must not contain the
    // password bytes, and two transmissions of the same password differ.
    let mut rng = SimRng::new(13);
    let device = DeviceSession::new(&mut TestRng(SimRng::new(3)), b"net").unwrap();
    let url = device.url(DEFAULT_BASE_URL);
    let pw = b"hunter2hunter2";
    let a = encode_for_url(&url, pw, eph(&mut rng)).unwrap();
    let b = encode_for_url(&url, pw, eph(&mut rng)).unwrap();
    assert!(!a.windows(pw.len()).any(|w| w == pw));
    assert_ne!(a.as_bytes(), b.as_bytes());
    assert!(!url.as_bytes().windows(8).any(|w| w == &device.key().secret_bytes()[..8]));
}

#[test]
fn bad_links_are_reported() {
    use sonic::EncodeError;
    assert!(matches!(encode_for_url("https://microstation.example/w", b"pw", [1; 32]), Err(EncodeError::Url(_))));
    let device = DeviceSession::from_secret_bytes([5; 32], b"").unwrap();
    let url = device.url(DEFAULT_BASE_URL);
    assert!(matches!(encode_for_url(&url, &[b'x'; 65], [1; 32]), Err(EncodeError::Crypto(_))));
    assert!(DeviceSession::from_secret_bytes([5; 32], &[0; 33]).is_err());
}
