//! The clock tree, which the monitor owns: the crystal, both PLLs, the clock generators and the
//! tick generators -- what pico-sdk's runtime does at start-up, done here instead, because the
//! application cannot reach any of it.
//!
//! The same tree the SDK builds, so code written against the SDK's numbers keeps working: clk_ref
//! from the 12 MHz crystal, clk_sys from the system PLL at the clock the build chose, clk_peri and
//! clk_hstx from clk_sys, clk_usb and clk_adc at 48 MHz from the USB PLL, and every tick generator
//! counting microseconds from clk_ref.

use crate::regs::{rd, wr, RESETS};

include!(concat!(env!("OUT_DIR"), "/clock.rs"));

/// clk_peri runs from clk_sys, undivided.
pub const PERI_HZ: u32 = SYS_HZ;

const XOSC: u32 = 0x4004_8000;
const CLOCKS: u32 = 0x4001_0000;
const PLL_SYS: u32 = 0x4005_0000;
const PLL_USB: u32 = 0x4005_8000;
const TICKS: u32 = 0x4010_8000;

const CLK_REF: u32 = 0x30;
const CLK_SYS: u32 = 0x3c;
const CLK_PERI: u32 = 0x48;
const CLK_HSTX: u32 = 0x54;
const CLK_USB: u32 = 0x60;
const CLK_ADC: u32 = 0x6c;
const CLK_SYS_RESUS_CTRL: u32 = 0x84;
/// Each generator's CTRL, DIV and SELECTED, in that order.
const DIV: u32 = 4;
const SELECTED: u32 = 8;
const ENABLE: u32 = 1 << 11;
/// Divide by one: the integer part is the upper half.
const UNDIVIDED: u32 = 1 << 16;

const RESET_PLL_SYS: u32 = 1 << 14;
const RESET_PLL_USB: u32 = 1 << 15;

fn spin(n: u32) {
        for _ in 0..n {
                unsafe { core::arch::asm!("nop", options(nomem, nostack, preserves_flags)) }
        }
}

fn pll(base: u32, reset: u32, fbdiv: u32, pd1: u32, pd2: u32) {
        wr(RESETS + 0x2000, reset);
        wr(RESETS + 0x3000, reset);
        while rd(RESETS + 8) & reset == 0 {}
        wr(base, 1); // REFDIV 1
        wr(base + 8, fbdiv);
        // power up the VCO, then wait for it to lock before the post-dividers
        wr(base + 4, rd(base + 4) & !(1 | (1 << 5)));
        while rd(base) & (1 << 31) == 0 {}
        wr(base + 0xc, (pd1 << 16) | (pd2 << 12));
        wr(base + 4, rd(base + 4) & !(1 << 3));
}

/// An auxiliary-only generator: stop it, choose its source, start it.
fn aux(clock: u32, auxsrc: u32) {
        wr(CLOCKS + clock, rd(CLOCKS + clock) & !ENABLE);
        // a few cycles of the slowest source it could have been running from
        spin(100);
        wr(CLOCKS + clock + DIV, UNDIVIDED);
        wr(CLOCKS + clock, (auxsrc << 5) | ENABLE);
}

pub fn init() {
        wr(CLOCKS + CLK_SYS_RESUS_CTRL, 0);

        // The crystal: whatever ran before (the boot ROM, a bootloader) may already have it going.
        if rd(XOSC + 4) & (1 << 31) == 0 {
                wr(XOSC + 0xc, 47); // about 1 ms of start-up at 12 MHz
                wr(XOSC, (0xfab << 12) | 0xaa0);
                while rd(XOSC + 4) & (1 << 31) == 0 {}
        }

        // Off the PLLs before touching them: clk_sys to clk_ref, clk_ref to the crystal.
        wr(CLOCKS + CLK_SYS, rd(CLOCKS + CLK_SYS) & !1);
        while rd(CLOCKS + CLK_SYS + SELECTED) != 1 {}
        wr(CLOCKS + CLK_REF, (rd(CLOCKS + CLK_REF) & !3) | 2);
        while rd(CLOCKS + CLK_REF + SELECTED) != 1 << 2 {}
        wr(CLOCKS + CLK_REF + DIV, UNDIVIDED);

        pll(PLL_SYS, RESET_PLL_SYS, PLL_SYS_FBDIV, PLL_SYS_POSTDIV1, PLL_SYS_POSTDIV2);
        pll(PLL_USB, RESET_PLL_USB, 120, 6, 5); // 1440 MHz / 6 / 5 = 48 MHz

        // clk_sys from the system PLL: choose the auxiliary source while the glitchless mux is still
        // on clk_ref, then switch to it.
        wr(CLOCKS + CLK_SYS + DIV, UNDIVIDED);
        wr(CLOCKS + CLK_SYS, rd(CLOCKS + CLK_SYS) & !(7 << 5));
        wr(CLOCKS + CLK_SYS, rd(CLOCKS + CLK_SYS) | 1);
        while rd(CLOCKS + CLK_SYS + SELECTED) != 1 << 1 {}

        aux(CLK_USB, 0); // PLL_USB
        aux(CLK_ADC, 0); // PLL_USB
        aux(CLK_PERI, 0); // clk_sys
        aux(CLK_HSTX, 0); // clk_sys

        // Every tick generator counts microseconds of clk_ref: the timers, the watchdog, both SysTicks.
        for generator in 0..6 {
                let at = TICKS + 0xc * generator;
                wr(at, 0);
                wr(at + 4, 12);
                wr(at, 1);
        }
}
