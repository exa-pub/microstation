//! Bus adapters: running the async drivers without an executor (adapters from blocking
//! `embedded-hal` buses to the `embedded-hal-async` traits, and a minimal `block_on`), and
//! [`SpiWithCs`], which turns an SPI bus and a chip-select pin into the SPI *device* the panel
//! driver wants.
//!
//! Two uses: a panic handler's crash screen (interrupts may be off, no executor runs — wrap
//! the blocking bus and delay, then `block_on(driver.method(..))`), and host tests.
//! The adapters never yield: every `await` completes immediately because the blocking call has
//! already done the work.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

/// Drive a future to completion on the current stack by polling it in a loop.
///
/// Meant for futures that never wait for an interrupt (drivers on top of the adapters in this
/// module). A future that returns `Pending` is simply polled again.
pub fn block_on<F: Future>(fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return v;
        }
        core::hint::spin_loop();
    }
}

/// A blocking SPI device (`embedded_hal::spi::SpiDevice`) as an async one.
pub struct BlockingSpi<T>(pub T);

impl<T: embedded_hal::spi::ErrorType> embedded_hal_async::spi::ErrorType for BlockingSpi<T> {
    type Error = T::Error;
}

impl<T: embedded_hal::spi::SpiDevice> embedded_hal_async::spi::SpiDevice for BlockingSpi<T> {
    async fn transaction(
        &mut self,
        operations: &mut [embedded_hal::spi::Operation<'_, u8>],
    ) -> Result<(), Self::Error> {
        self.0.transaction(operations)
    }
}

/// A blocking SPI bus (`embedded_hal::spi::SpiBus`) as an async one.
pub struct BlockingSpiBus<T>(pub T);

impl<T: embedded_hal::spi::ErrorType> embedded_hal_async::spi::ErrorType for BlockingSpiBus<T> {
    type Error = T::Error;
}

impl<T: embedded_hal::spi::SpiBus> embedded_hal_async::spi::SpiBus for BlockingSpiBus<T> {
    async fn read(&mut self, words: &mut [u8]) -> Result<(), Self::Error> {
        self.0.read(words)
    }
    async fn write(&mut self, words: &[u8]) -> Result<(), Self::Error> {
        self.0.write(words)
    }
    async fn transfer(&mut self, read: &mut [u8], write: &[u8]) -> Result<(), Self::Error> {
        self.0.transfer(read, write)
    }
    async fn transfer_in_place(&mut self, words: &mut [u8]) -> Result<(), Self::Error> {
        self.0.transfer_in_place(words)
    }
    async fn flush(&mut self) -> Result<(), Self::Error> {
        self.0.flush()
    }
}

/// A blocking I2C bus (`embedded_hal::i2c::I2c`) as an async one.
pub struct BlockingI2c<T>(pub T);

impl<T: embedded_hal::i2c::ErrorType> embedded_hal_async::i2c::ErrorType for BlockingI2c<T> {
    type Error = T::Error;
}

impl<T: embedded_hal::i2c::I2c> embedded_hal_async::i2c::I2c for BlockingI2c<T> {
    async fn transaction(
        &mut self,
        address: u8,
        operations: &mut [embedded_hal::i2c::Operation<'_>],
    ) -> Result<(), Self::Error> {
        self.0.transaction(address, operations)
    }
}

/// A blocking delay (`embedded_hal::delay::DelayNs`) as an async one.
pub struct BlockingDelay<T>(pub T);

impl<T: embedded_hal::delay::DelayNs> embedded_hal_async::delay::DelayNs for BlockingDelay<T> {
    async fn delay_ns(&mut self, ns: u32) {
        self.0.delay_ns(ns)
    }
    async fn delay_us(&mut self, us: u32) {
        self.0.delay_us(us)
    }
    async fn delay_ms(&mut self, ms: u32) {
        self.0.delay_ms(ms)
    }
}

/// An SPI bus with one device on it: the bus plus its chip-select pin as an
/// `embedded_hal_async::spi::SpiDevice`.
///
/// For a device alone on its bus: nothing is shared or locked. The same thing as
/// `embedded_hal_bus::spi::ExclusiveDevice`, here to save the firmware a dependency. CS is driven low for each transaction and high afterwards (also when
/// the transfer fails).
pub struct SpiWithCs<BUS, CS> {
    bus: BUS,
    cs: CS,
}

/// Failure of [`SpiWithCs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpiWithCsError<E> {
    /// The bus failed.
    Bus(E),
    /// The chip-select pin failed.
    Cs,
}

impl<E: embedded_hal::spi::Error> embedded_hal::spi::Error for SpiWithCsError<E> {
    fn kind(&self) -> embedded_hal::spi::ErrorKind {
        match self {
            SpiWithCsError::Bus(e) => e.kind(),
            SpiWithCsError::Cs => embedded_hal::spi::ErrorKind::ChipSelectFault,
        }
    }
}

impl<BUS, CS> SpiWithCs<BUS, CS> {
    /// Combine a bus and its chip select (create the pin driver with level **high**).
    pub fn new(bus: BUS, cs: CS) -> Self {
        Self { bus, cs }
    }

    /// Take them apart again.
    pub fn release(self) -> (BUS, CS) {
        (self.bus, self.cs)
    }
}

impl<BUS, CS> embedded_hal_async::spi::ErrorType for SpiWithCs<BUS, CS>
where
    BUS: embedded_hal_async::spi::ErrorType,
{
    type Error = SpiWithCsError<BUS::Error>;
}

impl<BUS, CS> embedded_hal_async::spi::SpiDevice for SpiWithCs<BUS, CS>
where
    BUS: embedded_hal_async::spi::SpiBus,
    CS: embedded_hal::digital::OutputPin,
{
    async fn transaction(
        &mut self,
        operations: &mut [embedded_hal::spi::Operation<'_, u8>],
    ) -> Result<(), Self::Error> {
        use embedded_hal::spi::Operation;
        self.cs.set_low().map_err(|_| SpiWithCsError::Cs)?;
        let mut result = Ok(());
        for op in operations {
            let r = match op {
                Operation::Read(buf) => self.bus.read(buf).await,
                Operation::Write(buf) => self.bus.write(buf).await,
                Operation::Transfer(read, write) => self.bus.transfer(read, write).await,
                Operation::TransferInPlace(buf) => self.bus.transfer_in_place(buf).await,
                Operation::DelayNs(_) => {
                    // no delay source here; the panel driver never asks for one
                    Ok(())
                }
            };
            if let Err(e) = r {
                result = Err(SpiWithCsError::Bus(e));
                break;
            }
        }
        if result.is_ok() {
            result = self.bus.flush().await.map_err(SpiWithCsError::Bus);
        }
        let cs = self.cs.set_high().map_err(|_| SpiWithCsError::Cs);
        result.and(cs)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    #[derive(Debug, PartialEq, Eq, Clone)]
    enum Ev {
        Cs(bool),
        Write(Vec<u8>),
        Flush,
    }

    struct Log(std::rc::Rc<core::cell::RefCell<Vec<Ev>>>);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Fail;
    impl embedded_hal::spi::Error for Fail {
        fn kind(&self) -> embedded_hal::spi::ErrorKind {
            embedded_hal::spi::ErrorKind::Other
        }
    }

    struct Bus(Log, bool);
    impl embedded_hal_async::spi::ErrorType for Bus {
        type Error = Fail;
    }
    impl embedded_hal_async::spi::SpiBus for Bus {
        async fn read(&mut self, _: &mut [u8]) -> Result<(), Fail> {
            Ok(())
        }
        async fn write(&mut self, words: &[u8]) -> Result<(), Fail> {
            if self.1 {
                return Err(Fail);
            }
            self.0 .0.borrow_mut().push(Ev::Write(words.to_vec()));
            Ok(())
        }
        async fn transfer(&mut self, _: &mut [u8], _: &[u8]) -> Result<(), Fail> {
            Ok(())
        }
        async fn transfer_in_place(&mut self, _: &mut [u8]) -> Result<(), Fail> {
            Ok(())
        }
        async fn flush(&mut self) -> Result<(), Fail> {
            self.0 .0.borrow_mut().push(Ev::Flush);
            Ok(())
        }
    }

    struct Cs(Log);
    impl embedded_hal::digital::ErrorType for Cs {
        type Error = core::convert::Infallible;
    }
    impl embedded_hal::digital::OutputPin for Cs {
        fn set_low(&mut self) -> Result<(), Self::Error> {
            self.0 .0.borrow_mut().push(Ev::Cs(false));
            Ok(())
        }
        fn set_high(&mut self) -> Result<(), Self::Error> {
            self.0 .0.borrow_mut().push(Ev::Cs(true));
            Ok(())
        }
    }

    #[test]
    fn cs_frames_every_transaction_even_a_failed_one() {
        use embedded_hal_async::spi::SpiDevice;
        let log = std::rc::Rc::new(core::cell::RefCell::new(Vec::new()));
        let mut dev = SpiWithCs::new(Bus(Log(log.clone()), false), Cs(Log(log.clone())));
        block_on(dev.write(&[0x24])).unwrap();
        block_on(dev.write(&[1, 2, 3])).unwrap();
        assert_eq!(
            *log.borrow(),
            [
                Ev::Cs(false),
                Ev::Write(std::vec![0x24]),
                Ev::Flush,
                Ev::Cs(true),
                Ev::Cs(false),
                Ev::Write(std::vec![1, 2, 3]),
                Ev::Flush,
                Ev::Cs(true),
            ]
        );
        log.borrow_mut().clear();
        let mut dev = SpiWithCs::new(Bus(Log(log.clone()), true), Cs(Log(log.clone())));
        assert_eq!(block_on(dev.write(&[0])), Err(SpiWithCsError::Bus(Fail)));
        assert_eq!(*log.borrow(), [Ev::Cs(false), Ev::Cs(true)]);
    }
}
