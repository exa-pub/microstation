//! The arbiter of the audio devices on the network core: who may have the microphone and
//! the speaker ([`AudioOwner`]), given what the audio task on the other core is doing.

use crate::platform::{AudioDir, Platform};

use super::Hub;

/// Who holds the audio devices. The users on this core (the shell's `rec` / `play` / `tone`,
/// dictation and calls, apps) take turns here; only the voice features hold the microphone
/// and the speaker at once, and only on a full-duplex board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioOwner {
    /// Nobody.
    Free,
    /// The shell (`rec`, `play`, `/dev/mic.wav`, `/dev/speaker`).
    Shell,
    /// Dictation or a call.
    Voice,
    /// An app's sound.
    App,
    /// The station speaks (`say`, a spoken reply): like the shell's `play` it is refused while
    /// dictation or a call has the devices, and it stops when one of them begins.
    Speech,
}

impl<P: Platform> Hub<P> {
    fn audio_task_idle(&self) -> bool {
        // (listening for the wake word is what the audio task does when it is idle: a command
        // ends it at once)
        let state = self
            .shared
            .audio_state
            .load(core::sync::atomic::Ordering::Acquire);
        state == crate::AudioState::Idle as u8 || state == crate::AudioState::Wake as u8
    }

    /// The audio task can take a stream in direction `dir` for the voice features, who hold
    /// the other one already: only on a full-duplex board, and only while the task runs that
    /// other stream alone.
    fn audio_task_free_for(&self, dir: AudioDir) -> bool {
        let state = self
            .shared
            .audio_state
            .load(core::sync::atomic::Ordering::Acquire);
        let other = match dir {
            AudioDir::In => crate::AudioState::Playing,
            AudioDir::Out => crate::AudioState::Recording,
        };
        // (a lease of theirs still held: the other stream is theirs, not one that is closing)
        self.audio_task_idle()
            || (self.caps.audio.full_duplex
                && self.audio_owner.get() == AudioOwner::Voice
                && self.voice_leases.get() > 0
                && state == other as u8)
    }

    /// Take the audio devices for `who` if they are free right now.
    pub fn audio_try_claim(&self, who: AudioOwner) -> bool {
        // A call has the devices from its first moment to its last, also while it has neither
        // of them open (while it dials, between its turns): nobody else gets in between.
        if self.in_call.get() && who != AudioOwner::Voice {
            return false;
        }
        let owner = self.audio_owner.get();
        let free = owner == AudioOwner::Free || (owner == who && who == AudioOwner::Voice);
        if free && self.audio_task_idle() {
            self.audio_owner.set(who);
            self.net_wanted();
            true
        } else {
            false
        }
    }

    /// Like [`Hub::audio_try_claim`], but waits a moment for the audio task to let go of what
    /// the same user just released (the switch between the turns of a call). Dictation and
    /// calls come before an app's sound: the app service is told to give the devices up.
    pub async fn audio_claim(&self, who: AudioOwner) -> bool {
        self.claim(who, None).await
    }

    /// [`Hub::audio_claim`] for one stream of the voice features: on a full-duplex board the
    /// second direction is theirs while they hold the first.
    pub async fn voice_claim(&self, dir: AudioDir) -> bool {
        self.claim(AudioOwner::Voice, Some(dir)).await
    }

    async fn claim(&self, who: AudioOwner, dir: Option<AudioDir>) -> bool {
        if who == AudioOwner::Voice {
            self.set_voice_busy(true);
        }
        for _ in 0..200 {
            let owner = self.audio_owner.get();
            let ours = owner == AudioOwner::Free || owner == who;
            let yielding =
                matches!(owner, AudioOwner::App | AudioOwner::Speech) && who == AudioOwner::Voice;
            if !ours && !yielding {
                break;
            }
            let free = match dir {
                None => self.audio_task_idle(),
                Some(dir) => self.audio_task_free_for(dir),
            };
            if ours && free {
                self.audio_owner.set(who);
                self.net_wanted();
                return true;
            }
            embassy_time::Timer::after(embassy_time::Duration::from_millis(2)).await;
        }
        if who == AudioOwner::Voice && self.audio_owner.get() != AudioOwner::Voice {
            self.set_voice_busy(false);
        }
        false
    }

    /// Give the audio devices back (the voice features: when their last stream has ended).
    pub fn audio_release(&self, who: AudioOwner) {
        let held = who == AudioOwner::Voice && (self.in_call.get() || self.voice_leases.get() > 0);
        if self.audio_owner.get() == who && !held {
            self.audio_owner.set(AudioOwner::Free);
            self.net_wanted();
            if who == AudioOwner::Voice {
                self.set_voice_busy(false);
            }
        }
    }

    /// Dictation or a call wants or has the audio devices.
    pub fn voice_busy(&self) -> bool {
        self.voice_busy.get()
    }

    fn set_voice_busy(&self, busy: bool) {
        if busy {
            // "Restart to update?" gives way to dictation, a call and the wake word
            self.upd.withdraw_for_voice(self.shared);
        }
        if self.voice_busy.replace(busy) != busy {
            self.voice_changed.signal(busy);
            self.net_wanted();
        }
    }

    /// Somebody has (or is about to have) the microphone or the speaker: the shell, an app,
    /// dictation, a call, the acoustic WiFi setup. Listening for the wake word does not count.
    pub fn audio_busy(&self) -> bool {
        self.audio_owner.get() != AudioOwner::Free
            || self.voice_busy.get()
            || !self.audio_task_idle()
    }

    /// A call began or ended (who waits for its end is told by the voice features).
    pub fn set_in_call(&self, on: bool) {
        self.in_call.set(on);
        self.net_wanted();
        self.rearm_wake();
        if !on {
            if self.audio_owner.get() == AudioOwner::Voice {
                self.audio_owner.set(AudioOwner::Free);
                self.set_voice_busy(false);
            }
        }
    }

    /// The wake word was heard and the audio task goes on recording: that recording is the
    /// voice features' from here on. False if somebody else got the devices in that instant.
    pub fn audio_adopt_voice(&self) -> bool {
        match self.audio_owner.get() {
            AudioOwner::Free | AudioOwner::Voice => {
                self.audio_owner.set(AudioOwner::Voice);
                self.set_voice_busy(true);
                true
            }
            _ => false,
        }
    }
}
