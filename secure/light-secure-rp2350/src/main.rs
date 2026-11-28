//! The RP2350's Secure monitor.
//!
//! An image built for TrustZone is two programs in one signed slot: this monitor at the start, and
//! the application -- the C shell and everything it runs -- after it. The boot ROM verifies the
//! whole image and starts the monitor, which:
//!
//! 1. brings up the clock tree (the application cannot reach it);
//! 2. hands the application its peripherals, its pins, its memory, its interrupts and the DMA,
//!    and keeps the rest -- the clocks, the flash interface, OTP, the boot ROM, the watchdog,
//!    the power manager, the reset controller -- where only the Secure world can reach them;
//! 3. starts the application, Non-secure, from its own vector table;
//! 4. from then on only answers: the application's privileged requests arrive through the SG
//!    veneers below, under the names the C shell used to export, and are checked before they are
//!    served.
//!
//! WHAT THAT BUYS. The application is the part that talks to the world -- it parses whatever the
//! devices on its ports send it -- and a flaw anywhere in it now ends at the boundary. It cannot
//! write the image it is running from, the bootloader, or the flash map; it can write only the
//! slot that is not running, and the boot ROM refuses whatever is put there unless it is signed.
//! It cannot read or write OTP, change the clocks, or reset the chip into something else.
//!
//! FAULTS. A Non-secure access to Secure memory, or a bus error on a peripheral the application
//! does not own, ends here: the monitor records what faulted where, in the watchdog's scratch
//! registers, and reboots. The application reads the record back on the next boot and says what it
//! was. Three in a row and the monitor stops trying and reboots into BOOTSEL, so a board that
//! faults at start-up can still be given new firmware.

#![no_std]
#![no_main]
#![feature(cmse_nonsecure_entry, abi_cmse_nonsecure_call)]

mod clocks;
mod layout;
mod regs;
mod rom;

use core::arch::{asm, naked_asm};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use cortex_m_rt::{entry, exception};
use layout::*;
use regs::*;

// ---------------------------------------------------------------------------------------------
// The image

/// IMAGE_DEF: an Arm, Secure, RP2350 executable. The signature block sealing adds at the end of
/// the image links back to this one.
#[unsafe(link_section = ".start_block")]
#[used]
pub static IMAGE_DEF: [u32; 5] = [0xffff_ded3, 0x1021_0142, 0x0000_01ff, 0, 0xab12_3579];

// ---------------------------------------------------------------------------------------------
// Checking what the application hands over

/// TT as the Non-secure world sees an address.
fn tta(a: u32) -> u32 {
        let r: u32;
        unsafe { asm!("tta {r}, {a}", r = lateout(reg) r, a = in(reg) a, options(nomem, nostack, preserves_flags)) };
        r
}

const TT_NSR: u32 = 1 << 20;
const TT_NSRW: u32 = 1 << 21;
const TT_S: u32 = 1 << 22;
/// The region numbers and their valid bits: equal at both ends of a range means nothing in
/// between changes hands.
const TT_REGIONS: u32 = 0xff03_ffff;

/// A buffer the application may read (or, with `write`, write) in its entirety: both ends
/// accessible to it and in the same regions -- the check `cmse_check_address_range` makes.
fn ns_buffer(p: u32, len: u32, write: bool) -> bool {
        if len == 0 {
                return true;
        }
        let Some(end) = p.checked_add(len - 1) else {
                return false;
        };
        let need = if write { TT_NSRW } else { TT_NSR };
        let (a, b) = (tta(p), tta(end));
        a & need != 0 && a & TT_S == 0 && (a ^ b) & TT_REGIONS == 0
}

/// Write `v` through an application pointer that may be null.
fn out(p: *mut u32, v: u32) {
        if !p.is_null() && ns_buffer(p as u32, 4, true) {
                unsafe { p.write_volatile(v) }
        }
}

// ---------------------------------------------------------------------------------------------
// The split

const ACCESSCTRL_PASSWORD: u32 = 0xacce_0000;
/// Every master, every level.
const OPEN: u32 = 0xff;
/// The debugger, the DMA and both cores, at Secure levels only.
const SECURE_ONLY: u32 = 0xfc;

/// ACCESSCTRL register offsets of what the application owns.
const NS_BLOCKS: [u32; 18] = [
        0x18, // XIP_MAIN: it runs from flash
        0x2c, 0x30, 0x34, 0x38, 0x3c, 0x40, // SRAM4..9
        0x44, 0x48, 0x4c, 0x50, 0x54, // DMA, USBCTRL, PIO0..2
        0x68, 0x70, // IO_BANK0, PADS_BANK0
        0x7c, 0x80, // ADC, HSTX
        0x84, 0x88, // I2C0..1
];
const NS_BLOCKS_2: [u32; 6] = [0x8c, 0x90, 0x94, 0x98, 0x9c, 0xa0]; // PWM, SPI0..1, TIMER0..1, UART0
const NS_BLOCKS_3: [u32; 1] = [0xa4]; // UART1
/// What the monitor keeps: SRAM0..3, and every block that decides what runs or how.
const SECURE_BLOCKS: [u32; 26] = [
        0x1c, 0x20, 0x24, 0x28, // SRAM0..3, striped together across 0x20000000..0x2003ffff
        0x64, 0x6c, 0x74, 0x78, // RESETS, IO_BANK1 (the flash pins), PADS_QSPI, BUSCTRL
        0xa8, 0xac, 0xb0, 0xb4, 0xb8, 0xbc, // OTP, TBMAN, POWMAN, TRNG, SHA256, SYSCFG
        0xc0, 0xc4, 0xc8, 0xcc, 0xd0, 0xd4, // CLOCKS, XOSC, ROSC, PLL_SYS, PLL_USB, TICKS
        0xd8, 0xdc, 0xe0, 0xe4, 0xe8, // WATCHDOG, PSM, XIP_CTRL, XIP_QMI, XIP_AUX
        0x14, // ROM
];

/// The reset bits of the blocks the application owns: released at start-up, and the only ones
/// its reset requests may name.
const NS_RESETS: u32 = (1 << 0) // ADC
        | (1 << 2) // DMA
        | (1 << 3) // HSTX
        | (1 << 4) | (1 << 5) // I2C0..1
        | (1 << 6) | (1 << 9) // IO_BANK0, PADS_BANK0
        | (1 << 11) | (1 << 12) | (1 << 13) // PIO0..2
        | (1 << 16) // PWM
        | (1 << 18) | (1 << 19) // SPI0..1
        | (1 << 21) // SYSINFO
        | (1 << 23) | (1 << 24) // TIMER0..1
        | (1 << 26) | (1 << 27) // UART0..1
        | (1 << 28); // USBCTRL

fn reset(mask: u32, pulse: bool) {
        if pulse {
                wr(RESETS + 0x2000, mask);
        }
        wr(RESETS + 0x3000, mask);
        while rd(RESETS + 8) & mask != mask {}
}

/// The chip-wide half of the split, once, from core 0 before either core runs the application.
fn split_chip() {
        reset(NS_RESETS, true);
        for b in NS_BLOCKS.iter().chain(&NS_BLOCKS_2).chain(&NS_BLOCKS_3) {
                wr(ACCESSCTRL + b, ACCESSCTRL_PASSWORD | OPEN);
        }
        for b in SECURE_BLOCKS {
                wr(ACCESSCTRL + b, ACCESSCTRL_PASSWORD | SECURE_ONLY);
        }
        // Every user pin; neither the flash pins nor the USB PHY's bit-bang. The pin masks use all
        // 32 bits, so they take no password.
        wr(ACCESSCTRL + 0x0c, 0xffff_ffff);
        wr(ACCESSCTRL + 0x10, 0x0000_ffff);
        // Every DMA channel, its interrupts and its pacing timers, Non-secure and privileged.
        for ch in 0..16 {
                wr(DMA + 0x480 + 4 * ch, 1);
        }
        for irq in 0..4 {
                wr(DMA + 0x4c0 + 4 * irq, 1);
        }
        wr(DMA + 0x4d0, 0);
}

fn sau_region(n: u32, base: u32, limit: u32, nsc: bool) {
        wr(SAU_RNR, n);
        wr(SAU_RBAR, base & !0x1f);
        wr(SAU_RLAR, ((limit - 1) & !0x1f) | (u32::from(nsc) << 1) | 1);
}

/// The per-core half: each core has its own attribution unit, interrupt targeting and fault
/// configuration, and both must agree.
fn split_core() {
        sau_region(0, NSC, NS_FLASH, true);
        sau_region(1, NS_FLASH, NS_FLASH_END, false);
        sau_region(2, NS_RAM, NS_RAM_END, false);
        for (i, (base, limit)) in NS_PERIPHERALS.iter().enumerate() {
                sau_region(3 + i as u32, *base, *limit, false);
        }
        //   region 7 is the boot ROM's own, which it leaves configured for its Non-secure entry
        // points; it is left as it is
        wr(SAU_CTRL, 1);
        // The coprocessors the application's runtime enables: GPIO (CP0), the double-precision
        // unit (CP4) and the FPU (CP10, CP11).
        wr(SCB_NSACR, rd(SCB_NSACR) | (1 << 0) | (1 << 4) | (1 << 10) | (1 << 11));
        // Every interrupt goes to the application; the monitor takes none.
        wr(NVIC_ITNS, 0xffff_ffff);
        wr(NVIC_ITNS + 4, 0x000f_ffff);
        wr(SCB_SHCSR, rd(SCB_SHCSR) | (1 << 19)); // SecureFault
        //   every exclusive load and store through the global monitor, which the runtime's software
        // spin locks need across cores and which it would set itself -- in a register its world may not
        // write
        wr(SCB_ACTLR, rd(SCB_ACTLR) | (1 << 29));
        barrier();
}

// ---------------------------------------------------------------------------------------------
// Starting the application

/// Enter the application at the reset vector of the vector table at `vtor`, on `sp`. Never comes
/// back: there is nothing for the Secure world to do on this core except answer its calls.
fn enter(vtor: u32, sp: u32, entry: u32) -> ! {
        wr(VTOR_NS, vtor);
        unsafe {
                asm!("msr msp_ns, {0}", "msr msplim_ns, {1}", in(reg) sp, in(reg) 0u32, options(nomem, nostack, preserves_flags));
        }
        //   INTERRUPTS ON IN THE SECURE STATE. The boot ROM chains into an image with them off, and
        // the platform's runtime turns them back on as one of its per-core start-up steps -- which
        // in the application's world clears only that world's PRIMASK. This one, left set, masks
        // every interrupt in both: the application ran, with its interrupt lines enabled and
        // pending, and took none of them
        unsafe { asm!("cpsie i", options(nomem, nostack, preserves_flags)) };
        barrier();
        let f: extern "cmse-nonsecure-call" fn() = unsafe { core::mem::transmute(entry as usize) };
        f();
        halt(FAULT_RETURNED, entry, 0, 0, NO_CONTEXT)
}

#[entry]
fn main() -> ! {
        clocks::init();
        stage(1);
        split_chip();
        stage(2);
        split_core();
        stage(3);
        stage(4);
        enter(NS_FLASH, rd(NS_FLASH), rd(NS_FLASH + 4))
}

// --- core 1 ---------------------------------------------------------------------------------

/// Core 1's Secure stack: what it runs on when it calls the monitor, and while it sets itself up.
/// Doublewords, for the stack's alignment.
static mut CORE1_STACK: [u64; 256] = [0; 256];
static CORE1_LAUNCHED: AtomicBool = AtomicBool::new(false);
static CORE1_NS: [AtomicU32; 3] = [AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0)];

fn fifo_push(v: u32) {
        while rd(SIO + 0x50) & 2 == 0 {}
        wr(SIO + 0x54, v);
        unsafe { asm!("sev", options(nomem, nostack, preserves_flags)) };
}

fn fifo_pop() -> u32 {
        while rd(SIO + 0x50) & 1 == 0 {
                unsafe { asm!("wfe", options(nomem, nostack, preserves_flags)) };
        }
        rd(SIO + 0x58)
}

fn fifo_drain() {
        while rd(SIO + 0x50) & 1 != 0 {
                let _ = rd(SIO + 0x58);
        }
}

extern "C" fn core1_secure() -> ! {
        split_core();
        let [entry, sp, vtor] = [0, 1, 2].map(|i| CORE1_NS[i].load(Ordering::Acquire));
        stage(7);
        enter(vtor, sp, entry)
}

/// Start core 1 in the application: reset it, hand it to [`core1_secure`] through the boot ROM's
/// launch handshake on the Secure FIFO -- the one the ROM's waiting loop listens on -- and let that
/// set the core up and enter `entry` on `sp` with `vtor` as its vector table.
fn launch_core1(entry: u32, sp: u32, vtor: u32) -> i32 {
        if CORE1_LAUNCHED.swap(true, Ordering::AcqRel) {
                return -1;
        }
        CORE1_NS[0].store(entry, Ordering::Relaxed);
        CORE1_NS[1].store(sp, Ordering::Relaxed);
        CORE1_NS[2].store(vtor, Ordering::Release);

        wr(PSM + 4 + 0x2000, 1 << 24);
        while rd(PSM + 4) & (1 << 24) == 0 {}
        wr(PSM + 4 + 0x3000, 1 << 24);
        // out of reset, it drains its own FIFO and says so with a zero
        if fifo_pop() != 0 {
                return -2;
        }
        stage(5);

        let stack_top = unsafe { (&raw mut CORE1_STACK).cast::<u8>().add(2048) } as u32;
        let cmd = [0, 0, 1, SECURE_FLASH, stack_top, core1_secure as *const () as u32];
        let mut seq = 0;
        while seq < cmd.len() {
                if cmd[seq] == 0 {
                        fifo_drain();
                        unsafe { asm!("sev", options(nomem, nostack, preserves_flags)) };
                }
                fifo_push(cmd[seq]);
                seq = if fifo_pop() == cmd[seq] { seq + 1 } else { 0 };
        }
        stage(6);
        0
}

// ---------------------------------------------------------------------------------------------
// Faults
//
//   Recorded in the top 4 KB of the monitor's RAM, which memory.x keeps out of the link and which
// nothing on the way back through a reboot touches (the boot ROM works in the USB controller's
// memory, the bootloader at the bottom of SRAM): a magic with the run of consecutive faults in its
// low byte, the kind with the status above it, the faulting PC, and the address. The application
// reads them back with light_shell_secure_fault().
//
//   NOT THE WATCHDOG'S SCRATCH REGISTERS, which look made for it and are not: the boot ROM keeps
// 4..7 for itself, and its reboot routine stores the reboot's own parameters in 2 and 3 -- a record
// kept there arrived on the next boot with its kind intact and its PC and address zero.
const FAULT_RECORD: *mut [u32; 4] = 0x2003_f000 as *mut [u32; 4];

fn record() -> [u32; 4] {
        unsafe { FAULT_RECORD.read_volatile() }
}

fn set_record(r: [u32; 4]) {
        unsafe { FAULT_RECORD.write_volatile(r) }
}

const FAULT_MAGIC: u32 = 0x5ecf_a000;
const FAULT_SECURE: u32 = 1; // a SecureFault: the attribution unit refused an access
const FAULT_BUS: u32 = 2; // a bus error: ACCESSCTRL refused one
const FAULT_MONITOR: u32 = 3; // a fault in the monitor itself
const FAULT_RETURNED: u32 = 4; // the application's entry returned
const BOOTSEL_ASKED: u32 = 5; // not a fault: the application asked for BOOTSEL (a panic ends so)
/// How many faults in a row before the monitor stops rebooting into the same image.
const FAULT_LIMIT: u32 = 3;

/// How far the monitor's own start-up has got, for the black box: 1 clocks, 2 the chip's split,
/// 3 core 0's split, 4 the application entered, 5 core 1 reset, 6 core 1 launched, 7 core 1
/// entered the application.
static STAGE: AtomicU32 = AtomicU32::new(0);

fn stage(n: u32) {
        STAGE.fetch_max(n, Ordering::Relaxed);
}

/// What the faulting context looked like, beyond the four words the scratch registers hold.
#[derive(Clone, Copy)]
struct Context {
        lr: u32,
        exc_return: u32,
        sp: u32,
}

const NO_CONTEXT: Context = Context { lr: 0, exc_return: 0, sp: 0 };

//   THE BLACK BOX. The scratch registers survive a reboot but not a trip through BOOTSEL, and a
// board that faults before its console is up has no other way to say why. Where the build names
// a sector (LIGHT_SECURE_FAULT_LOG, a storage offset outside every partition), each boot the
// monitor ends also leaves one page there: the record, the fault registers whole, the core, the
// start-up stage, and the top of the stack it faulted on -- readable from BOOTSEL with
// `picotool save -r`. A bring-up aid; a product leaves it unset.
include!(concat!(env!("OUT_DIR"), "/fault_log.rs"));

const BLACK_BOX_MAGIC: u32 = 0x5845_4c42; // "BLEX"
static mut BLACK_BOX: [u32; 64] = [0; 64];

fn black_box(run: u32, kind: u32, pc: u32, address: u32, ctx: Context) {
        let Some(offset) = FAULT_LOG else { return };
        //   CORE 0 ONLY, WITH CORE 1 STOPPED. The other core is running the application out of the
        // flash this is about to erase, and a fetch while the erase runs returns garbage -- which
        // hung the board when the console core asked for BOOTSEL while the application core ran
        // on. Core 1 can be stopped and released into the boot ROM's wait; core 0 cannot, since
        // released it would boot the chip again under the reboot. So a boot core 1 ends leaves
        // only the scratch-register record, which the next boot reports.
        if rd(SIO) & 1 != 0 {
                return;
        }
        let other = 1 << 24; // PSM FRCE_OFF.PROC1
        wr(PSM + 4 + 0x2000, other);
        while rd(PSM + 4) & other == 0 {}
        let b = unsafe { &mut *(&raw mut BLACK_BOX) };
        b.fill(0);
        b[..16].copy_from_slice(&[
                BLACK_BOX_MAGIC,
                run,
                kind,
                pc,
                address,
                ctx.lr,
                ctx.exc_return,
                ctx.sp,
                rd(SIO), // CPUID: the core
                STAGE.load(Ordering::Relaxed),
                rd(SCB_CFSR),
                rd(SCB_HFSR),
                rd(SAU_SFSR),
                rd(SAU_SFAR),
                rd(SCB_BFAR),
                record()[0],
        ]);
        //   the stack it faulted on, where that is memory either world owns
        if (0x2000_0000..NS_RAM_END - 192).contains(&ctx.sp) {
                for i in 0..48 {
                        b[16 + i] = rd(ctx.sp + 4 * i as u32);
                }
        }
        masked(|| {
                rom::flash_op(rom::CFLASH_ERASE, rom::XIP_BASE + offset, 4096, core::ptr::null_mut());
                rom::flash_op(rom::CFLASH_PROGRAM, rom::XIP_BASE + offset, 256, b.as_mut_ptr().cast());
        });
        //   released again, into the boot ROM's wait, so nothing depends on the reboot clearing the
        // power manager's force-off
        wr(PSM + 4 + 0x3000, other);
}

fn halt(kind: u32, pc: u32, status: u32, address: u32, ctx: Context) -> ! {
        let previous = record()[0];
        let run = if previous & 0xffff_ff00 == FAULT_MAGIC { (previous & 0xff) + 1 } else { 1 };
        set_record([FAULT_MAGIC | run.min(0xff), kind | (status << 8), pc, address]);
        black_box(run, kind, pc, address, ctx);
        let how = if run >= FAULT_LIMIT || kind == FAULT_MONITOR { rom::REBOOT_BOOTSEL } else { rom::REBOOT_NORMAL };
        rom::reboot(how | rom::REBOOT_NO_RETURN_ON_SUCCESS, 10, 0, 0);
        loop {
                unsafe { asm!("wfi", options(nomem, nostack, preserves_flags)) };
        }
}

#[unsafe(naked)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn SecureFault() {
        naked_asm!("mov r0, lr", "movs r1, #{k}", "b {f}", k = const FAULT_SECURE, f = sym fault);
}

//   with BusFault left to the Secure state, a bus error the application takes -- a peripheral
// ACCESSCTRL refuses it -- escalates to this
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn HardFault() {
        naked_asm!("mov r0, lr", "movs r1, #{k}", "b {f}", k = const FAULT_BUS, f = sym fault);
}

extern "C" fn fault(exc_return: u32, kind: u32) -> ! {
        let from_ns = exc_return & (1 << 6) == 0;
        let sp: u32;
        unsafe {
                match (from_ns, exc_return & (1 << 2) != 0) {
                        (true, true) => asm!("mrs {0}, psp_ns", out(reg) sp, options(nomem, nostack, preserves_flags)),
                        (true, false) => asm!("mrs {0}, msp_ns", out(reg) sp, options(nomem, nostack, preserves_flags)),
                        (false, true) => asm!("mrs {0}, psp", out(reg) sp, options(nomem, nostack, preserves_flags)),
                        (false, false) => asm!("mrs {0}, msp", out(reg) sp, options(nomem, nostack, preserves_flags)),
                }
        }
        let pc = rd(sp + 24);
        //   24 bits of status beside the kind: SFSR whole, or CFSR's memory-management and bus bytes
        // with HFSR.FORCED (an escalated fault) as bit 16
        let (status, address) = if kind == FAULT_SECURE {
                (rd(SAU_SFSR), rd(SAU_SFAR))
        } else {
                ((rd(SCB_CFSR) & 0xffff) | (((rd(SCB_HFSR) >> 30) & 1) << 16), rd(SCB_BFAR))
        };
        halt(if from_ns { kind } else { FAULT_MONITOR }, pc, status, address, Context { lr: rd(sp + 20), exc_return, sp })
}

#[exception]
unsafe fn DefaultHandler(irq: i16) {
        halt(FAULT_MONITOR, 0, irq as u32, 0, NO_CONTEXT)
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
        halt(FAULT_MONITOR, 0, 0, 0, NO_CONTEXT)
}

// ---------------------------------------------------------------------------------------------
// The flash the application may change: the slot it is not running from, and nothing else

/// The A/B partner of the partition this image booted from, as (offset, size) in storage.
fn update_slot() -> Option<(u32, u32)> {
        let boot = rom::boot_info()?;
        let running = ((boot[0] >> 16) & 0xff) as i8;
        if running < 0 {
                return None;
        }
        let running = running as u32;
        let mut other = rom::get_b_partition(running);
        if other < 0 {
                other = (0..rom::PARTITION_TABLE_MAX_PARTITIONS).find(|&i| rom::get_b_partition(i) == running as i32)? as i32;
        }
        let (offset, size, _) = rom::partition(other as u32)?;
        Some((offset, size))
}

fn data_region() -> Option<(u32, u32)> {
        (0..rom::PARTITION_TABLE_MAX_PARTITIONS).map_while(rom::partition).find(|p| p.2 & rom::ACCEPTS_DEFAULT_FAMILY_DATA != 0).map(|p| (p.0, p.1))
}

fn within(region: Option<(u32, u32)>, offset: u32, len: u32) -> bool {
        match (region, offset.checked_add(len)) {
                (Some((start, size)), Some(end)) => offset >= start && end <= start + size,
                _ => false,
        }
}

fn flash(op: u32, offset: u32, len: u32, buf: *mut u8) -> i32 {
        masked(|| rom::flash_op(op, rom::XIP_BASE + offset, len, buf))
}

/// The commit's scratch, here rather than lent by the application: the ROM writes through it while
/// it rewrites the sector the running image's mark is in. Two sectors, word-aligned -- the ROM
/// answers success after destroying the image when it is given less.
static mut COMMIT_SCRATCH: [u32; 2048] = [0; 2048];

// ---------------------------------------------------------------------------------------------
// The calls the application makes. The names, arguments and answers are the C shell's, so the
// application side is the same code whichever world the shell runs in.

#[unsafe(no_mangle)]
pub extern "cmse-nonsecure-entry" fn light_shell_clocks(sys_hz: *mut u32, peri_hz: *mut u32) {
        out(sys_hz, clocks::SYS_HZ);
        out(peri_hz, clocks::PERI_HZ);
}

#[unsafe(no_mangle)]
pub extern "cmse-nonsecure-entry" fn light_shell_chip_revision() -> u32 {
        rd(SYSINFO) >> 28
}

/// Cycle or release blocks the application owns. Any other bit refuses the whole request.
#[unsafe(no_mangle)]
pub extern "cmse-nonsecure-entry" fn light_shell_reset_blocks(mask: u32, pulse: bool) -> i32 {
        if mask & !NS_RESETS != 0 {
                return -1;
        }
        masked(|| reset(mask, pulse));
        0
}

#[unsafe(no_mangle)]
pub extern "cmse-nonsecure-entry" fn light_shell_launch_core1(entry: u32, sp: u32, vtor: u32) -> i32 {
        //   all three must be the application's own: its code, its stack, its vector table
        let code = |a: u32| tta(a & !1) & (TT_S | TT_NSR) == TT_NSR;
        if !code(entry) || !ns_buffer(sp.wrapping_sub(8), 8, true) || !ns_buffer(vtor, 64, false) {
                return -3;
        }
        launch_core1(entry, sp, vtor)
}

#[unsafe(no_mangle)]
pub extern "cmse-nonsecure-entry" fn light_shell_boot_info(out_diagnostic: *mut u32, out_params: *mut u32) -> u32 {
        let Some(b) = rom::boot_info() else { return 0 };
        out(out_diagnostic, b[1]);
        if !out_params.is_null() && ns_buffer(out_params as u32, 8, true) {
                unsafe {
                        out_params.write_volatile(b[2]);
                        out_params.add(1).write_volatile(b[3]);
                }
        }
        b[0]
}

#[unsafe(no_mangle)]
pub extern "cmse-nonsecure-entry" fn light_shell_data_region(out_offset: *mut u32, out_size: *mut u32) -> bool {
        let Some((offset, size)) = data_region() else { return false };
        out(out_offset, offset);
        out(out_size, size);
        true
}

#[unsafe(no_mangle)]
pub extern "cmse-nonsecure-entry" fn light_shell_update_slot(out_offset: *mut u32, out_size: *mut u32) -> bool {
        let Some((offset, size)) = update_slot() else { return false };
        out(out_offset, offset);
        out(out_size, size);
        true
}

#[unsafe(no_mangle)]
pub extern "cmse-nonsecure-entry" fn light_shell_flash_erase(offset: u32, len: u32) -> i32 {
        if !within(update_slot(), offset, len) {
                return -1;
        }
        flash(rom::CFLASH_ERASE, offset, len, core::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "cmse-nonsecure-entry" fn light_shell_flash_program(offset: u32, buf: *const u8, len: u32) -> i32 {
        if !within(update_slot(), offset, len) || !ns_buffer(buf as u32, len, false) {
                return -1;
        }
        flash(rom::CFLASH_PROGRAM, offset, len, buf as *mut u8)
}

#[unsafe(no_mangle)]
pub extern "cmse-nonsecure-entry" fn light_shell_flash_read(offset: u32, buf: *mut u8, len: u32) -> i32 {
        if !(within(update_slot(), offset, len) || within(data_region(), offset, len)) || !ns_buffer(buf as u32, len, true) {
                return -1;
        }
        flash(rom::CFLASH_READ, offset, len, buf)
}

#[unsafe(no_mangle)]
pub extern "cmse-nonsecure-entry" fn light_shell_reboot_update(offset: u32) -> i32 {
        match update_slot() {
                Some((slot, _)) if slot == offset => rom::reboot(rom::REBOOT_FLASH_UPDATE | rom::REBOOT_NO_RETURN_ON_SUCCESS, 10, rom::XIP_BASE + offset, 0),
                _ => -1,
        }
}

/// Keep the running image, where it was started on approval. The application's scratch is not
/// used: the monitor lends its own, which the application cannot disturb mid-rewrite.
#[unsafe(no_mangle)]
pub extern "cmse-nonsecure-entry" fn light_shell_commit(_scratch: *mut u8, _scratch_len: u32) -> i32 {
        masked(|| rom::explicit_buy((&raw mut COMMIT_SCRATCH).cast::<u8>(), 8192))
}

#[unsafe(no_mangle)]
pub extern "cmse-nonsecure-entry" fn light_shell_reboot_diagnosing(partition: u32) -> i32 {
        rom::reboot(rom::REBOOT_NORMAL | rom::REBOOT_NO_RETURN_ON_SUCCESS, 10, partition, 0)
}

#[unsafe(no_mangle)]
pub extern "cmse-nonsecure-entry" fn light_shell_reset_to_bootsel() {
        //   a panic on a board whose console is its USB port ends here, so the black box keeps the
        // top of the stack that asked -- the one trace of a panic nobody was listening to
        let sp: u32;
        unsafe { asm!("mrs {0}, msp_ns", out(reg) sp, options(nomem, nostack, preserves_flags)) };
        black_box(0, BOOTSEL_ASKED, 0, 0, Context { lr: 0, exc_return: 0, sp });
        rom::reboot(rom::REBOOT_BOOTSEL | rom::REBOOT_NO_RETURN_ON_SUCCESS, 10, 0, 0);
}

/// The fault that ended the previous boot, if one did: `[kind | status << 8, pc, address]` and
/// the run of faults it was part of as the answer, or 0. Reading it clears it.
#[unsafe(no_mangle)]
pub extern "cmse-nonsecure-entry" fn light_shell_secure_fault(record: *mut u32) -> u32 {
        let r = self::record();
        if r[0] & 0xffff_ff00 != FAULT_MAGIC {
                return 0;
        }
        if !record.is_null() && ns_buffer(record as u32, 12, true) {
                for i in 0..3 {
                        unsafe { record.add(i).write_volatile(r[1 + i]) };
                }
        }
        set_record([0; 4]);
        r[0] & 0xff
}
