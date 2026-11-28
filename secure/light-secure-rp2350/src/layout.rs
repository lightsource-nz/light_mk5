//! The split, as addresses. Fixed rather than configured: the Non-secure link's memory map is
//! written against the same numbers (module/light_shell/script_include/nonsecure), and an image
//! whose two halves disagree about where the line is does not start.
//!
//! The image is one slot of the flash map, seen through the execute-in-place window from
//! `0x10000000` whether or not a bootloader chained into it. The monitor takes its first 64 KB,
//! the application the rest. SRAM0 to SRAM3 are the monitor's; SRAM4 to SRAM9 are the
//! application's.

/// The monitor's code, from the start of the image.
pub const SECURE_FLASH: u32 = 0x1000_0000;
/// The last 4 KB of the monitor's share: the SG veneers and nothing else, the only part of the
/// Secure world the application can branch to.
pub const NSC: u32 = 0x1000_f000;
/// The application's image: its vector table is the first thing here.
pub const NS_FLASH: u32 = 0x1001_0000;
/// The end of the slot: the window covers one slot and nothing past it.
pub const NS_FLASH_END: u32 = 0x1000_0000 + IMAGE_SIZE;
pub const IMAGE_SIZE: u32 = 0x10_0000;

/// SRAM4 onwards; SRAM0..3 below it are the monitor's. The line falls between the two groups of
/// four banks because each group is STRIPED, word by word, across its 256 KB: a bank alone is
/// every fourth word of its group, not a range of addresses, so no single bank can be given away.
pub const NS_RAM: u32 = 0x2004_0000;
/// The top of SRAM9, the second scratch bank.
pub const NS_RAM_END: u32 = 0x2008_2000;

/// The peripherals the application owns, as the address ranges the attribution unit marks
/// Non-secure. The chip interleaves them with the ones the monitor keeps, so this is four ranges
/// rather than one, and between them they use four of the unit's eight regions.
pub const NS_PERIPHERALS: [(u32, u32); 4] = [
        (0x4002_8000, 0x4003_0000), // IO_BANK0
        (0x4003_8000, 0x4004_0000), // PADS_BANK0
        (0x4007_0000, 0x400c_8000), // UART0..1, SPI0..1, I2C0..1, ADC, PWM, TIMER0..1, HSTX
        (0x5000_0000, 0x5050_0000), // DMA, USB, PIO0..2
];
