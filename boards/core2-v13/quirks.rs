// M5Stack Core2 v1.3: what its descriptor cannot say (included into the firmware's board
// runtime as `assemble::desc::quirks`).
//
// GPIO0 is the speaker's word select (I2S1) and the microphone's PDM clock (I2S0). Both I2S
// drivers are built on it once; the GPIO matrix routes it to one of them at a time, so audio
// runs in one direction at a time.
use esp_hal::peripherals::{GPIO, GPIO0};

/// The shared pin.
pub type AudioClockPin = GPIO0<'static>;

/// The shared pin twice, one for each I2S driver.
pub fn audio_clock_pins(pin: GPIO0<'static>) -> (GPIO0<'static>, GPIO0<'static>) {
    // SAFETY: the two drivers never drive it at the same time: `set_audio_clock_route`
    // gives it to one of them before a stream opens
    let again = unsafe { pin.clone_unchecked() };
    (pin, again)
}

/// Which peripheral drives the pin now (`GPIO_FUNC0_OUT_SEL_CFG`): read after building a driver.
pub fn audio_clock_route() -> u32 {
    GPIO::regs().func_out_sel_cfg(0).read().bits()
}

/// Give the pin to the driver whose route was read.
pub fn set_audio_clock_route(v: u32) {
    GPIO::regs()
        .func_out_sel_cfg(0)
        .write(|w| unsafe { w.bits(v) });
}
