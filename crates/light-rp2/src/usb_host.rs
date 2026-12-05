//! The USB-MIDI host role: the ecosystem's host stack (`cotton-usb-host`) behind
//! [`light_midi::Host`], driven from the runtime loop one poll per pass -- no executor. The
//! stack is written for an async executor woken from an interrupt, but every one of its futures
//! re-reads its controller when polled, so polling them each pass with a waker that does nothing
//! is a complete driver of it.
//!
//! THE CONTROLLER UNDERNEATH IS CHOSEN BY FEATURE, and nothing above it changes:
//!
//! - `usb-host`: the chip's native controller, through the stack's own driver for it. Its
//!   interrupt is masked straight back after construction; the interrupt work is done here, one
//!   call per pass.
//! - `usb-host-pio`: a full-speed host built out of PIO ([`crate::usb_host_pio`]), for a board
//!   whose native port is committed to the device role. Its frame engine runs from a timer
//!   interrupt because the wire's timing leaves no choice; the stack still sees a controller it
//!   polls.
//!
//! What this owns either way: the stack's statics and the one task future that runs the bus (in
//! `.bss`, type-erased), the four MIDI device slots, and the packet mailboxes between the async
//! side and the synchronous [`light_midi::Transport`] the application drives. A MIDI IN endpoint
//! is read as a polled pipe rather than a bulk transfer: on the native controller a bulk read
//! holds the one general-purpose pipe until data arrives, which would stall every other transfer
//! on the bus behind a silent instrument; the polled pipes are per endpoint, and the controller
//! services them without the application. The PIO engine polls its pipes the same way, from
//! its frame tick.

use core::future::{poll_fn, Future};
use core::mem::MaybeUninit;
use core::pin::Pin;
use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

#[cfg(all(feature = "usb-host", feature = "rp2040"))]
use cotton_usb_host::host::rp2040::{Rp2040HostController as Controller, UsbShared, UsbStatics};
#[cfg(all(feature = "usb-host", feature = "rp2350"))]
use cotton_usb_host::host::rp2350::{Rp2350HostController as Controller, UsbShared, UsbStatics};
#[cfg(feature = "usb-host-pio")]
use crate::usb_host_pio::PioHostController as Controller;
use cotton_usb_host::host_controller::{InterruptPacket, TransferType, UsbError};
use cotton_usb_host::usb_bus::{BulkOut, DeviceEvent, HubState, UsbBus};
use cotton_usb_host::wire::{DescriptorVisitor, EndpointDescriptor, InterfaceDescriptor};
use futures::Stream;
use light_core::{Mailbox, StaticCell};
use light_midi::{BusInfo, Host, MidiEvent, Mount, Packet, Transport};

#[cfg(feature = "usb-host")]
use crate::pac;

// --- the stack's silence ------------------------------------------------------------------------

//   the stack logs through defmt, which needs a global logger to exist; this one discards
// everything, and the framework's own log carries what matters
#[defmt::global_logger]
struct Silent;

unsafe impl defmt::Logger for Silent {
        fn acquire() {}
        unsafe fn flush() {}
        unsafe fn release() {}
        unsafe fn write(_bytes: &[u8]) {}
}

// the timestamp symbol defmt's linker script would otherwise supply; nothing reads it
defmt::timestamp!("{=u32}", 0);

// --- the statics ----------------------------------------------------------------------------------

type Bus = UsbBus<Controller>;

#[cfg(feature = "usb-host")]
static SHARED: UsbShared = UsbShared::new();
// (not Sync: it holds the pipe pools' cells, so it is placed once rather than declared)
#[cfg(feature = "usb-host")]
static STATICS: StaticCell<UsbStatics> = StaticCell::new();
static BUS: StaticCell<Bus> = StaticCell::new();
static HUB: StaticCell<HubState<Controller>> = StaticCell::new();

/// MIDI device slots, indexed the way the application's forwarder indexes them.
pub const SLOTS: usize = 4;

/// Mount events from the bus task to the application. Eight deep: a hub coming up mounts its
/// instruments in one burst.
static EVENTS: Mailbox<MidiEvent, 8> = Mailbox::new();
/// How many event packets each slot's incoming queue holds.
const RX_DEPTH: usize = 64;
/// The most event packets one IN packet carries: 64 bytes of four-byte events.
const PACKET_EVENTS: usize = 16;
const RX_MAILBOX: Mailbox<Packet, RX_DEPTH> = Mailbox::new();
const TX_MAILBOX: Mailbox<Packet, 64> = Mailbox::new();
/// Packets in from each slot's instrument, and packets the application wrote for it.
static RX: [Mailbox<Packet, RX_DEPTH>; SLOTS] = [RX_MAILBOX; SLOTS];
static TX: [Mailbox<Packet, 64>; SLOTS] = [TX_MAILBOX; SLOTS];

// --- the task: one type-erased future in .bss -----------------------------------------------------

/// Where the bus task's future lives: it is an opaque type, so it cannot be named for a static,
/// but it can be written into aligned storage and driven through `dyn Future`.
const TASK_BYTES: usize = 12 * 1024;
#[repr(C, align(16))]
struct TaskStorage([MaybeUninit<u8>; TASK_BYTES]);
static TASK: StaticCell<TaskStorage> = StaticCell::new();

fn place_task<F: Future<Output = core::convert::Infallible> + 'static>(f: F) -> Pin<&'static mut dyn Future<Output = core::convert::Infallible>> {
        assert!(core::mem::size_of::<F>() <= TASK_BYTES && core::mem::align_of::<F>() <= 16, "the USB host task does not fit its storage");
        let storage = TASK.init(TaskStorage([MaybeUninit::uninit(); TASK_BYTES]));
        let p = storage.0.as_mut_ptr() as *mut F;
        // SAFETY: sized and aligned for F, written once, and never moved again: the storage is
        // static and the only reference to it is the pinned one returned
        unsafe {
                p.write(f);
                Pin::new_unchecked(&mut *p)
        }
}

/// A waker that does nothing: the futures are polled every pass regardless.
fn noop_waker() -> Waker {
        const VTABLE: RawWakerVTable = RawWakerVTable::new(|_| RawWaker::new(core::ptr::null(), &VTABLE), |_| {}, |_| {}, |_| {});
        // SAFETY: the vtable's functions do nothing with the data pointer
        unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) }
}

/// End this pass: pending once, ready the next time.
async fn yield_now() {
        let mut yielded = false;
        poll_fn(|_cx| {
                if yielded {
                        Poll::Ready(())
                } else {
                        yielded = true;
                        Poll::Pending
                }
        })
        .await
}

/// The delay the stack asks for around port resets: polled against the port's clock.
fn delay_ms(ms: usize) -> impl Future<Output = ()> {
        let until = crate::now_us() + (ms as u64) * 1000;
        poll_fn(move |_cx| if crate::now_us() >= until { Poll::Ready(()) } else { Poll::Pending })
}

/// The stack's errors have no `Debug` outside std; named here for the log.
fn err_name(e: UsbError) -> &'static str {
        match e {
                UsbError::Stall => "stall",
                UsbError::Timeout => "timeout",
                UsbError::Overflow => "overflow",
                UsbError::BitStuffError => "bit-stuff error",
                UsbError::CrcError => "crc error",
                UsbError::DataSeqError => "data sequence error",
                UsbError::BufferTooSmall => "buffer too small",
                UsbError::AllPipesInUse => "all pipes in use",
                UsbError::ProtocolError => "protocol error",
                UsbError::TooManyDevices => "too many devices",
                UsbError::NoSuchEndpoint => "no such endpoint",
                _ => "error",
        }
}

// --- the MIDI class ---------------------------------------------------------------------------------

/// What a MIDI streaming interface's descriptors say: which configuration, which interface, its
/// bulk endpoints, and how many cables each carries (the class-specific endpoint descriptor's
/// jack count).
#[derive(Default)]
struct MidiConfig {
        config_value: u8,
        interface: Option<u8>,
        in_midi_streaming: bool,
        ep_in: Option<u8>,
        ep_out: Option<u8>,
        /// The IN endpoint's wMaxPacketSize: the pipe is opened at exactly that, not a guess.
        in_max_packet: u16,
        /// The OUT endpoint's wMaxPacketSize: the most one write to it may carry.
        out_max_packet: u16,
        rx_cables: u8,
        tx_cables: u8,
        last_ep_in: bool,
        /// Every endpoint the walk passed, MIDI or not: a truncated descriptor set shows here.
        endpoints_seen: u8,
}

const CLASS_AUDIO: u8 = 1;
const SUBCLASS_MIDI_STREAMING: u8 = 3;
const CS_ENDPOINT: u8 = 0x25;
const MS_GENERAL: u8 = 0x01;

impl DescriptorVisitor for MidiConfig {
        fn on_configuration(&mut self, c: &cotton_usb_host::wire::ConfigurationDescriptor) {
                self.config_value = c.bConfigurationValue;
        }
        fn on_interface(&mut self, i: &InterfaceDescriptor) {
                self.in_midi_streaming = self.interface.is_none() && i.bInterfaceClass == CLASS_AUDIO && i.bInterfaceSubClass == SUBCLASS_MIDI_STREAMING && i.bAlternateSetting == 0;
                if self.in_midi_streaming {
                        self.interface = Some(i.bInterfaceNumber);
                }
        }
        fn on_endpoint(&mut self, e: &EndpointDescriptor) {
                self.endpoints_seen += 1;
                if !self.in_midi_streaming || e.bmAttributes & 0x03 != 0x02 {
                        return;
                }
                self.last_ep_in = e.bEndpointAddress & 0x80 != 0;
                if self.last_ep_in {
                        if self.ep_in.is_none() {
                                self.in_max_packet = u16::from_le_bytes(e.wMaxPacketSize);
                        }
                        self.ep_in.get_or_insert(e.bEndpointAddress & 0x0F);
                } else {
                        if self.ep_out.is_none() {
                                self.out_max_packet = u16::from_le_bytes(e.wMaxPacketSize);
                        }
                        self.ep_out.get_or_insert(e.bEndpointAddress & 0x0F);
                }
        }
        fn on_other(&mut self, d: &[u8]) {
                // the class-specific endpoint descriptor follows the endpoint it describes
                if self.in_midi_streaming && d.len() >= 4 && d[1] == CS_ENDPOINT && d[2] == MS_GENERAL {
                        if self.last_ep_in {
                                self.rx_cables = d[3].max(self.rx_cables);
                        } else {
                                self.tx_cables = d[3].max(self.tx_cables);
                        }
                }
        }
}

/// Four empty pipe slots of the type `open` returns: the way to name an opaque stream type.
fn no_pipes<S>(_open: &impl Fn(&cotton_usb_host::usb_bus::UsbDevice, u8, u16) -> S) -> [Option<S>; SLOTS] {
        [None, None, None, None]
}

/// Four empty writer slots of the type `start` returns, as `no_pipes` does for the pipes.
fn no_writers<W>(_start: &impl Fn(usize, BulkOut, usize) -> W) -> [Option<W>; SLOTS] {
        [None, None, None, None]
}

/// One instrument's writes, for as long as it is mounted: what the application queued for slot
/// `idx`, up to `batch` bytes of events a write.
///
///   EACH INSTRUMENT IS WRITTEN TO ON ITS OWN. The bus task once wrote to the slots one after
/// another and waited out each write before the next: a write that had to wait -- refused for a
/// while by a busy instrument, or left to the next frame -- held up every other instrument's
/// writes, and the reading of every instrument's input, until it went. Under a steady stream that
/// waiting was where the board's limit was, and the application's queue for an instrument filled
/// while the task stood behind another's. Now each mounted instrument has a future of its own,
/// polled every pass beside the input pipes, and a write that waits holds up nothing but the
/// next write to the same instrument -- which must wait for it anyway, in order.
async fn write_slot(bus: &'static Bus, idx: usize, out: BulkOut, batch: usize) -> core::convert::Infallible {
        let mut buf = [0u8; 64];
        let batch = batch.min(buf.len());
        loop {
                let mut n = 0;
                while n + 4 <= batch {
                        match TX[idx].pop() {
                                Some(p) => {
                                        buf[n..n + 4].copy_from_slice(&p);
                                        n += 4;
                                }
                                None => break,
                        }
                }
                if n > 0 {
                        if let Err(e) = bus.bulk_out_transfer(&out, &buf[..n], TransferType::FixedSize).await {
                                light_core::warn!("usb: slot {} write failed: {}", idx, err_name(e));
                        }
                }
                //   one write a pass, so that the first instrument polled cannot take the frame's
                // room between frames from the others
                yield_now().await;
        }
}

/// Poll every mounted instrument's writer once. They never finish; each returns at its next
/// wait.
fn poll_writers<W: Future<Output = core::convert::Infallible>>(writers: &mut [Option<W>; SLOTS], cx: &mut Context<'_>) {
        for w in writers.iter_mut().flatten() {
                // SAFETY: the array is a local of the pinned bus task and is never moved; a writer
                // leaves it only by being dropped in place
                let _ = unsafe { Pin::new_unchecked(w) }.poll(cx);
        }
}

/// Await `f` with the writers still polled beside it: the bus task's own waits -- reading and
/// setting a configuration -- must not stop writes already in flight, which on the native
/// controller hold the one pipe those requests need.
async fn alongside<F: Future, W: Future<Output = core::convert::Infallible>>(f: F, writers: &mut [Option<W>; SLOTS]) -> F::Output {
        let mut f = core::pin::pin!(f);
        poll_fn(|cx| {
                poll_writers(writers, cx);
                f.as_mut().poll(cx)
        })
        .await
}

/// A mounted instrument.
struct Slot {
        daddr: u8,
}

/// What one pass of the bus task found to do.
enum Step {
        Event(DeviceEvent),
        Packet(usize, InterruptPacket),
        Idle,
}

/// The bus, forever: enumerate what arrives (the stack handles the hubs), mount the MIDI
/// interfaces into slots, read their IN pipes, and write what the application queued.
async fn host_main(bus: &'static Bus, hub: &'static HubState<Controller>) -> core::convert::Infallible {
        let mut events = core::pin::pin!(bus.device_events(hub, delay_ms));
        let mut slots: [Option<Slot>; SLOTS] = [const { None }; SLOTS];
        //   the IN pipes are streams of one opaque type; an array of them is fine as long as
        // the array never moves, which it does not: it lives in this pinned future. The writers
        // are futures of one opaque type, kept the same way
        let open_pipe = move |device: &cotton_usb_host::usb_bus::UsbDevice, ep: u8, max_packet: u16| bus.interrupt_endpoint_in(device, ep, max_packet.clamp(8, 64), 1);
        let mut pipes = no_pipes(&open_pipe);
        let start_writer = move |idx: usize, out: BulkOut, batch: usize| write_slot(bus, idx, out, batch);
        let mut writers = no_writers(&start_writer);

        loop {
                let step = poll_fn(|cx| {
                        poll_writers(&mut writers, cx);
                        if let Poll::Ready(Some(ev)) = events.as_mut().poll_next(cx) {
                                return Poll::Ready(Step::Event(ev));
                        }
                        for (i, pipe) in pipes.iter_mut().enumerate() {
                                //   NOT TAKEN WITHOUT ROOM FOR IT. Read while the application has
                                // not yet collected what came before, a packet overran the slot's
                                // queue and its events were lost; left in the pipe, it fills the
                                // pipe's ring, a full ring is not polled, and the instrument keeps
                                // its messages until there is room for them
                                if RX[i].len() + PACKET_EVENTS > RX_DEPTH {
                                        continue;
                                }
                                if let Some(p) = pipe.as_mut() {
                                        // SAFETY: the array is a local of a pinned future and is never moved
                                        let p = unsafe { Pin::new_unchecked(p) };
                                        if let Poll::Ready(Some(pkt)) = p.poll_next(cx) {
                                                return Poll::Ready(Step::Packet(i, pkt));
                                        }
                                }
                        }
                        Poll::Ready(Step::Idle)
                })
                .await;

                match step {
                        Step::Event(DeviceEvent::Connect(device, info)) => {
                                let daddr = device.address();
                                let mut cfg = MidiConfig::default();
                                if let Err(e) = alongside(bus.get_configuration(&device, &mut cfg), &mut writers).await {
                                        light_core::warn!("usb: device {} ({:04x}:{:04x}): configuration unreadable: {}", daddr, info.vid, info.pid, err_name(e));
                                        continue;
                                }
                                let (Some(ep_in), Some(ep_out)) = (cfg.ep_in, cfg.ep_out) else {
                                        light_core::info!("usb: device {} ({:04x}:{:04x}) class {} is not a MIDI device; ignored", daddr, info.vid, info.pid, info.class);
                                        continue;
                                };
                                let Some(idx) = slots.iter().position(|s| s.is_none()) else {
                                        light_core::warn!("usb: device {} ({:04x}:{:04x}): no free MIDI slot", daddr, info.vid, info.pid);
                                        continue;
                                };
                                let mut configured = match alongside(bus.configure(device, cfg.config_value), &mut writers).await {
                                        Ok(d) => d,
                                        Err(e) => {
                                                light_core::warn!("usb: device {}: configure failed: {}", daddr, err_name(e));
                                                continue;
                                        }
                                };
                                pipes[idx] = Some(open_pipe(&configured, ep_in, cfg.in_max_packet));
                                //   NO MORE THAN THE ENDPOINT TAKES IN ONE PACKET. Events written while
                                // a write is in flight go out together in the next one, and the stack
                                // sends a write as packets of 64 bytes whatever the endpoint declared.
                                // An instrument with a 4-byte endpoint kept the first event of such a
                                // packet and lost the rest -- the note-offs of a released chord, which
                                // arrive a millisecond apart, and so notes that never stopped
                                let out_batch = (usize::from(cfg.out_max_packet).clamp(4, 64)) & !3;
                                if let Ok(out) = configured.open_out_endpoint(ep_out) {
                                        writers[idx] = Some(start_writer(idx, out, out_batch));
                                }
                                slots[idx] = Some(Slot { daddr });
                                //   two lines, each inside the log's message capacity
                                light_core::info!("usb: device {} ({:04x}:{:04x}): configuration {}, MIDI interface {}, {} endpoints seen", daddr, info.vid, info.pid, cfg.config_value, cfg.interface.unwrap_or(0), cfg.endpoints_seen);
                                light_core::info!("usb: device {}: in ep {} ({} cables, {} bytes), out ep {} ({} cables, {} bytes)", daddr, ep_in, cfg.rx_cables, cfg.in_max_packet, ep_out, cfg.tx_cables, cfg.out_max_packet);
                                let mount = Mount { daddr, rx_cables: cfg.rx_cables.max(1), tx_cables: cfg.tx_cables.max(1) };
                                // where it sits: the hub in front of it and that hub's port, for the display
                                let position = hub.topology().parent_of(daddr).map(|(hub_addr, hub_port)| BusInfo { hub_addr, hub_port });
                                let _ = EVENTS.push(MidiEvent::Mounted { idx: idx as u8, mount, bus: position });
                        }
                        Step::Event(DeviceEvent::HubConnect(h)) => {
                                light_core::info!("usb: hub at address {}", h.address());
                        }
                        Step::Event(DeviceEvent::Disconnect(gone)) => {
                                for (i, slot) in slots.iter_mut().enumerate() {
                                        if slot.as_ref().is_some_and(|s| gone.contains(s.daddr)) {
                                                pipes[i] = None;
                                                // a write in flight is cancelled with it
                                                writers[i] = None;
                                                *slot = None;
                                                let _ = EVENTS.push(MidiEvent::Unmounted { idx: i as u8 });
                                        }
                                }
                        }
                        Step::Event(DeviceEvent::EnumerationError(hub_addr, port, e)) => {
                                light_core::warn!("usb: enumeration failed behind hub {} port {}: {}", hub_addr, port, err_name(e));
                        }
                        Step::Event(DeviceEvent::None) => {}
                        Step::Packet(i, pkt) => {
                                for chunk in pkt.data[..usize::from(pkt.size)].chunks_exact(4) {
                                        // a padding packet (all zero) carries nothing
                                        if chunk[0] & 0x0F != 0 {
                                                let _ = RX[i].push([chunk[0], chunk[1], chunk[2], chunk[3]]);
                                        }
                                }
                        }
                        Step::Idle => {
                                // nothing arrived: the writers have had their turn, let the pass end
                                yield_now().await;
                        }
                }
        }
}

// --- the Host -----------------------------------------------------------------------------------------

/// The host stack, owned by whichever module drives it.
pub struct UsbMidiHost {
        task: Pin<&'static mut dyn Future<Output = core::convert::Infallible>>,
}

impl UsbMidiHost {
        /// Bring the host stack up on the PIO host: `pin_dp` and the pin above it are the pair,
        /// `dma_ch` feeds its transmitter, and `sys_hz` must be a multiple of 12 MHz. Once, on
        /// the core that polls it -- the frame tick's interrupt lands on this core.
        ///
        /// # Safety
        ///
        /// PIO0, the channel and the two pins belong to the host from here on.
        #[cfg(feature = "usb-host-pio")]
        pub unsafe fn init_pio(pin_dp: usize, dma_ch: usize, sys_hz: u32) -> Self {
                // SAFETY: the caller's promise, passed on
                let hc = unsafe { Controller::new(pin_dp, dma_ch, sys_hz) };
                let bus: &'static Bus = BUS.init(UsbBus::new(hc));
                let hub: &'static HubState<_> = HUB.init(HubState::default());
                Self { task: place_task(host_main(bus, hub)) }
        }

        /// Bring the host stack up on this core. Once.
        #[cfg(feature = "usb-host")]
        pub fn init() -> Self {
                // SAFETY: the one construction of the controller; the shell touched none of it
                let mut p = unsafe { pac::Peripherals::steal() };
                #[cfg(feature = "rp2040")]
                let (regs, dpram) = (p.USBCTRL_REGS, p.USBCTRL_DPRAM);
                #[cfg(feature = "rp2350")]
                let (regs, dpram) = (p.USB, p.USB_DPRAM);
                let statics: &'static UsbStatics = STATICS.init(UsbStatics::new());
                //   the stack pulses the controller's reset with a read-modify-write of the reset
                // register; under the cross-core lock, as every reset in this crate is, or core 1's
                // console UART -- constructed at the same moment -- can be put back into reset
                let hc = critical_section::with(|_| {
                        let hc = Controller::new(&mut p.RESETS, regs, dpram, &SHARED, statics);
                        //   polled, never interrupt-driven: the constructor unmasked the IRQ for
                        // an executor this firmware does not have, and the shell has no handler
                        // for it -- masked again before interrupts come back on, since a device
                        // already attached has it pending at once
                        cortex_m::peripheral::NVIC::mask(pac::Interrupt::USBCTRL_IRQ);
                        hc
                });
                let bus: &'static Bus = BUS.init(UsbBus::new(hc));
                let hub: &'static HubState<_> = HUB.init(HubState::default());
                Self { task: place_task(host_main(bus, hub)) }
        }
}

impl Host for UsbMidiHost {
        /// One pass of the bus task.
        fn task(&mut self) {
                let waker = noop_waker();
                let mut cx = Context::from_waker(&waker);
                // the interrupt work, done here instead: buffer-status bookkeeping and wakes
                #[cfg(feature = "usb-host")]
                SHARED.on_irq();
                let _ = self.task.as_mut().poll(&mut cx);
        }

        fn next_event(&mut self) -> Option<MidiEvent> {
                EVENTS.pop()
        }

        fn dropped_events(&self) -> u32 {
                EVENTS.dropped()
        }

}

impl Transport for UsbMidiHost {
        fn read(&mut self, idx: u8) -> Option<Packet> {
                RX.get(usize::from(idx))?.pop()
        }
        fn write(&mut self, idx: u8, packet: &Packet) {
                if let Some(tx) = TX.get(usize::from(idx)) {
                        let _ = tx.push(*packet);
                }
        }
        fn flush(&mut self, _idx: u8) {}

        fn dropped_packets(&self) -> (u32, u32) {
                let sum = |m: &[Mailbox<Packet, 64>; SLOTS]| m.iter().map(|q| q.dropped()).sum();
                (sum(&RX), sum(&TX))
        }
}
