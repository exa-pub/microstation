//! A one-bit panel's SPI bus and delay: async while the station runs, blocking in the panic
//! handler. One type for both, so that the panel's driver is in the image once.
use embedded_hal::spi::{ErrorType, SpiBus as Blocks};
use embedded_hal_async::{delay::DelayNs, spi::SpiBus};
use esp_hal::{Async, Blocking, spi::master::Spi};

pub enum PanelBus {
    Run(Spi<'static, Async>),
    Crash(Spi<'static, Blocking>),
}

impl ErrorType for PanelBus {
    type Error = esp_hal::spi::Error;
}

impl SpiBus for PanelBus {
    async fn read(&mut self, words: &mut [u8]) -> Result<(), Self::Error> {
        match self {
            PanelBus::Run(b) => SpiBus::read(b, words).await,
            PanelBus::Crash(b) => Blocks::read(b, words),
        }
    }
    async fn write(&mut self, words: &[u8]) -> Result<(), Self::Error> {
        match self {
            PanelBus::Run(b) => SpiBus::write(b, words).await,
            PanelBus::Crash(b) => Blocks::write(b, words),
        }
    }
    async fn transfer(&mut self, read: &mut [u8], write: &[u8]) -> Result<(), Self::Error> {
        match self {
            PanelBus::Run(b) => SpiBus::transfer(b, read, write).await,
            PanelBus::Crash(b) => Blocks::transfer(b, read, write),
        }
    }
    async fn transfer_in_place(&mut self, words: &mut [u8]) -> Result<(), Self::Error> {
        match self {
            PanelBus::Run(b) => SpiBus::transfer_in_place(b, words).await,
            PanelBus::Crash(b) => Blocks::transfer_in_place(b, words),
        }
    }
    async fn flush(&mut self) -> Result<(), Self::Error> {
        match self {
            PanelBus::Run(b) => SpiBus::flush(b).await,
            PanelBus::Crash(b) => Blocks::flush(b),
        }
    }
}

pub enum PanelDelay {
    Run,
    Crash,
}

impl DelayNs for PanelDelay {
    async fn delay_ns(&mut self, ns: u32) {
        match self {
            PanelDelay::Run => embassy_time::Delay.delay_ns(ns).await,
            PanelDelay::Crash => esp_hal::delay::Delay::new().delay_nanos(ns),
        }
    }
    async fn delay_us(&mut self, us: u32) {
        match self {
            PanelDelay::Run => embassy_time::Delay.delay_us(us).await,
            PanelDelay::Crash => esp_hal::delay::Delay::new().delay_micros(us),
        }
    }
    async fn delay_ms(&mut self, ms: u32) {
        match self {
            PanelDelay::Run => embassy_time::Delay.delay_ms(ms).await,
            PanelDelay::Crash => esp_hal::delay::Delay::new().delay_millis(ms),
        }
    }
}
