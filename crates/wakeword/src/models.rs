//! The trained weight containers (`WWM1`, see `net.rs` for the layout). Each is a `static` byte
//! string: only the ones a firmware references are linked.
//!
//! Two kinds:
//!
//! * `HEY_GROK_S` / `_M` / `_L` (and [`DEFAULT`]) are **wide**: trained to find the phrase and to
//!   stay quiet on ordinary speech, on "grok" or "hey" alone and on other assistants' wake words,
//!   but not to reject "hey" + a word that sounds like "grok". Highest detection; meant to be
//!   followed by a second check (cloud speech-to-text) or by a cancellable countdown.
//! * [`HEY_GROK_EXACT`] also rejects phrases that differ from the phrase by two sounds or more
//!   ("hey Greg", "hey guys"), at the price of missing the phrase about twice as often.

/// The recommended model.
pub static DEFAULT: &[u8] = HEY_GROK_M;

/// Small model.
pub static HEY_GROK_S: &[u8] = include_bytes!("../models/hey_grok_s.wwm");
/// Medium model.
pub static HEY_GROK_M: &[u8] = include_bytes!("../models/hey_grok_m.wwm");
/// Large model.
pub static HEY_GROK_L: &[u8] = include_bytes!("../models/hey_grok_l.wwm");

/// The exact variant (medium topology): see the module documentation.
pub static HEY_GROK_EXACT: &[u8] = include_bytes!("../models/hey_grok_exact.wwm");

/// Second-stage verifier (see [`crate::Verifier`]): run once per stage-1 candidate. Experimental;
/// trained against the round-2 first stage and not retrained for the round-3 models.
pub static VERIFIER: &[u8] = include_bytes!("../models/hey_grok_verify.wwm");
