//! Dictation and voice calls: the microphone and the speaker on one side, `grokvoice` on the
//! other. One of the two runs at a time (both need the microphone).

use core::convert::Infallible;

use grokclient::http::Connector;
use grokclient::session::TokenStore;

use crate::cmds::VoiceCmd;
use crate::ctx::{Conversations, MemPool, MemUse};
use crate::platform::Platform;

mod ahead;
mod call;
mod dictation;
/// A level 0..=32767 (RMS) as the UI's 0..=100: 60 dB of range, as the UI's meters expect.
pub(crate) fn level_pct(rms: u16) -> u8 {
    if rms == 0 {
        return 0;
    }
    let db = audiokit::level::dbfs(rms);
    ((db + 60.0) * 100.0 / 60.0 + 0.5).clamp(0.0, 100.0) as u8
}

/// The first of `wanted` that the device offers.
pub(crate) fn pick_rate(offered: &[u32], wanted: &[u32]) -> Option<u32> {
    wanted.iter().copied().find(|r| offered.contains(r))
}

impl<'s, 'a, C: Connector, T: TokenStore, P: Platform> Conversations<'s, 'a, C, T, P> {
    pub(crate) async fn voice_actor<V: grokvoice::Connector, M: MemPool>(
        &self,
        mut net: V,
        mut pool: M,
    ) -> Infallible {
        let mut carried: Option<VoiceCmd> = None;
        loop {
            let cmd = match carried.take() {
                Some(cmd) => cmd,
                None => self.voice_cmds.receive().await,
            };
            // The memory is taken for one dictation or one call and given back after it.
            carried = match cmd {
                VoiceCmd::DictateStart => {
                    let t = embassy_time::Instant::now();
                    let mut mem = pool.take(MemUse::Dictation);
                    log::info!("convo: dictation: memory in {} ms", t.elapsed().as_millis());
                    let carried = self.dictate(&mut net, &mut mem).await;
                    drop(mem);
                    pool.give_back();
                    carried
                }
                VoiceCmd::CallStart { bot, session } => {
                    let t = embassy_time::Instant::now();
                    let mut mem = pool.take(MemUse::Call);
                    log::info!("convo: call: memory in {} ms", t.elapsed().as_millis());
                    let (carried, after) = self.call(&mut net, &mut mem, bot, session).await;
                    // What follows a call (its record, the farewell) needs none of it.
                    pool.give_back();
                    self.after_call(after).await;
                    carried
                }
                // Stop, cancel, mute, hang-up or abort without anything running: stale.
                _ => None,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_and_rates() {
        assert_eq!(level_pct(0), 0);
        assert_eq!(level_pct(32767), 100);
        // -30 dBFS is the middle of the meter.
        assert!((48..=52).contains(&level_pct(1036)), "{}", level_pct(1036));
        assert!(level_pct(30) <= 2);
        assert_eq!(pick_rate(&[16_000], &[24_000, 16_000]), Some(16_000));
        assert_eq!(
            pick_rate(&[16_000, 24_000], &[24_000, 16_000]),
            Some(24_000)
        );
        assert_eq!(pick_rate(&[8_000], &[24_000, 16_000]), None);
    }
}
