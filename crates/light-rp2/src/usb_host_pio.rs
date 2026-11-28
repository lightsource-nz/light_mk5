//! The PIO host role: a full-speed USB host controller with no USB controller in it. The bus
//! ([`crate::usb_pio`]) moves one packet at a time; this module is the frame engine that turns
//! packets into transfers, and the [`HostController`] face the ecosystem's host stack drives --
//! so enumeration, hub handling and the MIDI class above are the same code as the native host
//! role's, and only the thing under them changed.
//!
//! THE ENGINE RUNS FROM A ONE-MILLISECOND TIMER INTERRUPT, not from the runtime loop, and that
//! is a departure from how every other stack in this port is driven. A full-speed host must
//! start a frame every millisecond, and inside a transaction the answers come within sixteen
//! bit times -- about a microsecond. Neither can wait for a runtime pass. So the frame handler
//! owns the wire: on each tick it sends the start-of-frame, runs one transaction for every
//! queued transfer, watches for the device going away, and returns. The futures the host stack
//! polls do no bus work at all; they queue a transfer in a slot, read its outcome, and free the
//! slot -- the handshake between them is a few words in memory, written by one side at a time.
//!
//! One transaction per endpoint per frame, as the reference host does it. That bounds a frame's
//! work to a few hundred microseconds with every slot busy, and bounds the latency of any
//! endpoint to a millisecond -- which is the interval the native controller polls a MIDI
//! endpoint at anyway. Two exceptions run from the thread side between frames, when the frame
//! has room for them: a bulk OUT's first packet goes the moment it is queued (see `send_now`),
//! so a forwarded message does not wait for the next frame; and an instrument's input is asked
//! for its next packet four times a frame (see `poll_now`), so a message waits a quarter of a
//! frame for it at most rather than a whole one.
//!
//! What the two sides share is in one static, and the rule is simple because the handler and
//! the futures run on the SAME core: the handler is atomic against everything else on that
//! core, and the futures touch the engine only inside the port's critical section, which keeps
//! the handler out for the few hundred nanoseconds it takes. No flag is checked twice, no
//! transfer is "started" while being cancelled, because nothing interleaves.
//!
//! Full speed only: a low-speed device is reported as present and left alone, and a request to
//! talk through a hub with a preamble is refused. See the bus module for why.

use core::cell::{Cell, UnsafeCell};
use core::marker::PhantomData;
use core::pin::Pin;
use core::sync::atomic::{AtomicU32, Ordering};
use core::task::{Context, Poll};

use cotton_usb_host::host_controller::{DataPhase, DeviceStatus, HostController, InterruptPacket, TransferExtras, TransferType, UsbError, UsbSpeed};
use cotton_usb_host::wire::SetupPacket;
use futures::Stream;

use crate::pac;
use crate::usb_pio::{self, LineState, PioUsbBus, ENCODED_MAX, MAX_PACKET, PID_ACK, PID_DATA0, PID_DATA1, PID_IN, PID_NAK, PID_OUT, PID_SETUP, PID_SOF, PID_STALL, SYNC};

/// Transfer slots: every control, bulk and interrupt transfer in flight holds one. Four
/// instruments behind a hub want a control and two data endpoints each plus the hub's own two,
/// which leaves room for a transfer or two in passing.
pub const SLOTS: usize = 16;

/// Frames a non-periodic transfer may be answered NAK before it is given up on: the five
/// seconds the specification allows a device to complete a request.
const NAK_TIMEOUT_FRAMES: u16 = 5_000;
/// Transactions in a row with no sound answer before a transfer fails: the reference host's
/// number.
const MAX_RETRIES: u8 = 3;
/// The ring an interrupt pipe keeps its packets in between the frame that received them and the
/// poll that collects them. It holds one fewer than its length -- head meeting tail is empty --
/// so four: a runtime pass that writes to four instruments, a frame each, before it reads again.
/// A full ring is not polled (see `frame`), so a slow pass delays an instrument's input rather
/// than losing it.
const PIPE_RING: usize = 5;

/// The hardware alarm the frame tick runs on. The SDK's own alarm pool takes the last one;
/// this is the one below it.
const ALARM: usize = 2;
const FRAME_US: u32 = 1_000;
/// How early the frame alarm fires, for the handler to wait out to the exact microsecond: more
/// than the interrupt latency the application's critical sections cause. See `frame_irq`.
const SOF_LEAD_US: u32 = 30;
/// How far ahead of the clock a newly set alarm must be to be sure of being reached: the write
/// itself takes time, and a target the counter passes before it lands is one it never meets.
const ALARM_MARGIN_US: i32 = 5;
/// How long before the frame alarm a transaction may still be run from the thread side (see
/// `send_now` and `poll_now`): a full 64-byte packet with its token and handshake is about
/// 60 us on the wire, and the bus must be quiet, with interrupts back on, when the alarm fires.
const AT_ONCE_US: i32 = 120;
/// How often an instrument's input is asked for its next packet between frames (see
/// `poll_now`): four times a frame.
const PIPE_POLL_US: u32 = 250;

unsafe extern "C" {
        //   the SDK owns the RAM vector table; the handler is installed through it
        fn irq_set_exclusive_handler(num: u32, handler: extern "C" fn());
        fn irq_set_enabled(num: u32, enabled: bool);
}

//   `In` first: it is the empty slot's value, and an engine whose every field is zero at rest is
// placed in .bss rather than copied out of the image at boot
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Token {
        In,
        Out,
        Setup,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Outcome {
        Pending,
        Complete,
        Stalled,
        /// No sound answer after the retries: the device is gone or broken.
        Error,
        /// Answered NAK for longer than a request may take.
        Timeout,
}

/// One transfer: where it goes, how far it has got, and what became of it.
struct Slot {
        /// Held by a future or a pipe. Nothing in the slot means anything otherwise.
        allocated: bool,
        /// Queued for the frame handler. Cleared by the handler when the transfer ends, and
        /// by the thread side when it is cancelled.
        has_transfer: bool,
        token: Token,
        address: u8,
        endpoint: u8,
        max_packet: u16,
        /// The data toggle: 0 or 1.
        data_id: u8,
        /// The application's buffer -- the future's borrow, valid while the slot is allocated.
        buf: *mut u8,
        total: u16,
        actual: u16,
        /// A zero-length packet still owed after a whole-multiple OUT.
        zlp_pending: bool,
        /// An interrupt pipe: re-armed by the handler after every packet, polled every
        /// `interval` frames, its packets kept in the ring below.
        periodic: bool,
        interval: u8,
        countdown: u8,
        outcome: Outcome,
        failed: u8,
        naks: u16,
        /// The next packet to send, raw and then encoded for the transmitter. The raw copy lives
        /// here rather than on the handler's stack so that building it is a few stores and not
        /// a call into the flash-resident clear routine.
        packet: [u8; MAX_PACKET + 4],
        encoded: [u8; ENCODED_MAX],
        encoded_len: u8,
        ring: [InterruptPacket; PIPE_RING],
        ring_head: u8,
        ring_tail: u8,
        ring_dropped: u32,
        /// When an interrupt pipe was last polled, by the frame or between frames.
        polled_at: u32,
}

/// Every field zero: see `Token`. The packet size and the interval are set when a slot is taken.
const EMPTY_SLOT: Slot = Slot {
        allocated: false,
        has_transfer: false,
        token: Token::In,
        address: 0,
        endpoint: 0,
        max_packet: 0,
        data_id: 0,
        buf: core::ptr::null_mut(),
        total: 0,
        actual: 0,
        zlp_pending: false,
        periodic: false,
        interval: 0,
        countdown: 0,
        outcome: Outcome::Pending,
        failed: 0,
        naks: 0,
        packet: [0; MAX_PACKET + 4],
        encoded: [0; ENCODED_MAX],
        encoded_len: 0,
        ring: [const { InterruptPacket::new() }; PIPE_RING],
        ring_head: 0,
        ring_tail: 0,
        ring_dropped: 0,
        polled_at: 0,
};

/// The root port: what is attached and whether the bus is running.
struct Root {
        connected: bool,
        low_speed: bool,
        /// No frames while true: from an attach until the first reset, and during one. Means
        /// nothing while nothing is attached, which is why it rests at false.
        suspended: bool,
        /// A connect or disconnect the detect stream has not yet reported.
        detect_pending: bool,
        frame: u32,
        /// The next start-of-frame, encoded.
        sof: [u8; usb_pio::encoded_len(4)],
        sof_len: u8,
}

/// What the handler counts, for the console.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
        pub frames: u32,
        /// The longest a frame handler has run, in microseconds.
        pub worst_frame_us: u32,
        /// The furthest behind its due time a SOF has gone out, in microseconds: nonzero only
        /// when the frame interrupt was taken later than its lead.
        pub worst_late_us: u32,
        /// Transfers that failed for want of an answer, and runs of an interrupt pipe's polls
        /// that went unanswered (the pipe carries on). The two below are parts of it.
        pub errors: u32,
        /// Bulk OUTs that failed: what they carried never reached the device.
        pub failed_writes: u32,
        /// Runs of an interrupt pipe's polls that went unanswered. Nothing is lost by one: the
        /// device keeps what it had and is asked again.
        pub pipe_miss_runs: u32,
        /// Single transactions that went unanswered and were tried again, IN polls and OUT
        /// writes: retried, so not lost unless a run of them failed the transfer.
        pub missed_in: u32,
        pub missed_out: u32,
        /// Packets an interrupt pipe lost because nothing collected the ones before.
        pub pipe_dropped: u32,
        /// Transactions a device answered at all, well-formed or not.
        pub answered: u32,
        /// The most recent transaction that went unanswered, as the receiver saw it.
        pub last_miss: Miss,
        /// Microseconds the engine has held its core: every frame handler from its entry --
        /// the wait for the SOF's exact microsecond included, since that is spent spinning --
        /// and every bulk OUT sent the moment it was queued.
        pub busy_us: u64,
        /// The part of `busy_us` that was bulk OUTs sent the moment they were queued.
        pub send_now_us: u64,
        /// The part of `busy_us` that was instruments' inputs polled between frames.
        pub poll_now_us: u64,
        /// The most of `busy_us` in any one second, counted in whole thousand-frame seconds.
        pub peak_second_us: u32,
        /// Sends whose end never came and receives that would not stop, each cut off at its
        /// bound rather than holding the core (the bus's own counts).
        pub sends_cut_off: u32,
        pub receives_cut_off: u32,
}

/// What the receiver saw on an unanswered transaction: the token that was sent, whether a
/// reply began inside the turnaround, how many bytes of it arrived, and the first two (SYNC and
/// PID, when they are sound). This is what tells a silent device from a reply this end could
/// not decode.
#[derive(Clone, Copy, Debug, Default)]
pub struct Miss {
        pub token: u8,
        pub started: u8,
        pub bytes: u8,
        pub first: [u8; 2],
}

/// Record a miss from the bus's last receive. Before `end_receive`, which forgets the PID.
#[inline(always)]
fn note_miss(bus: &PioUsbBus, token: u8, stats: &mut Stats) {
        stats.last_miss = Miss { token, started: bus.rx_started, bytes: bus.rx_count, first: [bus.rx[0], bus.rx[1]] };
        if token == PID_IN {
                stats.missed_in = stats.missed_in.wrapping_add(1);
        } else if token == PID_OUT {
                stats.missed_out = stats.missed_out.wrapping_add(1);
        }
}

/// The scope trigger, packed into one word so the transactions read it with a single load: the
/// pin in the low byte, the device address (or `TRIGGER_ANY`) in the next, the mode and the
/// enable above. Zero is off.
static TRIGGER: AtomicU32 = AtomicU32::new(0);
const TRIGGER_ON: u32 = 1 << 31;
const TRIGGER_MISSES: u32 = 1 << 16;
const TRIGGER_ANY: u8 = 0xFF;

/// What the trigger asks of a transaction to `address`: the pin's mask, or 0 if the trigger is
/// off or meant for another device, and whether it marks misses rather than every transaction.
#[inline(always)]
fn trigger_for(address: u8) -> (u32, bool) {
        let t = TRIGGER.load(Ordering::Relaxed);
        let wanted = ((t >> 8) & 0xFF) as u8;
        if t & TRIGGER_ON == 0 || (wanted != TRIGGER_ANY && wanted != address) {
                return (0, false);
        }
        (1 << (t & 0x1F), t & TRIGGER_MISSES != 0)
}

/// Drive the trigger pin: a mask of 0 changes no pin.
#[inline(always)]
fn trigger_pin(mask: u32, high: bool) {
        let sio = unsafe { &*pac::SIO::ptr() };
        if high {
                sio.gpio_out_set().write(|w| unsafe { w.bits(mask) });
        } else {
                sio.gpio_out_clr().write(|w| unsafe { w.bits(mask) });
        }
}

/// The trigger at a transaction's start: raised for every transaction, or -- marking misses --
/// lowered, which ends the pulse the device's last miss raised.
#[inline(always)]
fn trigger_start(mask: u32, misses: bool) {
        trigger_pin(mask, !misses);
}

/// The trigger at a transaction's end: lowered for every transaction, or raised on a miss and
/// left up until the next transaction to the device or the next frame, whichever is first -- a
/// pulse long enough for any scope to see, and never one stuck high by a device that has gone.
#[inline(always)]
fn trigger_end(mask: u32, misses: bool, missed: bool) {
        if !misses {
                trigger_pin(mask, false);
        } else if missed {
                trigger_pin(mask, true);
        }
}

/// The trigger at a frame's start: a miss's pulse ends here at the latest.
#[inline(always)]
fn trigger_frame() {
        let t = TRIGGER.load(Ordering::Relaxed);
        if t & (TRIGGER_ON | TRIGGER_MISSES) == TRIGGER_ON | TRIGGER_MISSES {
                trigger_pin(1 << (t & 0x1F), false);
        }
}

struct Engine {
        bus: Option<PioUsbBus>,
        root: Root,
        slots: [Slot; SLOTS],
        stats: Stats,
        /// The alarm's next target, kept so the tick does not drift.
        alarm_target: u32,
        /// `busy_us` so far in the current thousand frames, for `peak_second_us`.
        second_busy_us: u32,
}

/// The one engine, shared between the frame handler and the thread side on one core.
struct Shared(UnsafeCell<Engine>);

// SAFETY: see the module's note -- the handler is the only interrupt-context user and is
// atomic against the thread side, which enters only under the critical section
unsafe impl Sync for Shared {}

//   all zero at rest, so it is .bss: six kilobytes that would otherwise be in the image and
// copied out of it at every boot
static ENGINE: Shared = Shared(UnsafeCell::new(Engine {
        bus: None,
        root: Root { connected: false, low_speed: false, suspended: false, detect_pending: false, frame: 0, sof: [0; usb_pio::encoded_len(4)], sof_len: 0 },
        slots: [EMPTY_SLOT; SLOTS],
        stats: Stats { frames: 0, worst_frame_us: 0, worst_late_us: 0, errors: 0, failed_writes: 0, pipe_miss_runs: 0, missed_in: 0, missed_out: 0, pipe_dropped: 0, answered: 0, last_miss: Miss { token: 0, started: 0, bytes: 0, first: [0; 2] }, busy_us: 0, send_now_us: 0, poll_now_us: 0, peak_second_us: 0, sends_cut_off: 0, receives_cut_off: 0 },
        alarm_target: 0,
        second_busy_us: 0,
}));

/// The thread side's one door into the engine: a critical section, so the frame handler
/// cannot run while the closure does.
#[inline(always)]
fn with<R>(f: impl FnOnce(&mut Engine) -> R) -> R {
        critical_section::with(|_| {
                // SAFETY: interrupts are off on this core, so the handler is not running, and
                // the other core never touches the engine
                f(unsafe { &mut *ENGINE.0.get() })
        })
}

#[inline(always)]
fn micros() -> u32 {
        let timer = unsafe { &*pac::TIMER0::ptr() };
        timer.timerawl().read().bits()
}

/// End this pass of the host task: pending once, ready the next time it is polled.
async fn yield_now() {
        let mut yielded = false;
        core::future::poll_fn(|_cx| {
                if yielded {
                        Poll::Ready(())
                } else {
                        yielded = true;
                        Poll::Pending
                }
        })
        .await
}

// --- the frame handler ----------------------------------------------------------------------------------

/// The tick: every millisecond, from the alarm.
#[unsafe(link_section = ".time_critical.light_usb_pio_frame")]
extern "C" fn frame_irq() {
        // SAFETY: the handler is the one interrupt-context user; see the module's note
        let e = unsafe { &mut *ENGINE.0.get() };
        let entered = micros();
        let timer = unsafe { &*pac::TIMER0::ptr() };
        timer.intr().write(|w| w.alarm_2().clear_bit_by_one());
        //   THE SOF GOES OUT ON THE MICROSECOND, not whenever the interrupt is taken. A hub times
        // each frame's end from the SOFs it has seen, and a frame that starts late followed by
        // one on time is a SHORT frame to the hub: its end-of-frame point lands a few
        // microseconds into the next frame, where a device behind it is answering -- and a
        // device still transmitting at that point is babble, for which the hub disables its
        // port. On a core that also runs the application the interrupt is taken 2 to 18 us
        // late, varying frame to frame, and an instrument behind the board's hub lost its port
        // within a second. So the alarm fires SOF_LEAD_US early and the handler waits out the
        // rest; latency inside the lead no longer reaches the wire
        while (e.alarm_target.wrapping_sub(micros()) as i32) > 0 {}
        let began = micros();
        //   how far behind its due time the SOF still goes: zero unless the interrupt was
        // taken later than the lead
        let late = began.wrapping_sub(e.alarm_target);
        if late < 0x8000_0000 && late > e.stats.worst_late_us {
                e.stats.worst_late_us = late;
        }
        e.alarm_target = e.alarm_target.wrapping_add(FRAME_US);
        //   A TARGET ALREADY IN THE PAST IS NEVER REACHED. The alarm fires on its counter becoming
        // EQUAL to the target, so one that is set behind the time waits for the 32-bit microsecond
        // count to come round again -- seventy-one minutes in which no frame is sent and the bus is
        // dead. That is where a long interrupts-off window leaves this tick: the boot ROM's commit
        // of an image on approval holds core 0 for tens of milliseconds, and the host never sent
        // another frame afterwards. So the frames that window swallowed are skipped, whole frames
        // at a time to keep the phase, until the target is ahead of the clock again. The devices
        // saw a bus that went quiet and comes back, which a cable can do too
        while (e.alarm_target.wrapping_sub(SOF_LEAD_US).wrapping_sub(micros()) as i32) < ALARM_MARGIN_US {
                e.alarm_target = e.alarm_target.wrapping_add(FRAME_US);
        }
        timer.alarm2().write(|w| unsafe { w.bits(e.alarm_target.wrapping_sub(SOF_LEAD_US)) });
        frame(e);
        let ended = micros();
        let took = ended.wrapping_sub(began);
        if took > e.stats.worst_frame_us {
                e.stats.worst_frame_us = took;
        }
        e.stats.frames = e.stats.frames.wrapping_add(1);
        count_busy(e, ended.wrapping_sub(entered));
        if e.stats.frames % 1_000 == 0 {
                if e.second_busy_us > e.stats.peak_second_us {
                        e.stats.peak_second_us = e.second_busy_us;
                }
                e.second_busy_us = 0;
        }
}

/// Time the engine held its core, into the totals.
#[inline(always)]
fn count_busy(e: &mut Engine, us: u32) {
        e.stats.busy_us = e.stats.busy_us.wrapping_add(u64::from(us));
        e.second_busy_us = e.second_busy_us.saturating_add(us);
}

#[inline(always)]
fn frame(e: &mut Engine) {
        let Engine { bus, root, slots, stats, .. } = e;
        let Some(bus) = bus.as_mut() else { return };
        trigger_frame();
        if root.connected {
                if !root.suspended && !connection_check(bus, root, slots, stats) {
                        return;
                }
                if !root.suspended && !root.low_speed {
                        bus.send(&root.sof[..usize::from(root.sof_len)]);
                        for slot in slots.iter_mut() {
                                if !(slot.allocated && slot.has_transfer) {
                                        continue;
                                }
                                if slot.periodic {
                                        if slot.countdown > 0 {
                                                slot.countdown -= 1;
                                                continue;
                                        }
                                        //   A FULL RING IS NOT POLLED. A packet received now would
                                        // be acknowledged -- the device drops its copy -- and then
                                        // have nowhere to go: every other packet from an instrument
                                        // sending each frame was lost that way while the runtime
                                        // was busy writing. Left unasked, the device keeps it and
                                        // offers it again at the next poll
                                        if ring_full(slot) {
                                                continue;
                                        }
                                        slot.countdown = slot.interval.saturating_sub(1);
                                        slot.polled_at = micros();
                                }
                                match slot.token {
                                        Token::Setup => setup_transaction(bus, slot, stats),
                                        Token::In => in_transaction(bus, slot, stats),
                                        Token::Out => out_transaction(bus, slot, stats),
                                }
                        }
                }
        } else {
                let state = bus.line_state();
                match state {
                        LineState::FullSpeedIdle | LineState::LowSpeedIdle => {
                                root.low_speed = state == LineState::LowSpeedIdle;
                                root.connected = true;
                                // a bus reset comes before any traffic: the stack asks for it
                                root.suspended = true;
                                root.detect_pending = true;
                        }
                        _ => {}
                }
        }
        root.frame = root.frame.wrapping_add(1);
        let n = (root.frame & 0x7FF) as u16;
        let packet = [SYNC, PID_SOF, (n & 0xFF) as u8, (usb_pio::crc5(n) << 3) | (n >> 8) as u8];
        root.sof_len = usb_pio::encode(&packet, &mut root.sof) as u8;
}

/// Still attached? Two microseconds of SE0 says not: every transfer fails, and the detect
/// stream is told.
#[inline(always)]
fn connection_check(bus: &PioUsbBus, root: &mut Root, slots: &mut [Slot; SLOTS], stats: &mut Stats) -> bool {
        if bus.line_state() != LineState::Se0 {
                return true;
        }
        spin_us(1);
        if bus.line_state() != LineState::Se0 {
                return true;
        }
        spin_us(1);
        root.connected = false;
        root.suspended = true;
        root.detect_pending = true;
        for slot in slots.iter_mut() {
                if slot.allocated && slot.has_transfer {
                        complete(slot, Outcome::Error, stats);
                }
        }
        false
}

#[inline(always)]
fn spin_us(us: u32) {
        let start = micros();
        while micros().wrapping_sub(start) < us + 1 {}
}

#[inline(always)]
fn transaction_len(slot: &Slot) -> u16 {
        let remaining = slot.total.saturating_sub(slot.actual);
        remaining.min(slot.max_packet)
}

/// End a transfer: the outcome for its future, the slot's queue flag cleared.
#[inline(always)]
fn complete(slot: &mut Slot, outcome: Outcome, stats: &mut Stats) {
        slot.has_transfer = false;
        slot.outcome = outcome;
        if matches!(outcome, Outcome::Error | Outcome::Timeout) {
                stats.errors = stats.errors.wrapping_add(1);
                if slot.token == Token::Out && slot.endpoint != 0 {
                        stats.failed_writes = stats.failed_writes.wrapping_add(1);
                }
        }
}

/// Encode the next data packet of an OUT or SETUP transfer: SYNC, the data PID, the bytes and
/// their CRC.
#[unsafe(link_section = ".time_critical.light_usb_pio_prepare_tx")]
#[inline(never)]
fn prepare_tx_data(slot: &mut Slot) {
        let n = usize::from(transaction_len(slot));
        slot.packet[0] = SYNC;
        slot.packet[1] = if slot.data_id == 1 { PID_DATA1 } else { PID_DATA0 };
        if n > 0 {
                // SAFETY: the future that queued this transfer holds the borrow of `buf`, which
                // is `total` bytes long, for as long as the slot is allocated
                let src = unsafe { core::slice::from_raw_parts(slot.buf.add(usize::from(slot.actual)), n) };
                for (d, s) in slot.packet[2..2 + n].iter_mut().zip(src) {
                        *d = *s;
                }
        }
        let crc = usb_pio::crc16(&slot.packet[2..2 + n]);
        slot.packet[2 + n] = (crc & 0xFF) as u8;
        slot.packet[3 + n] = (crc >> 8) as u8;
        let Slot { packet, encoded, encoded_len, .. } = slot;
        *encoded_len = usb_pio::encode(&packet[..n + 4], encoded) as u8;
}

/// `n` bytes moved: advance, toggle, and decide whether the transfer is done -- a short packet
/// or the whole length ends it, unless a zero-length packet is still owed.
#[inline(always)]
fn advance(slot: &mut Slot, n: u16, stats: &mut Stats) {
        slot.actual = slot.actual.wrapping_add(n);
        slot.data_id ^= 1;
        let whole = slot.actual >= slot.total;
        if whole && slot.zlp_pending && n == slot.max_packet {
                // the last full packet went; one empty one follows
                slot.zlp_pending = false;
                prepare_tx_data(slot);
                return;
        }
        if n < slot.max_packet || whole {
                if slot.periodic {
                        publish_pipe_packet(slot, stats);
                } else {
                        complete(slot, Outcome::Complete, stats);
                }
        } else if slot.token == Token::Out {
                prepare_tx_data(slot);
        }
}

/// No room for another packet: the entry at the head would be the tail's.
#[inline(always)]
fn ring_full(slot: &Slot) -> bool {
        (usize::from(slot.ring_head) + 1) % PIPE_RING == usize::from(slot.ring_tail)
}

/// An interrupt pipe received a packet into the ring's head entry: hand it over and re-arm.
#[inline(always)]
fn publish_pipe_packet(slot: &mut Slot, stats: &mut Stats) {
        let head = usize::from(slot.ring_head);
        slot.ring[head].size = slot.actual as u8;
        slot.ring[head].address = slot.address;
        slot.ring[head].endpoint = slot.endpoint;
        let next = ((head + 1) % PIPE_RING) as u8;
        if next == slot.ring_tail {
                //   never, now that a full ring is not polled; counted should it ever happen
                slot.ring_dropped = slot.ring_dropped.wrapping_add(1);
                stats.pipe_dropped = stats.pipe_dropped.wrapping_add(1);
        } else {
                slot.ring_head = next;
        }
        slot.actual = 0;
        slot.has_transfer = true;
}

#[unsafe(link_section = ".time_critical.light_usb_pio_in")]
#[inline(never)]
fn in_transaction(bus: &mut PioUsbBus, slot: &mut Slot, stats: &mut Stats) {
        let expect = if slot.data_id == 1 { PID_DATA1 } else { PID_DATA0 };
        let (trigger, misses) = trigger_for(slot.address);
        trigger_start(trigger, misses);
        bus.prepare_receive();
        bus.send_token(PID_IN, slot.address, slot.endpoint);
        bus.start_receive();
        let got = bus.receive_packet_and_handshake(PID_ACK);
        let pid = bus.rx[1];
        let mut sound = true;
        match got {
                Some(len) => {
                        if pid == expect {
                                let n = len.min(usize::from(transaction_len(slot)));
                                if slot.periodic {
                                        let head = usize::from(slot.ring_head);
                                        let dst = &mut slot.ring[head].data;
                                        for i in 0..n {
                                                dst[i] = bus.rx[2 + i];
                                        }
                                } else if n > 0 {
                                        // SAFETY: as in prepare_tx_data -- the future's borrow
                                        let dst = unsafe { core::slice::from_raw_parts_mut(slot.buf.add(usize::from(slot.actual)), n) };
                                        for i in 0..n {
                                                dst[i] = bus.rx[2 + i];
                                        }
                                }
                                advance(slot, n as u16, stats);
                        }
                        //   the other toggle: the device re-sent what was already taken, because
                        // its ACK was lost. Acknowledged again above; nothing to keep
                }
                None => {
                        if pid == PID_NAK {
                                nak(slot, stats);
                        } else if pid == PID_STALL {
                                complete(slot, Outcome::Stalled, stats);
                        } else {
                                note_miss(bus, PID_IN, stats);
                                sound = false;
                                slot.failed += 1;
                                if slot.failed >= MAX_RETRIES {
                                        if slot.periodic {
                                                //   A PIPE OUTLIVES ITS MISSES. Nobody is waiting on
                                                // an interrupt pipe's outcome, and nothing re-arms one
                                                // that completes: ending it here stopped an
                                                // instrument's input for good after three silent
                                                // polls, and every note after that was never asked
                                                // for. Counted, and polled again at its interval; a
                                                // device that has really gone is the detach's
                                                // business, which drops the pipe
                                                slot.failed = 0;
                                                stats.errors = stats.errors.wrapping_add(1);
                                                stats.pipe_miss_runs = stats.pipe_miss_runs.wrapping_add(1);
                                        } else {
                                                complete(slot, Outcome::Error, stats);
                                        }
                                }
                        }
                }
        }
        if sound {
                slot.failed = 0;
                stats.answered = stats.answered.wrapping_add(1);
        }
        trigger_end(trigger, misses, !sound);
        bus.end_receive();
}

#[unsafe(link_section = ".time_critical.light_usb_pio_out")]
#[inline(never)]
fn out_transaction(bus: &mut PioUsbBus, slot: &mut Slot, stats: &mut Stats) {
        let n = transaction_len(slot);
        let (trigger, misses) = trigger_for(slot.address);
        trigger_start(trigger, misses);
        bus.prepare_receive();
        bus.send_token(PID_OUT, slot.address, slot.endpoint);
        bus.send(&slot.encoded[..usize::from(slot.encoded_len)]);
        bus.start_receive();
        let handshake = bus.wait_handshake();
        let mut sound = true;
        if handshake == PID_ACK {
                advance(slot, n, stats);
        } else if handshake == PID_NAK {
                nak(slot, stats);
        } else if handshake == PID_STALL {
                complete(slot, Outcome::Stalled, stats);
        } else {
                note_miss(bus, PID_OUT, stats);
                sound = false;
                slot.failed += 1;
                if slot.failed >= MAX_RETRIES {
                        complete(slot, Outcome::Error, stats);
                }
        }
        if sound {
                slot.failed = 0;
                stats.answered = stats.answered.wrapping_add(1);
        }
        trigger_end(trigger, misses, !sound);
        bus.end_receive();
}

#[unsafe(link_section = ".time_critical.light_usb_pio_setup")]
#[inline(never)]
fn setup_transaction(bus: &mut PioUsbBus, slot: &mut Slot, stats: &mut Stats) {
        let (trigger, misses) = trigger_for(slot.address);
        trigger_start(trigger, misses);
        bus.prepare_receive();
        bus.send_token(PID_SETUP, slot.address, 0);
        bus.send(&slot.encoded[..usize::from(slot.encoded_len)]);
        bus.start_receive();
        let handshake = bus.wait_handshake();
        if handshake == PID_ACK {
                slot.actual = 8;
                slot.failed = 0;
                stats.answered = stats.answered.wrapping_add(1);
                complete(slot, Outcome::Complete, stats);
        } else {
                // a setup is never NAKed: anything but an ACK is a retry
                note_miss(bus, PID_SETUP, stats);
                slot.failed += 1;
                if slot.failed >= MAX_RETRIES {
                        complete(slot, Outcome::Error, stats);
                }
        }
        trigger_end(trigger, misses, handshake != PID_ACK);
        bus.end_receive();
}

#[inline(always)]
fn nak(slot: &mut Slot, stats: &mut Stats) {
        if slot.periodic {
                return;
        }
        slot.naks = slot.naks.saturating_add(1);
        if slot.naks >= NAK_TIMEOUT_FRAMES {
                complete(slot, Outcome::Timeout, stats);
        }
}

// --- the thread side: transfers as futures -------------------------------------------------------------------

/// What a transfer asks for.
#[derive(Clone, Copy)]
struct Request {
        token: Token,
        address: u8,
        endpoint: u8,
        max_packet: u16,
        data_id: u8,
        buf: *mut u8,
        len: u16,
        zlp: bool,
}

/// Queue a transfer in a free slot, or `None` if every slot is held.
fn submit(r: Request) -> Option<usize> {
        with(|e| {
                let idx = e.slots.iter().position(|s| !s.allocated)?;
                let slot = &mut e.slots[idx];
                *slot = Slot { allocated: true, has_transfer: true, token: r.token, address: r.address, endpoint: r.endpoint, max_packet: r.max_packet, data_id: r.data_id, buf: r.buf, total: r.len, zlp_pending: r.zlp && r.len > 0 && r.len % r.max_packet == 0, ..EMPTY_SLOT };
                if matches!(r.token, Token::Out | Token::Setup) {
                        prepare_tx_data(slot);
                }
                if r.token == Token::Out && r.endpoint != 0 {
                        send_now(e, idx);
                }
                Some(idx)
        })
}

/// A bulk OUT's first packet, sent the moment it is queued rather than at the next frame, when
/// there is time before the alarm.
///
///   WAITING FOR THE TICK COST A MILLISECOND ON EVERY MESSAGE FORWARDED. A message read from
/// one instrument in a frame's poll reaches the runtime within that frame, but the write to the
/// next instrument then waited for the following frame. A transaction may go anywhere in a frame
/// that leaves it finished before the next SOF, and here the bus is free: this runs inside the
/// critical section, so the frame handler is not mid-transaction and cannot start one. Whatever
/// is not finished here -- a NAK, the packets after the first -- carries on at the frame ticks
/// as before. Control transfers and the interrupt pipes stay on the tick.
#[inline(always)]
fn send_now(e: &mut Engine, idx: usize) {
        let Engine { bus, root, slots, stats, alarm_target, .. } = e;
        let Some(bus) = bus.as_mut() else { return };
        if !root.connected || root.suspended || root.low_speed {
                return;
        }
        let began = micros();
        let before_alarm = alarm_target.wrapping_sub(SOF_LEAD_US).wrapping_sub(began) as i32;
        if before_alarm < AT_ONCE_US {
                return;
        }
        out_transaction(bus, &mut slots[idx], stats);
        let took = micros().wrapping_sub(began);
        e.stats.send_now_us = e.stats.send_now_us.wrapping_add(u64::from(took));
        count_busy(e, took);
}

/// An instrument's input asked for its next packet now, between frames, when the stack finds
/// its ring empty and a quarter of a frame has passed since it was last asked.
///
///   THE FRAME'S ONE POLL WAS MOST OF WHAT A MESSAGE WAITED. An instrument cannot send until
/// it is asked, and asked once a frame, a message waited anywhere up to a millisecond for it.
/// MIDI's endpoints are bulk, which a host may poll as often as the bus allows; this polls them
/// four times a frame, from the thread side under the critical section as `send_now` does.
/// Only a pipe opened to be polled every frame is polled between them -- an instrument's input.
/// A hub's status pipe is a true interrupt endpoint with an interval of its own, and stays on
/// the frame ticks.
#[inline(always)]
fn poll_now(e: &mut Engine, idx: usize) {
        let Engine { bus, root, slots, stats, alarm_target, .. } = e;
        let Some(bus) = bus.as_mut() else { return };
        if !root.connected || root.suspended || root.low_speed {
                return;
        }
        let slot = &mut slots[idx];
        if !(slot.allocated && slot.has_transfer && slot.periodic && slot.interval == 1) || ring_full(slot) {
                return;
        }
        let began = micros();
        if began.wrapping_sub(slot.polled_at) < PIPE_POLL_US {
                return;
        }
        let before_alarm = alarm_target.wrapping_sub(SOF_LEAD_US).wrapping_sub(began) as i32;
        if before_alarm < AT_ONCE_US {
                return;
        }
        slot.polled_at = began;
        in_transaction(bus, slot, stats);
        let took = micros().wrapping_sub(began);
        e.stats.poll_now_us = e.stats.poll_now_us.wrapping_add(u64::from(took));
        count_busy(e, took);
}

/// A transfer in flight: resolves to the bytes moved and the data toggle after it. Dropping
/// it cancels the transfer.
struct Transfer<'a> {
        slot: Option<usize>,
        request: Option<Request>,
        _buf: PhantomData<&'a mut [u8]>,
}

impl<'a> Transfer<'a> {
        fn new(request: Request) -> Self {
                Self { slot: None, request: Some(request), _buf: PhantomData }
        }
}

impl core::future::Future for Transfer<'_> {
        type Output = Result<(usize, u8), UsbError>;

        fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
                // a slot is taken when one is free; until then the request waits here
                if self.slot.is_none() {
                        let Some(r) = self.request else { return Poll::Pending };
                        match submit(r) {
                                Some(idx) => {
                                        self.slot = Some(idx);
                                        self.request = None;
                                }
                                None => return Poll::Pending,
                        }
                }
                let idx = self.slot.expect("a slot");
                let done = with(|e| {
                        let s = &mut e.slots[idx];
                        match s.outcome {
                                Outcome::Pending => None,
                                o => {
                                        let result = (usize::from(s.actual), s.data_id);
                                        s.allocated = false;
                                        Some((o, result))
                                }
                        }
                });
                match done {
                        None => Poll::Pending,
                        Some((outcome, (actual, data_id))) => {
                                self.slot = None;
                                Poll::Ready(match outcome {
                                        Outcome::Complete => Ok((actual, data_id)),
                                        Outcome::Stalled => Err(UsbError::Stall),
                                        Outcome::Timeout => Err(UsbError::Timeout),
                                        // no answer at all: the stack's word for a device that stopped talking
                                        Outcome::Error | Outcome::Pending => Err(UsbError::Timeout),
                                })
                        }
                }
        }
}

impl Drop for Transfer<'_> {
        fn drop(&mut self) {
                if let Some(idx) = self.slot {
                        with(|e| {
                                e.slots[idx].has_transfer = false;
                                e.slots[idx].allocated = false;
                        });
                }
        }
}

// --- the controller --------------------------------------------------------------------------------------------

/// An interrupt IN endpoint polled by the frame engine at its interval; a stream of its packets.
pub struct PioInterruptPipe {
        slot: usize,
}

impl Stream for PioInterruptPipe {
        type Item = InterruptPacket;

        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
                let idx = self.slot;
                let packet = with(|e| {
                        if e.slots[idx].ring_tail == e.slots[idx].ring_head {
                                // nothing waiting: ask the instrument now, if it is time
                                poll_now(e, idx);
                        }
                        let s = &mut e.slots[idx];
                        if s.ring_tail == s.ring_head {
                                return None;
                        }
                        let tail = usize::from(s.ring_tail);
                        let mut out = InterruptPacket::new();
                        out.address = s.ring[tail].address;
                        out.endpoint = s.ring[tail].endpoint;
                        out.size = s.ring[tail].size;
                        out.data[..usize::from(out.size)].copy_from_slice(&s.ring[tail].data[..usize::from(out.size)]);
                        s.ring_tail = ((tail + 1) % PIPE_RING) as u8;
                        Some(out)
                });
                match packet {
                        Some(p) => Poll::Ready(Some(p)),
                        None => Poll::Pending,
                }
        }
}

impl Drop for PioInterruptPipe {
        fn drop(&mut self) {
                let idx = self.slot;
                with(|e| {
                        e.slots[idx].has_transfer = false;
                        e.slots[idx].allocated = false;
                });
        }
}

/// The root port's attach and detach, as the stack wants them: one item per change.
pub struct PioDeviceDetect;

impl Stream for PioDeviceDetect {
        type Item = DeviceStatus;

        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
                let change = with(|e| {
                        if !e.root.detect_pending {
                                return None;
                        }
                        e.root.detect_pending = false;
                        Some(if e.root.connected { DeviceStatus::Present(if e.root.low_speed { UsbSpeed::Low1_5 } else { UsbSpeed::Full12 }) } else { DeviceStatus::Absent })
                });
                match change {
                        Some(c) => Poll::Ready(Some(c)),
                        None => Poll::Pending,
                }
        }
}

/// The host controller: PIO0, a DMA channel, two pins and a hardware alarm, on the core that
/// constructs it.
pub struct PioHostController {
        _private: (),
}

impl PioHostController {
        /// Bring the bus up and start the frame tick. Once, on the core that will poll the host
        /// stack: the alarm's interrupt is enabled on this core, and the engine's one rule
        /// (handler and futures on the same core) follows from that.
        ///
        /// # Safety
        ///
        /// Construct once; PIO0, `dma_ch` and the pins `pin_dp` and `pin_dp + 1` belong to it.
        pub unsafe fn new(pin_dp: usize, dma_ch: usize, sys_hz: u32) -> Self {
                // SAFETY: the caller's promise, passed on
                let bus = unsafe { PioUsbBus::new(pin_dp, dma_ch, sys_hz) };
                let timer = unsafe { &*pac::TIMER0::ptr() };
                with(|e| {
                        e.bus = Some(bus);
                        e.alarm_target = micros().wrapping_add(FRAME_US);
                        timer.alarm2().write(|w| unsafe { w.bits(e.alarm_target.wrapping_sub(SOF_LEAD_US)) });
                });
                timer.inte().modify(|_, w| w.alarm_2().set_bit());
                // SAFETY: our handler on the SDK's vector table, our alarm's line
                unsafe {
                        irq_set_exclusive_handler(pac::Interrupt::TIMER0_IRQ_2 as u32, frame_irq);
                        irq_set_enabled(pac::Interrupt::TIMER0_IRQ_2 as u32, true);
                }
                let _ = ALARM;
                Self { _private: () }
        }

        /// What the frame handler has counted.
        pub fn stats() -> Stats {
                with(|e| {
                        let mut s = e.stats;
                        if let Some(bus) = e.bus.as_ref() {
                                s.sends_cut_off = bus.sends_cut_off.get();
                                s.receives_cut_off = bus.receives_cut_off.get();
                        }
                        s
                })
        }

        /// Mark transactions on a pin, for an oscilloscope to trigger on: high for the length of
        /// every transaction to the device at `address` (or to every device, for `None`), or --
        /// with `misses` -- raised when one goes unanswered and held until the next or the next
        /// frame, so a
        /// capture with its trigger point late on the screen shows what the device did instead
        /// of answering. `None` for `pin` stops it, leaving the pin where it was.
        ///
        /// The pin must already be a SIO output, driven low, and in the first bank (below 32);
        /// the engine only sets and clears it, which costs a store at each end of a transaction.
        pub fn set_trigger(pin: Option<usize>, address: Option<u8>, misses: bool) {
                let word = match pin {
                        Some(p) => {
                                assert!(p < 32, "the trigger pin is in the first bank");
                                let a = address.unwrap_or(TRIGGER_ANY);
                                TRIGGER_ON | if misses { TRIGGER_MISSES } else { 0 } | (u32::from(a) << 8) | p as u32
                        }
                        None => 0,
                };
                TRIGGER.store(word, Ordering::Relaxed);
        }

        /// The frame number, as the bus carries it.
        pub fn frame_number() -> u32 {
                with(|e| e.root.frame)
        }

        /// What is attached: `None` for nothing, or whether it is low speed.
        pub fn attached() -> Option<bool> {
                with(|e| if e.root.connected { Some(e.root.low_speed) } else { None })
        }

        fn refused(extras: TransferExtras) -> Result<(), UsbError> {
                if extras == TransferExtras::WithPreamble || with(|e| e.root.low_speed) {
                        //   a low-speed device, directly or behind a hub: this host does not speak
                        // it, and says so once per attempt rather than pretending to try
                        light_core::warn!("usb: a low-speed device is attached; this host is full speed only");
                        return Err(UsbError::ProtocolError);
                }
                Ok(())
        }
}

impl HostController for PioHostController {
        type InterruptPipe = PioInterruptPipe;
        type DeviceDetect = PioDeviceDetect;

        fn device_detect(&self) -> Self::DeviceDetect {
                PioDeviceDetect
        }

        fn reset_root_port(&self, rst: bool) {
                if rst {
                        with(|e| {
                                e.root.suspended = true;
                                if let Some(bus) = e.bus.as_ref() {
                                        bus.force_se0(true);
                                }
                        });
                } else {
                        with(|e| {
                                if let Some(bus) = e.bus.as_ref() {
                                        bus.force_se0(false);
                                }
                        });
                        // the lines settle back to the device's idle before the frames resume
                        spin_us(100);
                        with(|e| e.root.suspended = false);
                }
        }

        async fn control_transfer(&self, address: u8, transfer_extras: TransferExtras, packet_size: u8, setup: SetupPacket, data_phase: DataPhase<'_>) -> Result<usize, UsbError> {
                Self::refused(transfer_extras)?;
                let max = u16::from(packet_size).clamp(8, MAX_PACKET as u16);
                let mut setup_bytes = [setup.bmRequestType, setup.bRequest, (setup.wValue & 0xFF) as u8, (setup.wValue >> 8) as u8, (setup.wIndex & 0xFF) as u8, (setup.wIndex >> 8) as u8, (setup.wLength & 0xFF) as u8, (setup.wLength >> 8) as u8];
                Transfer::new(Request { token: Token::Setup, address, endpoint: 0, max_packet: 8, data_id: 0, buf: setup_bytes.as_mut_ptr(), len: 8, zlp: false }).await?;
                //   the data stage is as long as the SETUP says, and no longer than the buffer. NOT
                // the buffer's length: the stack reuses one buffer for requests of different
                // sizes, and asking for more than wLength is an IN the device has nothing for --
                // it stalls it, and the request fails after its data arrived
                let requested = usize::from(setup.wLength);
                // the data stage and the status stage both begin at DATA1
                let (moved, status_in) = match data_phase {
                        DataPhase::In(buf) => {
                                let len = buf.len().min(requested) as u16;
                                let (n, _) = Transfer::new(Request { token: Token::In, address, endpoint: 0, max_packet: max, data_id: 1, buf: buf.as_mut_ptr(), len, zlp: false }).await?;
                                (n, false)
                        }
                        DataPhase::Out(buf) => {
                                let len = buf.len().min(requested) as u16;
                                let (n, _) = Transfer::new(Request { token: Token::Out, address, endpoint: 0, max_packet: max, data_id: 1, buf: buf.as_ptr() as *mut u8, len, zlp: false }).await?;
                                (n, true)
                        }
                        DataPhase::None => (0, true),
                };
                let token = if status_in { Token::In } else { Token::Out };
                Transfer::new(Request { token, address, endpoint: 0, max_packet: max, data_id: 1, buf: core::ptr::null_mut(), len: 0, zlp: false }).await?;
                Ok(moved)
        }

        async fn bulk_in_transfer(&self, address: u8, endpoint: u8, packet_size: u16, data: &mut [u8], _transfer_type: TransferType, data_toggle: &Cell<bool>) -> Result<usize, UsbError> {
                Self::refused(TransferExtras::Normal)?;
                let len = data.len().min(u16::MAX as usize) as u16;
                let (n, toggle) = Transfer::new(Request { token: Token::In, address, endpoint: endpoint & 0xF, max_packet: packet_size.clamp(8, MAX_PACKET as u16), data_id: u8::from(data_toggle.get()), buf: data.as_mut_ptr(), len, zlp: false }).await?;
                data_toggle.set(toggle == 1);
                Ok(n)
        }

        async fn bulk_out_transfer(&self, address: u8, endpoint: u8, packet_size: u16, data: &[u8], transfer_type: TransferType, data_toggle: &Cell<bool>) -> Result<usize, UsbError> {
                Self::refused(TransferExtras::Normal)?;
                let len = data.len().min(u16::MAX as usize) as u16;
                let (n, toggle) = Transfer::new(Request { token: Token::Out, address, endpoint: endpoint & 0xF, max_packet: packet_size.clamp(8, MAX_PACKET as u16), data_id: u8::from(data_toggle.get()), buf: data.as_ptr() as *mut u8, len, zlp: transfer_type == TransferType::VariableSize }).await?;
                data_toggle.set(toggle == 1);
                Ok(n)
        }

        async fn alloc_interrupt_pipe(&self, address: u8, transfer_extras: TransferExtras, endpoint: u8, max_packet_size: u16, interval_ms: u8) -> Self::InterruptPipe {
                loop {
                        if let Ok(pipe) = self.try_alloc_interrupt_pipe(address, transfer_extras, endpoint, max_packet_size, interval_ms) {
                                return pipe;
                        }
                        // a slot frees when a transfer ends; polled again next pass
                        yield_now().await;
                }
        }

        fn try_alloc_interrupt_pipe(&self, address: u8, transfer_extras: TransferExtras, endpoint: u8, max_packet_size: u16, interval_ms: u8) -> Result<Self::InterruptPipe, UsbError> {
                Self::refused(transfer_extras)?;
                let max = max_packet_size.clamp(8, MAX_PACKET as u16);
                let idx = with(|e| {
                        let idx = e.slots.iter().position(|s| !s.allocated)?;
                        e.slots[idx] = Slot { allocated: true, has_transfer: true, token: Token::In, address, endpoint: endpoint & 0xF, max_packet: max, data_id: 0, total: max, periodic: true, interval: interval_ms.max(1), ..EMPTY_SLOT };
                        Some(idx)
                });
                match idx {
                        Some(slot) => Ok(PioInterruptPipe { slot }),
                        None => Err(UsbError::AllPipesInUse),
                }
        }
}
