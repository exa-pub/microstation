//! An I2C bus for host tests: m5emu chip models (`esp_periph::i2c::I2cDevice`) behind the
//! `embedded-hal-async` I2C trait the drivers are written against.
use embedded_hal::i2c::{ErrorKind, NoAcknowledgeSource, Operation, SevenBitAddress};
use esp_periph::i2c::I2cDevice;
use std::sync::{Arc, Mutex};

/// A chip model shared between the bus and the test (which inspects its state).
pub type Shared<T> = Arc<Mutex<T>>;

pub fn shared<T>(t: T) -> Shared<T> {
    Arc::new(Mutex::new(t))
}

struct Handle<T: I2cDevice>(Shared<T>);

trait Dev {
    fn start(&self, read: bool) -> bool;
    fn write(&self, b: u8) -> bool;
    fn read(&self) -> u8;
    fn stop(&self);
}

impl<T: I2cDevice> Dev for Handle<T> {
    fn start(&self, read: bool) -> bool {
        self.0.lock().unwrap().start(read)
    }
    fn write(&self, b: u8) -> bool {
        self.0.lock().unwrap().write(b)
    }
    fn read(&self) -> u8 {
        self.0.lock().unwrap().read()
    }
    fn stop(&self) {
        self.0.lock().unwrap().stop()
    }
}

/// Devices by 7-bit address. An absent address NACKs; two devices at one address is a wiring
/// error the bus refuses when it is built (m5emu itself lets the last one win).
#[derive(Default)]
pub struct Bus {
    devs: Vec<(u8, Box<dyn Dev>)>,
}

impl Bus {
    pub fn with<T: I2cDevice + 'static>(mut self, addr: u8, chip: &Shared<T>) -> Self {
        assert!(
            self.devs.iter().all(|(a, _)| *a != addr),
            "two devices at 0x{addr:02x}"
        );
        self.devs.push((addr, Box::new(Handle(chip.clone()))));
        self
    }
}

impl embedded_hal_async::i2c::ErrorType for Bus {
    type Error = ErrorKind;
}

impl embedded_hal_async::i2c::I2c<SevenBitAddress> for Bus {
    async fn transaction(&mut self, addr: u8, ops: &mut [Operation<'_>]) -> Result<(), ErrorKind> {
        let Some((_, dev)) = self.devs.iter().find(|(a, _)| *a == addr) else {
            return Err(ErrorKind::NoAcknowledge(NoAcknowledgeSource::Address));
        };
        // embedded-hal: adjacent operations of one kind are one phase; a change of direction
        // is a repeated start
        let mut last = None;
        let mut result = Ok(());
        'ops: for op in ops.iter_mut() {
            let read = matches!(op, Operation::Read(_));
            if last != Some(read) {
                if !dev.start(read) {
                    result = Err(ErrorKind::NoAcknowledge(NoAcknowledgeSource::Address));
                    break;
                }
                last = Some(read);
            }
            match op {
                Operation::Write(bytes) => {
                    for &b in bytes.iter() {
                        if !dev.write(b) {
                            result = Err(ErrorKind::NoAcknowledge(NoAcknowledgeSource::Data));
                            break 'ops;
                        }
                    }
                }
                Operation::Read(buf) => buf.iter_mut().for_each(|b| *b = dev.read()),
            }
        }
        dev.stop();
        result
    }
}

/// A delay that takes no time (the models have no power-up timing).
pub struct NoDelay;

impl embedded_hal_async::delay::DelayNs for NoDelay {
    async fn delay_ns(&mut self, _ns: u32) {}
}
