//! Register access. Raw addresses rather than a peripheral-access crate: the monitor touches a
//! few dozen registers once each, and every one of them is named where it is used.

pub const RESETS: u32 = 0x4002_0000;
pub const ACCESSCTRL: u32 = 0x4006_0000;
pub const WATCHDOG: u32 = 0x400d_8000;
pub const PSM: u32 = 0x4001_8000;
pub const SYSINFO: u32 = 0x4000_0000;
pub const DMA: u32 = 0x5000_0000;
/// The SIO as the Secure world sees it. The SIO is exempt from the attribution unit and answers
/// each access with the bank of the state it came from, so this address is the Secure bank here
/// and the Non-secure bank in the application.
pub const SIO: u32 = 0xd000_0000;

pub const SCB_ACTLR: u32 = 0xe000_e008;
pub const SCB_SHCSR: u32 = 0xe000_ed24;
pub const SCB_CFSR: u32 = 0xe000_ed28;
pub const SCB_HFSR: u32 = 0xe000_ed2c;
pub const SCB_BFAR: u32 = 0xe000_ed38;
pub const SCB_NSACR: u32 = 0xe000_ed8c;
pub const SAU_CTRL: u32 = 0xe000_edd0;
pub const SAU_RNR: u32 = 0xe000_edd8;
pub const SAU_RBAR: u32 = 0xe000_eddc;
pub const SAU_RLAR: u32 = 0xe000_ede0;
pub const SAU_SFSR: u32 = 0xe000_ede4;
pub const SAU_SFAR: u32 = 0xe000_ede8;
pub const NVIC_ITNS: u32 = 0xe000_e380;
pub const VTOR_NS: u32 = 0xe002_ed08;

#[inline(always)]
pub fn rd(a: u32) -> u32 {
        unsafe { core::ptr::read_volatile(a as *const u32) }
}

#[inline(always)]
pub fn wr(a: u32, v: u32) {
        unsafe { core::ptr::write_volatile(a as *mut u32, v) }
}

#[inline(always)]
pub fn barrier() {
        unsafe { core::arch::asm!("dsb", "isb", options(nostack, preserves_flags)) }
}

/// Interrupts off, for the length of `f`. PRIMASK in the Secure state masks every exception
/// with a configurable priority in both states, so the application's handlers -- which live in
/// the flash a ROM routine may be writing -- cannot run in the middle of it.
pub fn masked<R>(f: impl FnOnce() -> R) -> R {
        let primask: u32;
        unsafe { core::arch::asm!("mrs {0}, primask", "cpsid i", out(reg) primask, options(nomem, nostack, preserves_flags)) };
        let r = f();
        if primask & 1 == 0 {
                unsafe { core::arch::asm!("cpsie i", options(nomem, nostack, preserves_flags)) };
        }
        r
}
