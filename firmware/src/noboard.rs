//! A shared image that finds no board to be (no id on the flash, one it does not know, a chip that
//! is not that board's): it drives no pin, says so on the console and waits for the installer,
//! which resets the chip. As an update on trial it goes back to the previous image at once.
use esp_println::println;

use crate::{assemble::shared, platform::update::Boot};

/// Pick the board and the log's port; does not return without a board.
pub fn choose(boot: &Option<Boot>) {
    // SAFETY: nothing else uses the flash yet
    let mut flash =
        crate::platform::flash::SafeFlash::new(unsafe { esp_hal::peripherals::FLASH::steal() });
    match shared::choose(&mut flash) {
        Ok(()) => {
            #[cfg(board_soc = "esp32s3")]
            log_to(crate::assemble::uart_console());
        }
        Err(why) => stop(why, boot),
    }
}

/// The log's ports a board may have: UART0 (true) or an S3's USB-Serial-JTAG.
const PORTS: &[bool] = if cfg!(board_soc = "esp32s3") {
    &[false, true]
} else {
    &[true]
};

fn log_to(#[allow(unused)] uart: bool) {
    #[cfg(board_soc = "esp32s3")]
    esp_println::use_uart(uart);
}

fn stop(why: shared::Unknown, boot: &Option<Boot>) -> ! {
    // (the watchdogs off, the clocks up; no pin is touched)
    let _p = esp_hal::init(esp_hal::Config::default());
    let delay = esp_hal::delay::Delay::new();
    // an update into this state is undone
    let rolled_back = boot.as_ref().is_some_and(Boot::reject);
    loop {
        // the board's port is not known: the message on each
        for &uart in PORTS {
            log_to(uart);
            let image = env!("STATION_IMAGE");
            match &why {
                shared::Unknown::NoId => println!("boot: image {image}: no board id on the flash"),
                shared::Unknown::NotHere(id) => println!("boot: image {image}: not for board {id}"),
                shared::Unknown::WrongChip(id) => {
                    println!("boot: image {image}: this chip's PSRAM is not board {id}'s")
                }
            }
            println!(
                "boot: {}",
                if rolled_back {
                    "going back to the previous firmware"
                } else {
                    "nothing is driven; install MicroStation again for the right board"
                }
            );
        }
        if rolled_back {
            delay.delay_millis(100);
            esp_hal::system::software_reset();
        }
        delay.delay_millis(5_000);
    }
}
