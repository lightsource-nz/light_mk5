# 07 — Ports and the C Shell

This document describes the **ports** — the target-only crates that implement `light_core::hal`'s
traits for a specific chip — and the **C shells** that own the boot path and hand control to Rust.
A port is the extension point by which any consumer adds support for their own chip: implement the
`hal` traits their boards need and supply one `critical-section`. The ports and shells described here
are the reference ones that ship: the ports are `light-rp2`,
`light-stm32h7` and `light-stm32f4`; the shells are `light_shell` (the pico-sdk shell for the RP2
boards) and `light_shell_cmsis` (the bare-CMSIS shell for the STM32 boards).

---

```mermaid
graph TB
    app["Per-board instantiation crate<br/>(one board's firmware: pins · blobs · module wiring)"]
    libs["Portable framework crates<br/>light-draw · light-display · light-ui · light-input<br/>light-audio · light-fs · … (no_std, host-testable)"]
    core["light-core<br/>defines the hal traits"]
    port["PORT — chosen by the firmware<br/>light-rp2 / light-stm32h7 / light-stm32f4<br/>implements hal for one chip"]
    shell["C shell — pico-sdk or bare-CMSIS<br/>boot · clocks · linker · multicore"]

    app -->|depends on| libs
    app -->|selects + depends on| port
    libs -->|depend on| core
    port -. implements .-> core
    shell ==>|light_app_main · light_app_core1_main| app
    app -.->|light_shell_reset_to_bootsel / bootsel| shell
```

*The portable stack depends only downward and never names a port; a port implements `light-core`'s
`hal` traits for one chip; the C shell boots the platform and hands control to the firmware's
instantiation crate, which is the one place that chooses the port and knows the board. Every arrow
except the two dashed callbacks is a compile-time dependency.*

## What a port is

A **port** is the crate that implements the `light_core::hal` traits for one chip family, in terms
of that chip's registers. It is the single place in the tree where portable code meets silicon:
every portable crate reaches the world only through `hal`'s traits, and a port is what makes those
traits real on a given part. It is also the framework's extension point for hardware: a consumer
supports a new chip by writing a port — implementing the `hal` traits their boards need and supplying
one `critical-section` — and nothing above `light-core` changes. The three ports below are the
reference ports that ship; a consumer's own port stands beside them on the same footing.

Three rules define the boundary:

1. **A port is chosen by the firmware, never by a library.** The portable stack depends only on
   `light-core`; nothing in it names a port. A per-board instantiation crate (see
   [09-application-model.md](09-application-model.md)) picks the port, constructs the peripherals
   behind their taken-once unsafe constructors, and hands them to the portable code as an owned set.

2. **A port stops at the chip.** It knows blocks — SPI, I2C, PIO, the timer — not boards. What is
   soldered to a pin (a panel, keys, an expansion board) is board wiring and belongs to the
   application. A port's constructors take pin numbers and clock rates as arguments; they assume no
   pinout.

3. **A port is not host-tested.** Its code reads real registers, so it compiles and runs only for
   `target_os = "none"`. The register-touching modules are gated behind that `cfg` (or are simply
   never built for the host), and — because the ports are members of the firmware workspace, not the
   portable one (see [10-build-and-release.md](10-build-and-release.md)) — `cargo test` on the
   portable workspace exercises the portable crates against a mocked board and never reaches a port,
   with no exclude list to maintain.

The `hal` traits a port implements are `Clock`, `Idle`, `OutputPin`, `InputPin`, `I2cBus`,
`SpiBus`, `SpiDisplayBus`, `QspiDisplayBus`, `AudioStream` and `BlockDevice` — the exact set a given
port provides depends on what its boards have needed. Each port also supplies the chip's
`critical-section` implementation, the primitive the portable atomics and locks are built on.

---

## `light-rp2` — the RP2040 and RP2350, one source

### Responsibility

Chip access for the whole RP2 family — the RP2040 (Cortex-M0+) and the RP2350 (Cortex-M33 **or**
Hazard3) — driven through the chip's `pac` register definitions, not through pico-sdk calls.
pico-sdk's peripheral API is almost all `static inline` in headers, which no binding generator can
export; every SDK call from Rust would need a hand-written C shim, whereas the pac reaches
everything the framework needs directly. pico-sdk stays in charge of the *runtime* — `crt0`,
`boot2`, clock configuration, timer start, multicore, and in the host role the USB host stack — in
the C shell that links this crate.

### One crate for both chips

The blocks this crate touches (SIO, pads, IO, SPI, I2C, DMA, PWM, the timer) are the same silicon IP
on both parts, and the two pacs (`rp2040-pac`, `rp235x-pac`) were produced by the same svd2rust
generation over near-identical SVDs, so the accessors are identical. The chip is selected by a cargo
feature — exactly one of `rp2040` or `rp2350`, enforced by `compile_error!` — and shows up in only
three places:

- which pac is re-exported as `pac`;
- the timer block's name (`TIMER` on the RP2040, `TIMER0` on the RP2350, which has two);
- the RP2350's pad-isolation bit, which the RP2040 lacks.

The Cortex-M0+ adds a fourth difference, invisible in the source: it has no atomic read-modify-write
instructions, so the framework's atomics are `portable-atomic`'s, which fall back to this crate's
critical section on that core and compile to native instructions everywhere else. The ISA (Arm vs
Hazard3) is selected by `LIGHT_ARCH` at the build level and needs no port code beyond the
critical-section's two inline-asm paths; the pac and every peripheral wrapper are ISA-agnostic.

Neither pac is pulled in with its `rt` feature: the vector table, reset handler and linker script
belong to pico-sdk's runtime in the C shell. This crate wants only the register definitions.

### Public surface

- `Clocks { sys_hz, peri_hz }` — the clock rates the runtime configured, passed in by the shell that
  knows them rather than assumed here.
- `now_us() -> u64` and `SysClock` (a `Clock`) — microseconds since boot off the 64-bit system
  timer that pico-sdk's runtime has already started.
- `Breathe` (an `Idle`) — what the runtime does between idle passes.
- The peripheral wrappers, each with an `unsafe`, construct-once `new` taking pins and clock rates:
  - `gpio` — `set_function`/`set_pull_up`, `Output` (`OutputPin`), `Input` (`InputPin`), covering
    both pin banks including the RP2350B's upper sixteen behind the SIO `GPIO_HI_*` registers;
  - `i2c` — `I2c0`/`I2c1` (`I2cBus`), one macro-stamped source for the two identical blocks;
  - `spi` — `Spi0Display`/`Spi1Display` (`SpiDisplayBus`), the 4-wire display bus with DMA-backed
    bursts, one macro-stamped source for the two identical blocks (which one a panel is on is board
    wiring);
  - `spi_bus` — `Spi1Bus` (`SpiBus`), SPI1 as a plain full-duplex master (the TF slot's transport);
  - `qspi` — `PioQspiDisplayBus` (`QspiDisplayBus`), a QSPI panel bus on one PIO state machine;
  - `i2s` — I2S audio through PIO with ping-pong DMA, the codec as I2S master;
  - `pwm` — `PwmOutput`, one PWM output (a backlight, a buzzer);
  - `pwm_audio` — PCM out over PWM;
  - `adc` — `Adc`, one-shot analog reads;
  - `rgb` (RP2350 only) — a continuous RGB/DPI scanout engine on four PIO state machines, for
    GDDRAM-less panels;
  - `camera` (RP2350 only) — `PioCamera` (`CameraBus`), a parallel camera port on one PIO2 state
    machine and one DMA channel. Each frame begins with a `pull` of its byte count and a wait for
    the VSYNC rising edge, so every frame re-synchronises. Bytes shift in from the right and autopush
    every four, so memory order is arrival order. The FIFOs stay unjoined, because joining RX takes
    TX's storage and the per-frame count arrives through TX: joined, that write is dropped silently.
    The loop is five instructions per byte, enough for a pixel clock past 25 MHz at a 200 MHz system
    clock. `probe` samples the sync lines and the data lines and reports the DMA channel's state;
    `capture_raw` reads the FIFO from the CPU with no DMA, to tell the two halves apart;
  - `usb` — `UsbBus`, the USB device controller as a `usb_device::bus::UsbBus`, polled (below);
  - `uart` — `Uart`, a UART as a console transport (the debug-probe path, and the host role's only
    console);
  - `usb_host` (feature `usb-host` or `usb-host-pio`) — the USB-MIDI host role: the ecosystem's
    host stack behind `light_midi::Host`, over whichever controller the feature names (below);
  - `usb_pio` and `usb_host_pio` (feature `usb-host-pio`) — a full-speed USB host controller built
    out of one PIO block, a DMA channel and a hardware alarm, for a board whose native port is
    committed to the device role (below).
- `update` (RP2350 only) — `FlashSlot::inactive()`, the application slot that is not running, as a
  `light_core::hal::UpdateTarget`. Writes go through the boot ROM rather than the flash registers,
  for two reasons that are each their own bug otherwise: the ROM checks the write against the
  flash map's permissions, so one that strays outside the slot is refused rather than performed;
  and it addresses storage rather than the running image's window, which matters because the slot
  being written is by definition the one that window does not cover. **The ROM does not park the
  other core, so the port does**: every erase, program, read and the commit run inside the
  platform's multicore lockout with this core's interrupts off. A fetch from flash by the other
  core while a ROM routine holds the flash interface does not fault. It wedges the interface and
  both cores with it, and the board sits with its console enumerated and silent. That went unseen
  while the other core's loop happened to stay in the cache, and showed on the first build where it
  did not (mk5, measured).
- `sha256` (RP2350 only) — `Sha256Hw`, a `light_core::hal::Sha256` over the chip's accelerator.
  The block compresses; the driver does everything around it — gathering bytes into whole words,
  waiting for each write, and appending the standard padding. It is shared with the boot facility,
  so one hash at a time and no boot-ROM routine part-way through one.
- `assets` — `region()`, the storage a product's assets were written to, as a `&'static [u8]` for
  `light-assets` to read a pack out of. Two things portable code cannot do: ask the boot ROM where
  the flash map set that region aside, and make it addressable. The chip reads storage through four
  address-translation windows, and a bootloader handing over to an image narrows the first to the
  slot that image came from and closes the rest — deliberately, so a running image cannot reach past
  its own partition. So this opens one of the closed windows onto the region the map named, and
  nothing else. It answers `NoRegion` where there is no map, which is a board flashed straight to
  the start of storage.
- `shell` — the Rust side of the C shell's ABI, shared by every RP2 board (see the shell below).
- Its own `critical-section` implementation (target builds only).

### Behaviour and invariants

- **`now_us` is lock-free and cross-core safe.** The 64-bit timer is read as two halves and re-read
  until the high half is stable across the low read — the dance pico-sdk's `time_us_64()` does, but
  without the latching `TIMELR`/`TIMEHR` pair, which is per-core state that would race the other
  core's use of it.
- **Every peripheral constructor is `unsafe` and construct-once.** It takes ownership of a hardware
  instance (and, where relevant, a DMA channel or PIO state machine) that nothing else — Rust or the
  C shell — may touch while it lives. DMA channels are taken from the top of the range, where
  pico-sdk's `dma_claim_unused_channel` (counting up from 0) will not reach in a shell that claims
  none — a convention, not a claim the SDK can see.
- **A reset pulse is serialised across the cores.** The reset register is read-modify-written, and
  the two cores construct peripherals at the same moment at boot — core 1 its console UART, core 0
  everything else. Every constructor pulses its block through one helper that holds the cross-core
  critical section; unserialised, one core's write-back carried the other's stale reset bit and
  put the block that core was configuring back into reset under it (a bus fault on its next
  register read, with the fault handler in flash).
- **Outputs settle before they drive.** `gpio::Output::new` drives the pin to its initial level
  before enabling the output, so a chip-select never glitches low on its way up.
- **The RP2350's pads power up isolated.** `set_function` clears the isolation bit on the RP2350,
  without which everything looks configured while the pin does nothing.
- **I2C carries a bus-clear and a per-byte timeout.** Before the peripheral touches the pins, `new`
  clocks nine SCL pulses and issues a manual STOP to free a slave left driving SDA low by a reset
  mid-transaction — a failure that, on a battery-backed board, no later reboot clears. Each transfer
  has a base-plus-per-byte deadline; a held-START (`nostop`) write that fails clears the
  "restart-next" flag so the failure does not leak a spurious RESTART into the next device's
  transaction. A timed-out transfer aborts the block and clears its FIFOs so the next one does not
  start behind a half-finished one.
- **The PIO buses assemble their own programs.** The C shell owns pioasm; this crate owns registers,
  so the QSPI, I2S and RGB programs are hand-assembled instruction words in the source. The QSPI bus
  runs command frames and pixel data on one state machine (command bytes software-expanded to land on
  D0 across eight clocks; pixels streaming four bits per clock, DMA-fed). The I2S path is ping-pong
  DMA, never polled FIFO writes — the four-word FIFO holds 83 µs and a single display draw is two
  hundred times that. The RGB engine is a two-channel hardware loop with no interrupt in the frame
  path: the data channel streams a whole frame and chains to a reprogram channel that reloads its
  read address, so a buffer flip is one store that takes effect at the next frame.

### The USB device controller — `usb` (reference driver)

The port owns the chip's USB device controller and presents it as a `usb_device::bus::UsbBus`, so
the device side of USB is Rust from the register up, with the class layer (`usbd-serial` for the
console) reused from the `usb-device` ecosystem rather than written here. The controller is one
source for both chips over the pac, under the same feature split as the rest of the crate.

- **The trait is the whole contract.** `alloc_ep` assigns an endpoint its dual-port-RAM buffer and
  endpoint-control word; `enable` connects the pull-up; `reset` and `set_device_address` follow the
  bus; `write`/`read` drive the per-endpoint buffer-control word (the data-PID toggle and the
  AVAILABLE/FULL handshake, double-buffered where the class asks for it); `set_stalled`/`is_stalled`,
  `suspend`/`resume`; and `poll` reads the SIE and buffer status into a `PollResult` — bus reset,
  setup, IN complete, OUT ready, suspend, resume. Nothing above the trait names the chip.
- **Polled, never interrupt-driven.** The controller's interrupt stays masked and the stack is
  advanced by calling `poll` from the console loop on core 1. This is what lets USB live on one
  core without a per-core interrupt-enable question, and what keeps a busy application core from
  ever affecting the console.
- **The control endpoint's OUT buffer is armed lazily, never left armed.** A SETUP packet disarms
  it; the driver arms it for the DATA stage only when the request has one (an IN request, or an OUT
  request with a non-zero length), and re-arms after a full-length packet only. An EP0 OUT buffer
  left permanently armed carries a stale data PID into the next control transfer, and the host's
  first write to the port (the line-coding request) hangs. Every other OUT endpoint is re-armed
  continuously, as the class layer expects.
- **The chip's PHY isolation is cleared.** Where the controller's main-control register resets with
  the PHY isolated (the RP2350 does), the driver clears it on enable; a port that leaves it set is
  fully configured and never enumerates.
- **The device's identity is the framework's, not the port's** — the vendor and product ids and the
  manufacturer and product strings are constants of `light_core::usb`, presented identically by
  every port's console device, and the framework's scripts find a board by them. Only the serial
  string is the port's (its chip family), so two boards on one host stay distinct devices. The
  identity is the one the SDK's console presented, so the tooling's detection is unchanged.
- **The 1200-baud trigger.** The CDC class reports the host's line coding; when the host sets 1200
  baud the console enters the BOOTSEL bootloader through the shell (`light_shell_reset_to_bootsel`).
  This is the reflash path for a board with no debug pads, so it is part of the contract, not a
  convenience.
- **Enumeration state is exposed, not consumed here.** The loop publishes whether the device is
  configured (`shell::usb_mounted`); the power manager reads it as the "on external power" signal on
  boards with no VBUS-sense pin.

### The USB host role — `usb_host` (feature `usb-host`)

A board whose native USB port hosts instruments builds the port with `usb-host` instead of
`usb-console`, and the port then provides [`light_midi::Host`] over the ecosystem's host stack —
`cotton-usb-host`, over its own controller driver for this chip (vendored under `lib/` with the
framework's fixes and its RP2350 driver; every change is listed in its `LIGHT_PATCHES.md`). The
stack does enumeration, hub topology and hot-plug; the port owns the MIDI class, the device slots,
and the way the stack is driven. The controller under the stack is chosen by feature — the native
one here, or the PIO host of the next section — and the MIDI layer is the same code over either.

- **Polled from the runtime, no executor, no interrupt.** The stack is written for an async
  executor woken from the controller's interrupt, but every one of its futures re-reads the
  controller when polled, so one poll per runtime pass with a waker that does nothing drives it
  completely. The interrupt its constructor unmasks is masked again before interrupts are
  re-enabled. The bus task is one future, type-erased into aligned storage in `.bss` and driven as
  `dyn Future`; `Host::task` is one poll of it.
- **A MIDI IN endpoint is a hardware-polled pipe, never a bulk read.** On these chips the stack
  runs bulk transfers on the one general-purpose pipe and holds it until data arrives; a bulk read
  pending on a silent instrument would stall every other transfer on the bus. The controller's
  polled interrupt pipes are per endpoint and serviced by the hardware, so each instrument's IN
  endpoint is opened as one, at a 1 ms interval and at the endpoint's own `wMaxPacketSize` (not
  a guessed maximum), and the MIDI OUT writes go as bulk transfers. The mount log line records
  what the descriptor walk found — interface, endpoints, cable counts, packet size, endpoints
  seen — so an instrument that mounts but misbehaves can be read off the console.
- **Each mounted instrument is written to by a future of its own.** The bus task keeps one writer
  per slot beside the IN pipes and polls all of them every pass; a writer takes what the
  application queued for its instrument, a packet's worth at a time, and gives the others their
  turn after every write. A write that must wait — refused for a while by a busy instrument, or
  left to the next frame — holds up only the next write to the same instrument, which must follow
  it anyway, and never another instrument's writes or the reading of any input. Written one slot
  after another, each write waited out before the next, that wait was where a forwarding board
  saturated: the queue for one instrument overflowed while the task stood behind another's write.
  The task's own waits on the bus (reading and setting a new instrument's configuration) keep
  polling the writers, since on the native controller a write in flight holds the one pipe those
  requests need. Unmounting an instrument drops its writer, cancelling a write in flight.
- **An instrument's input is taken only when its queue has room for a whole packet.** With the
  writes no longer pausing the task, input kept arriving while the application had not yet
  collected what came before, and a packet that overran the queue lost its events. Left in the
  pipe, it fills the pipe's ring, a full ring is not polled, and the instrument keeps its messages
  until there is room — backpressure from the application's queue back to the device.
- **The host's constructor pulses the controller's reset inside the port's critical section**, as
  every reset pulse in the port is (the two cores construct peripherals at the same moment).
- **The control endpoint's completion flags are cleared only when a completion is consumed.**
  Cleared on every pending poll as well, a completion landing between the read and the clear was
  wiped and the transfer — and the whole device-event stream behind it, hub status pipes included
  — never resolved. Woken from the interrupt that window is rarely hit; polled continuously it was
  hit within a few enumerations.
- **Mount reports carry the bus position** — the hub in front of the device and that hub's port —
  from the stack's topology, so a status display can show which socket an instrument is in.
- **Nothing resets the controller.** Hot-plug, hub-level and per-port, is handled by the stack; the
  application has no root-port workaround to run.

### The same host role on a PIO pair — `usb_pio` and `usb_host_pio` (feature `usb-host-pio`)

A board whose native port is the device — because the product's one connector must carry the
console and the route into the bootloader — hosts its instruments on a pair of ordinary pins
instead, and `usb-host-pio` builds the same host role over a full-speed USB host controller made
of software: one PIO block whole, a DMA channel, a hardware alarm, and two pins. It sits beside
`usb-console`, which `usb-host` cannot. The stack above it, the hub handling and the MIDI layer are
unchanged; what it implements is the stack's host-controller seam.

- **The bus is three state machines and fills the block exactly.** A transmitter at address 0
  whose input is a stream of two-bit instruction addresses — J, K, the end-of-packet and a release
  symbol — so NRZI and bit stuffing are done once, in the encoder, and the machine only drives what
  it is told at 48 MHz; a decoder clocked at the system rate and triggered a bit at a time; and an
  edge detector at 96 MHz that resynchronises the decoder on every edge and flags the start and
  end of a packet. The programs are the reference implementation's (the Pico-PIO-USB project's,
  MIT), hand-assembled and relocated the way every program in this crate is, and the packet-level
  procedure — what to wait for, for how long — follows that project's host, because every wait is
  a timing the USB specification sets. Both data pins are input-inverted at the pad; every
  line-state read un-inverts. The encoding and the two CRCs are pure arithmetic and are tested on
  the host, against the catalogue check value and a bitwise statement of the token CRC, where the
  host stack itself cannot be built.
- **The frame engine runs from a one-millisecond timer interrupt, not from the runtime loop.** A
  full-speed host must begin a frame every millisecond and answer inside a transaction within
  sixteen bit times; neither can wait for a runtime pass. So the alarm's handler owns the wire —
  start-of-frame, one transaction for every queued transfer, the attach and detach watch — and
  the futures the stack polls queue a transfer in a slot, read its outcome and free the slot. One
  transaction per endpoint per frame, as the reference host does it: a frame's work is bounded
  with every slot busy, and any endpoint's latency is bounded at a millisecond, which is the
  interval the native controller polls a MIDI endpoint at anyway. **The exception is a bulk OUT's
  first packet, which is sent the moment it is queued** when the frame has room left before the
  alarm. That is safe because queueing happens inside the critical section, where the handler
  cannot be using the bus. Without it, a message forwarded from one instrument to another waited
  a millisecond for the next frame. A NAK or the packets after the first carry on at the frame
  ticks, and control transfers never leave them. **An instrument's input is also polled between
  frames**, four times a frame, whenever the stack finds its ring empty and the frame has room. It
  is run from the thread side under the critical section in the same way. MIDI's endpoints are
  bulk, which a host may poll as often as the bus allows, so a message waits a quarter of a frame
  for its poll at most rather than a whole one. Only a pipe opened to be polled every frame is
  polled between them; a hub's status pipe is a true interrupt endpoint with an interval of its
  own, and stays on the frame ticks. The handler and its helpers
  are placed in RAM (the SDK's time-critical section), with the CRC tables and the pre-encoded
  handshakes beside them.
- **One rule makes the sharing safe: the handler and the futures run on the same core.** The
  handler is atomic against everything else on that core; the futures touch the engine only inside
  the port's critical section, which keeps the handler out for a few hundred nanoseconds. Nothing
  interleaves, so no flag is checked twice and no transfer is started while being cancelled. The
  controller is therefore constructed on the core that polls the stack, which is where its
  interrupt is enabled.
- **An interrupt pipe is a slot the handler re-arms**, polled at its interval with its packets
  kept in a ring until the stack collects them. The ring holds four packets, a runtime pass that
  writes to four instruments a frame each. **A pipe whose ring is full is not polled**: a packet
  received then would be acknowledged, and so dropped by the device, with nowhere to keep it.
  Left unasked, the device keeps it and offers it again, so a slow pass delays an instrument's
  input and never loses it. A control transfer is driven stage by stage from the future — setup at
  DATA0, data and status at DATA1 — so the handler knows transfers and nothing above them.
- **It is full speed only.** A low-speed device, directly or behind a hub, is reported as present
  and then refused — a warning, not an attempt — because the instruments this host exists for are
  a full-speed class and the reference's speed-switching machinery is half the code. A NAK that
  persists past the five seconds the specification allows a request is a timeout; a transaction
  with no sound answer three times running fails the transfer; two microseconds of SE0 on an idle
  bus is a detach, which fails every transfer and tells the detect stream.
- **The system clock must be a multiple of 12 MHz.** The dividers for 48 and 96 MHz are integers
  only then, and a fractional divider puts jitter on every bit. The stock 150 MHz is not such a
  multiple; a board that hosts on PIO chooses 240, 192 or 120 MHz in its build and the firmware
  says so at start-up if it did not get one.
- **The commit of a firmware on probation holds interrupts off for tens of milliseconds** (see the
  update module), during which no frame is sent. The instruments see a bus that went quiet and
  came back, which is what a hub's upstream does on a cable, and the stack re-enumerates what it
  must. Once, a few seconds after an update. **The frame tick then skips the frames it missed**:
  the alarm it runs on fires when its counter becomes *equal* to the target, so a next frame
  scheduled one millisecond after a frame that was due tens of milliseconds ago is a target
  already passed, reached only when the 32-bit microsecond count wraps some seventy minutes later.
  Before this rule the host sent no frame again after the first commit on the production board.
- **The engine can mark its transactions on a pin, for an oscilloscope to trigger on**
  (`set_trigger`). Either the pin is high for the length of every transaction to one device, or
  to all of them, or it is raised when a transaction goes unanswered and held until the next
  one to that device or the next frame, whichever comes first, so a device that has gone does
  not leave it high. With a capture whose trigger point sits late on the screen, the second
  mode shows what the device did instead of answering: stayed silent, or replied with something
  this end could not decode. The board chooses the pin and makes it an output; the engine only
  sets and clears it, which costs a store at each end of a transaction, and with no trigger set
  those stores change no pin.

### The wireless part — `wifi` (feature `wifi`)

Some boards of this family carry a radio, which is a **second chip with no firmware of its own**:
it is powered, handed a quarter of a megabyte of image, and only then is there a radio. The image
travels as an asset in the data partition rather than inside the firmware
([08-assets-and-tooling.md](08-assets-and-tooling.md)); what this port supplies is the bus, the
clock the ecosystem driver expects, and the driving of a stack written for an executor this
framework does not have.

- **The bus is built out of PIO, because no peripheral can do it.** The part speaks a protocol that
  is SPI in shape but **half duplex on one wire**: the host clocks a command out, reverses the pin,
  and clocks the answer back on the same wire. That is eight instructions, with the two bit counts
  loaded per transfer. Two variants of the program exist, chosen by the resulting rate — the
  difference is one clock edge, and the wrong one for the rate corrupts occasional replies while
  leaving everything else looking correct.
- **THE QUEUES ARE FILLED BY DMA, NEVER BY THE PROCESSOR, AND THIS IS NOT ABOUT THROUGHPUT.**
  Feeding them from a polled loop silently corrupts the data: measured on the reference part, a
  round trip came back with **the last bit of every word after the eighth cleared** — the same
  offsets every time, at different addresses, with the bus's own status word reporting no error and
  short transfers unaffected. Nothing above the bus can recognise that for what it is; what it
  looks like several layers up is a radio refusing one command out of hundreds for no reason. A
  single channel carries both directions, since they never overlap.
- **The clock the driver asks for is four lines**: the chip already counts microseconds for the
  framework's log, and the second of the two functions — the one that exists to wake a sleeping
  executor — does nothing, because there is no executor and every future is polled once a pass.
- **The driver's own account of itself is forwarded into the framework's log**, capped below its
  per-transfer level. A radio that refuses reports the reason there and nowhere else, so discarding
  it turns every bring-up into guesswork.
- **On a board where the radio is fitted, the pin that carries the indicator on the plain variant
  is the radio's chip select.** The indicator such a board has hangs off the radio's own pins, so
  it belongs to the radio's module and not to the board's wiring.
- **The reference part joins networks protected the older way, and does not join a network offering
  both the old and the new protection** (mk5, measured). Offered the choice, the driver asks for the
  newer exchange; the access point refuses the authentication outright, and the radio never reaches
  the key exchange. Asking for the older exchange instead gets further -- it authenticates and
  associates -- and then the part's own supplicant fails the key exchange and the access point
  disconnects it, because the driver announces protected management frames on that path and offers
  no way to withdraw the claim. So both routes fail on such a network, for different reasons and at
  different stages. Two consequences worth carrying: a radio that must reach a network of this kind
  needs the driver changed, not the application; and the report for a refused join names this as a
  cause beside the passphrase, because from above the two are identical and the passphrase is the
  one everybody checks first.
- **Anything the radio would answer by refusing a command is checked before the command is sent,
  because the driver treats a refusal as fatal** (mk5 decision). The driver panics on any non-zero
  ioctl status rather than returning it, so a value the part simply will not accept does not come
  back as an error — it stops the board. The credentials a join is given are the case that matters
  in practice: a passphrase outside the protocol's 8-to-63 characters is refused outright, and a
  mistyped passphrase is the most ordinary mistake there is at that prompt. Two consequences follow
  from where the check sits. It belongs in the port, beside the call it protects, rather than only
  in whichever application collects the credentials — the panic is the port's to prevent, and an
  application that bounds its own buffers can still miss a *minimum*. And because nothing has been
  said to the radio yet, a refusal costs nothing: it does not spend the one join attempt the part
  allows per power-up, so the correction can simply be typed again.

### The same part's short-range radio — `bluetooth` (feature `bluetooth`)

**Additive to `wifi`, never an alternative to it** (mk5 decision). The two radios are not two
devices: they share the silicon, the bus above, and one power-up. So asking for this takes the
vendor drop whose image carries both, adds the separate patch the short-range side wants on top, and
hands back a second driver handle beside the first — a transport carrying the standard
host-controller protocol and nothing above it. What speaks profiles sits on top and is not a port's
business.

- **The port stops at the transport.** A stack belongs above: it is chip-independent, so putting it
  here would tie something portable to one part.
- **The proof of bring-up is an address read out of the running controller**, exactly as it is for
  the wireless side. It arrives byte-reversed against the wireless address because the protocol
  reports it little-endian and one part's two radios share an address block — which is itself a
  second confirmation the value came off the controller rather than out of the image.
- **The image is an asset like the other two**, protected by the same pack digest.

> **Its host stack pins the driver's version, and the pin is the awkward part.** A host stack and
> this driver must agree on the crate that defines the host-controller protocol between them, and
> they agree at exactly one pairing — which is a *later* driver than the one the wireless path was
> built and proven on. So adding a stack is not additive: it is a breaking upgrade of the driver
> that carries firmware updates over the air. The upgrade is therefore its own step, proven by the
> wireless path still working, before any stack is put on top of it.

### Its `critical-section` implementation

The RP2 critical section is **interrupts off on this core AND a hardware spinlock held against the
other core**. There is exactly one implementation, and it is nesting-aware: a section entered while
interrupts are already disabled is treated as nested and does not touch the spinlock, which is what
makes it safe to call from inside another section.

- The restore state is one bool, "was this the outermost section".
- It uses spinlock 31, the lock pico-sdk and rp2040-hal leave free for exactly this purpose; the
  SDK's own `critical_section_t` uses claimed locks from a different range, so the two never contend
  — they simply do not protect each other's data, the expected split while the shell and the Rust
  side own separate state.
- One file serves both ISAs: the interrupt mask is PRIMASK on the Cortex-M33 pair (via `cortex-m`)
  and `mstatus.MIE` on the Hazard3 pair (via inline asm); the spinlock is the same SIO register
  either way. The `cortex-m` dependency is gated to `cfg(target_arch = "arm")`, so the Hazard3 build
  does not pull it in.
- It deliberately does **not** use `critical-section-single-core`: that implementation disables
  interrupts alone, which is wrong on a dual-core part.

---

## `light-stm32h7` and `light-stm32f4` — bare-CMSIS STM32 ports

### Responsibility

`light-stm32h7` is the STM32H743 port; `light-stm32f4` is the STM32F411 port. Both are written
against the reference manual directly — **no pac** — because the handful of registers each touches is
small enough that raw register access keeps the crate small and its failures legible. The C shell
(`light_shell_cmsis`) owns what a chip port's runtime owns: the CMSIS startup file and linker
script, the clock tree and the caches. The console, on every transport, is the port's and the shared
Rust shell glue's (below).

### Public surface

Both crates expose the same shape:

- a private `reg` module — `read`/`write`/`modify` over `read_volatile`/`write_volatile` — the
  port's whole peripheral vocabulary;
- `Clocks { sys_hz, ahb_hz, apb2_hz, tim_hz }` — the rates the shell hands over;
- `clock_init(&Clocks)` — starts TIM2 as a free-running 1 MHz counter;
- `now_us() -> u64` and `SysClock` (a `Clock`) — microseconds since `clock_init`, the 32-bit TIM2
  count extended to 64 bits by tracking wraps;
- `Breathe` (an `Idle`);
- `gpio` — pin wrappers over the chip's GPIO block (on AHB4 for the H7, AHB1 for the F4);
- `uart` — `Usart1`, the chip's USART1 on its default console pins as a console transport
  (`light_shell_cmsis::Transport`), non-blocking both ways;
- `usb` — the chip's USB OTG controller as a `usb_device::bus::UsbBus`, polled (below).

`light-stm32h7` additionally has `spi` — `Spi4Display` (`SpiDisplayBus`), whose one carried finding
is that the H7's SPI is a different generation from the F4's: the transfer size is programmed per
transaction and the FIFO must be primed before the start. `light-stm32f4` has no bus drivers —
nothing that has run on the F411 has needed one yet.

### Behaviour and invariants

- **`now_us` is a wrap-extended 32-bit timer.** TIM2 runs at 1 MHz; each read compares against the
  last count and bumps a wrap counter on a decrease. The two words are relaxed atomics: there is one
  core and one caller in practice, and a torn or reordered pair could only misplace a wrap by one
  read. It stays monotonic as long as it is read at least once an hour, which a polled runtime does
  thousands of times a second.
- **The clock rates come from the shell.** The port never assumes a frequency; the shell measures
  what its clock tree actually produced and passes it in `Clocks`.

### The USB device controller — `usb` (the Synopsys OTG cores)

Both chips carry a Synopsys OTG core — the H743's second instance (OTG_FS, the one on the PA11/PA12
pins) and the F411's OTG_FS. The core is shared by a whole family of parts and the ecosystem's driver
for it, `synopsys-usb-otg`, already carries the per-revision quirks (the two opposite meanings of
the VBUS-sense bit, when an OUT endpoint is re-enabled) that a fresh driver would have to find on
hardware again. So on these ports the **controller driver is the ecosystem's, and the port
implements its `UsbPeripheral` seam**: the register base, the PHY (the internal full-speed one), the
FIFO depth and endpoint count, and `enable()` — the bus clock and reset, the pins, and on the H7 the
PHY's supply detector (`USB33DEN`), without which a fully configured controller never enumerates.
The 48 MHz kernel clock is the shell's, part of the clock tree it builds (PLL3 on the H7; the PLL's
Q output on the F411). The port also owns the driver's endpoint memory (in `.bss`) and constructs
the bus once (`usb::init`), handing back the `UsbBusAllocator` the class layer builds on.

Above the trait everything is as on the RP2: the CDC class is `usbd-serial`, the device is polled
from the console loop, and the identity is the framework's shared one (`light_core::usb`). Where the
RP2 port writes its own driver over the pac, these ports reuse one — the contract each satisfies is
the same trait, and which side of it the port stops at is the port's business.

### The critical-section split — why the two flavours cannot coexist

Both STM32 ports take `cortex-m` with its `critical-section-single-core` feature: on a single-core
part the critical section is PRIMASK alone, and the dual-core spinlock the RP2350 port needs has no
counterpart here. That feature registers a **global** `critical-section` implementation via
`set_impl!` — and so does `light-rp2`. `critical-section` permits exactly one implementation in a
final binary; two is a link-time collision. This is why a port is a per-firmware choice and the
ports cannot share a workspace-wide build: each firmware links exactly one port, which supplies
exactly one critical-section implementation. Each STM32 `lib.rs` keeps a `use cortex_m as _;` so the
linker actually sees the crate that carries its acquire/release symbols — a crate nothing names is a
crate the linker drops.

---

## The C shell and its ABI (`light_shell`, pico-sdk)

### Responsibility

The C shell is the thin C layer that owns everything pico-sdk must own and nothing else. The runtime
comes up through the SDK's `crt0` and `runtime_init` exactly as for any SDK program; the shell
launches the second core, reads the resolved clocks, and hands control to Rust — core 0 through
`light_app_main`, core 1 through `light_app_core1_main` — and does not get it back. It has **no
stdio and no USB**: the console, on both its transports, is the port's, in Rust (the `usb` and
`uart` modules above, driven by the core-1 loop below), and so is the USB host role (the `usb_host`
module, on core 0). What stays in C is what only the SDK can do — boot, clocks, multicore launch,
the bootrom (BOOTSEL entry and the BOOTSEL button read), the SDK's own panic hook, and the
hard-fault handler. Keeping the shell to one `main.c` makes the size of the Rust↔C boundary
visible. It is built as a CMake *function* (`light_shell_configure(<target>)`) rather than a
library, because the panic hook is a per-executable setting; the same shell serves both roles,
which differ only in which feature the port crate is built with.

### The ABI

The whole boundary is a handful of functions.

**Shell → Rust** (the shell calls these):

- `light_app_main(const struct light_shell_info *info) -> !` — the Rust entry, called once on core 0
  with the resolved clock rates (`clk_sys_hz`, `clk_peri_hz`). It never returns: it constructs the
  peripherals, builds the modules, and runs the runtime loop forever.
- `light_app_core1_main(const struct light_shell_info *info) -> !` — the Rust entry for core 1,
  called once after launch with the same clock rates (the UART's baud divisor needs the peripheral
  clock). It owns the whole of core 1: it brings up the console transports and runs the housekeeping
  loop forever (below).
- `light_app_panic(const char *msg, size_t len) -> !` — the SDK's own panics (assertions, spinlock
  misuse), formatted by the shell's `PICO_PANIC_FUNCTION` hook, hand their message to the Rust
  panic relay, which prints it and finishes the panic (below). Rust's own panics take the same relay
  directly, so every panic on the board — whichever side and core raises it — ends the same way.

**Rust → shell** (Rust calls these; the SDK owns what they do):

- `light_shell_reset_to_bootsel(void) -> !` — enter the BOOTSEL bootloader through the bootrom, so a
  reflash needs no button. The panic relay calls it on a device-role board, and the console calls it
  when the host asks (the 1200-baud trigger).
- `light_shell_bootsel(void) -> bool` — whether the BOOTSEL button is pressed, read at runtime. The
  button shares the flash chip-select (QSPI_SS), so the read is flash-safe: it runs from RAM with
  interrupts off, floats the chip-select, samples the pin (pressed is low), and restores it before
  returning. The chip-select bit differs between the RP2040 and the RP2350, which is why the read
  lives in the shell and not above it. Each read is a short interrupts-off window, so a caller
  samples it at a modest rate (a few times a second), never every pass beside a USB host. A board
  with no other button uses it as its one input. **And the other core is parked meanwhile**: core 1
  runs the console from flash, and a cache miss while the chip-select floats fetches garbage — a
  literal-pool read handed the console loop a pointer made of a spin count, and it died silently.
  The read is bracketed by the SDK's multicore lockout, the mechanism its own flash writes use.

- `light_shell_update_slot`, `light_shell_flash_erase` / `_program` / `_read`,
  `light_shell_reboot_update`, `light_shell_commit` — replacing the device's own firmware. Every
  one is a boot-ROM routine, which is why they are here: finding the slot that is not running,
  writing it under the map's permissions, starting what was written (a reboot that **names the
  window**, which is how the bootloader is told to prefer that slot over the comparison it would
  otherwise make), and keeping an image started on approval. The scratch space a commit needs is
  the caller's, because it is eight kilobytes and only a product that puts its images on probation
  ever needs it; the port names the size, in words, and an application passes what the port names.
- `light_shell_data_region(uint32_t *offset, uint32_t *size) -> bool` — where the flash map set a
  region aside for data, for firmware that keeps its assets out of its own image. Only the boot ROM
  can be asked: the map was read at boot and is not in this image. The region is found by what it
  **accepts** rather than by name or number, because that is what decides where a download of assets
  lands. False on a device with no map, or a map with nothing in it that accepts data.

`ShellInfo` is the one thing the shell knows and Rust must not assume — the clock rates the SDK
runtime configured (pico-sdk's defaults are 125 MHz sys on the RP2040, 150 MHz on the RP2350).

### The two-core division

The shell's defining arrangement is that **the console lives on core 1 and core 0 never touches
it.** Core 1 is a Rust loop; the C shell only launches it.

- `main` launches core 1 first (resetting it before launch, or a warm restart of core 0 hangs in the
  FIFO handshake) and waits for the launch handshake before calling `light_app_main`.
- In the default **device role**, core 1 brings up the port's USB device stack — the `UsbBus`
  controller driver with a CDC-ACM class on it — and the UART where the board has one to give, then
  each pass polls the USB device, drains the log queue to every transport it has, pumps input bytes
  from any of them into the app, and publishes the enumeration state. The stack is polled, never
  interrupt-driven, so core 0 can be arbitrarily busy without ever stalling the console.
- In the **host role**, the native port is a USB *host* for MIDI instruments, so there is no CDC
  console: the console is the UART alone. The host stack runs on **core 0**, one poll per pass of
  the runtime, in the application's own context (see the host role below). Core 1 keeps the UART
  console pump and the panic relay.
- **The UART is the board's decision.** The console's UART pins (the port's `UART_TX`/`UART_RX`,
  the chip's default console pair) are ordinary GPIO that a board may have committed to something
  else — an audio interface, a buzzer. The board's instantiation crate constructs the `Uart` and
  hands it to the loop, or hands `None`, and the loop is the same either way; a board that gives up
  the UART keeps the CDC console and its reflash path. The USB device stack is a feature of the port
  crate (`usb-console`), on for every device-role board and off for the host role, which then carries
  no device stack at all. `usb-console` is built on `usb-device`, which is the device controller's
  driver alone, a `usb_device` bus with nothing on it. A firmware that is itself a USB device of
  another kind, such as a MIDI instrument, takes `usb-device` without the console. It builds its own
  device and classes on the bus and polls them from its own loop, and its console is the UART.

#### The two stacks, and why core 0 gets both scratch banks

These chips have two small scratch memory banks at consecutive addresses, and the platform's default
arrangement spends one on each core's stack. The shell does not use its half: core 1 runs on an
array of the shell's own in ordinary RAM, painted before launch so its headroom can be reported on
the console after boot. That left a bank reserved for nobody while the other was **four kilobytes
for everything core 0 does** — and rather less in practice, since the shell has spent some of it
before an application's `main` is reached.

Four kilobytes was not enough, and the way that showed up is the point. **A stack overflow here is
silent**: the platform's guard is off (it faulted core 1 at boot when it was tried, and it guards the
linker's stack symbols rather than the shell's array anyway). A single frame in the wireless part's
path needed more than the whole bank, so that path ran off the end of the stack every time it was
used and appeared to work — because what lay below was the idle bank. It only became a fault when a
build inlined two such frames into one and it ran past that bank too, into nothing at all, and the
core locked up with no console to say so.

So the shell tells the platform it provides core 1's stack (which it does), and replaces one linker
fragment — the mechanism the platform offers for exactly this — to hand both banks to core 0:
**eight kilobytes, at no cost to anything else**. The fragment is written in terms of the platform's
region symbols and never an address, so it holds for both chips in the family, which put their
scratch banks in different places. The freed region is declared with zero length rather than deleted,
so anything that asks to be placed in it fails the link loudly instead of being put somewhere that is
now a stack.

  This is headroom, not a licence: large objects still belong in `.bss` behind a `StaticCell`, and a
frame measured in kilobytes is still a defect. What the extra bank buys is that finding one is a
diagnosable fault rather than a silent corruption that happens to land somewhere harmless.

### Behaviour and invariants

- **Logging never blocks the loop.** Core 1 never waits for CDC TX space: while it waited it would
  not be polling the device, so the host's next transfer would time out. A line the CDC class takes
  only part of — the host reading slowly — keeps its remainder, which is handed over on later passes,
  and **no further record leaves the log queue until it has gone**. A slow host therefore backs up
  into the queue, whose push side drops and counts what does not fit and reports the count in the
  stream, rather than losing lines silently inside the CDC class. The UART, whose FIFO is shorter
  than a line, is waited for byte by byte with a bounded spin: a line costs the console core its
  wire time and no more, and a wedged transmitter costs a bounded spin, never a hang.
- **Boot-time lines wait in the queue, not the loop.** Records leave the queue only while a
  listener can take them. A USB host is listening once it has raised DTR on the port, and the CDC
  class is written to only then: bytes handed to it earlier would be cleared by the enumeration's bus
  reset or dropped past its store, with nothing counted. On a board whose only console is USB, lines
  logged before the host connects therefore sit in the bounded queue and are drained when it does;
  beyond the queue's depth they are dropped and counted, as at any other time. A UART cannot say
  whether anything is attached, so it always counts as listening — and on a board with both
  transports, the boot's lines go to the UART alone unless the application waits for the USB host.
- **The boot can wait for the console: the platform's own setting, kept.** By default the application
  starts as soon as core 1 is running. `PICO_STDIO_USB_CONNECT_WAIT_TIMEOUT_MS` — the pico-sdk's
  setting for holding at boot until a host opens the USB console: milliseconds, negative for
  indefinitely, 0 for no wait — is honoured by the shell in place of the SDK's USB stdio, which the
  shell does not use. With it set, `main` waits after launching core 1 and before
  `light_app_main`, polling `light_shell_console_connected` (exported by the port's console, and
  always true where there is no USB console), then waits `PICO_STDIO_USB_POST_CONNECT_WAIT_DELAY_MS`
  (default 50) as the SDK does. Either may be a compile definition of the executable, or a CMake
  variable, which `light_shell_configure` forwards. Core 1 runs throughout, so the 1200-baud
  reflash still works while the boot waits. An application on a board with a UART as well sets it
  to see its boot on USB; an application that must run with no host attached sets it only for its
  bench build.
- **The 1200-baud trigger enters BOOTSEL.** When the host sets the CDC line coding to 1200 baud the
  console calls `light_shell_reset_to_bootsel`. This is how the flash script reflashes a board with
  no debug pads — open the console at 1200 baud, then write the UF2 to the volume that appears — so a
  device-role board is always reflashable while its console enumerates.
- **The panic hand-off keeps the board flashable.** A panic is formatted (memory only) on the dying
  core and printed by core 1, which owns the console: the raising side stores the message, sets a
  pending flag, and busy-waits (never sleeps, so a panic raised inside an interrupt does not re-enter
  the SDK's "sleep in exception handler" panic) for core 1 to relay it; core 1 prints it and keeps
  polling the device so the bytes actually leave. Afterwards a device-role board drops into BOOTSEL so
  a halted board still takes a reflash; the host-role board, flashed over SWD with no CDC, halts at a
  breakpoint where a debugger can read the message. If core 1 never relays it — blocked on a lock the
  dying core held, typically — the message stays in memory for a debugger.
- **The enumeration state is the "on external power" signal.** `light_rp2::shell::usb_mounted()`
  reports whether the device is configured — the only such signal on boards with no VBUS-sense pin,
  which the power manager gates power-off on.
- **Stack placement is load-bearing, and core 1's stack is measured.** Core 1's stack is a static
  array in ordinary RAM, not the linker's `SCRATCH_X` default that sits directly below core 0's
  stack: a deep core-0 call chain was found landing on core 1's live frames, killing core 1 (the
  console) alone while the application ran on. Core 0's stack is 4 KB (its scratch bank); core 1's
  array is 8 KB, sized by the shell itself (the SDK's `PICO_CORE1_STACK_SIZE` only sizes the linker's
  unused reservation). There is **no MPU guard** on either (the SDK's faulted core 1 at boot when
  tried, and would guard the linker's symbols rather than the array), so an overflow is *silent*: the
  Rust console loop measured 5.3 KB deep through enumeration, and at 4 KB it overran into whatever
  `.bss` the linker placed below the array — on one board harmless, on another the scanout engine's
  DMA control word, and the board went dark with no console to say why. So the shell paints the
  array before launch, `light_rp2::shell::core1_stack_headroom()` reads back the untouched bytes, and
  the console logs `core 1: N of M stack bytes never touched` once after boot, when a host is
  listening. Module state lives in `.bss`, not on the stack.
- **A hard fault records itself.** The shell's handler copies the stacked frame and the faulting core
  into `light_shell_fault[core]` and hands the fact to the panic relay before halting, where a
  debugger can read it. The SDK's default handler breakpoints, which with no debugger attached is a
  second fault inside the first: a lockup that leaves nothing behind but a PC of `0xFFFFFFFE`.

Neither role's build links **any SDK stdio or USB stack**: `pico_stdio_usb`, `pico_stdio_uart` and
their knobs are absent, and no application supplies a `tusb_config.h`. pico-sdk is used as shipped.

### A TrustZone image: the shell Non-secure, under a Secure monitor (RP2350 Arm)

*mk5 decision; hardware-verified on the reference production board (crossfire, secure boot
enforced). Verified there: boot through the bootloader and an A/B slot; the PIO USB host
enumerating its hub; the console; and a wired update staged, started on probation and committed
through the monitor.*

**Responsibility.** On the RP2350's Arm cores an image can be **two programs in one signed slot**:
the framework's Secure monitor (`secure/light-secure-rp2350`) at the start, and the whole of the
application, shell included, running Non-secure after it. The monitor owns what decides what runs
and how: the clock tree, the flash interface, OTP, the boot ROM, the watchdog, the power manager and
the reset controller. Everything the application drives is its own: its pins, its peripherals, the
DMA, the USB controller, the PIO blocks, its memory and every interrupt. The part of a firmware that
parses what the outside world sends it, a USB host above all, is then fenced off from anything that
could keep it there. It cannot rewrite the image it runs from, the bootloader or the flash map. It
cannot reach OTP or the clocks. The most it can do is stage an image in the other slot, and the boot
ROM refuses that unless it is signed.

**Public surface.**
- `light_add_secure_monitor(<name> [SYS_HZ … PLL_SYS_VCO_HZ … PLL_SYS_POSTDIV1 … PLL_SYS_POSTDIV2 …])`
  (`cmake/LightTrustZone.cmake`) builds the monitor for a product's clock. The clock is the one
  thing about a board the monitor is told, because it brings the clocks up in the application's
  place. The four numbers are the ones a pico-sdk board gives its runtime.
- `light_trustzone_image(<target> MONITOR <name>)` makes an executable the Non-secure half. A module
  calls it, then `light_seal_image`, then `light_shell_configure`, in that order.
- The shell ABI keeps its names. The functions above that call the boot ROM are not compiled into a
  Non-secure shell (`LIGHT_SHELL_NONSECURE`). The monitor serves them under the same names through
  its SG veneers, and the application calls them exactly as before. Five are added:
  - `light_shell_clocks(sys*, peri*)`: the rates the monitor set;
  - `light_shell_launch_core1(entry, sp, vtor)`: start core 1 in the application's world;
  - `light_shell_reset_blocks(mask, pulse)`: reset or release blocks the application owns;
  - `light_shell_chip_revision()`: the chip's revision;
  - `light_shell_secure_fault(record*)`: the fault that ended the previous boot, if any.
- `light-rp2`'s `nonsecure` feature routes the port's two uses of what the monitor keeps through
  those calls: the reset controller (`reset_cycle`) and the chip's identity register
  (`chip_revision`). `light_rp2::shell::secure_fault()` reads the fault record.

**Behaviour and invariants.**
- **One ELF, sealed like any other.** The monitor is built first and linked into the application as
  a blob at the start of the slot, so its block is the image's block and the platform's sealing
  signs both halves together. The boot ROM therefore verifies the application along with the
  monitor. The A/B slots, the bootloader, the flash plan and the update path see an ordinary image.
  The application's own start block is switched off, so the image's version goes onto the block
  sealing adds.
- **The split is fixed.**

  | | Secure monitor | Non-secure application |
  |---|---|---|
  | flash (slot window) | `0x10000000`, 64 KB; its last 4 KB is the veneers, Non-secure callable | `0x10010000` to the end of the 1 MB slot |
  | SRAM | SRAM0 to SRAM3 (256 KB) | SRAM4 to SRAM9 (264 KB) |
  | attribution regions | none of its own | 7: veneers, flash, RAM, and the 4 peripheral ranges the chip interleaves with the monitor's |

  The eighth region is the boot ROM's own, and it is left as the ROM set it. The access controller
  repeats the split for every bus master, so the DMA, which is all Non-secure, cannot reach the
  monitor's RAM or a block the monitor keeps.
- **RAM is split between the two groups of four banks, never inside one.** The chip stripes SRAM0
  to SRAM3 across the first 256 KB word by word, and SRAM4 to SRAM7 across the next 256 KB. A
  single bank is every fourth word of its group, not a range of addresses. The first attempt gave
  the monitor SRAM0 alone and the application then took a bus error on every fourth word of what it
  believed was its own RAM, on its first store in `crt0`. So the monitor has the whole first group,
  far more than it uses, and the application has the second group and the two scratch banks.
- **Every request is checked before it is served.** A buffer must belong to the application at both
  ends and must not change hands in between (the test `cmse_check_address_range` makes). Flash may be
  erased or written only inside the slot that is not running, and read only there or in the data
  region. A reboot into an update must name that slot. A reset request may name only the
  application's own blocks. The commit borrows the monitor's scratch, never the application's,
  which therefore cannot disturb the rewrite of the running image's sector.
- **The application's runtime skips what it cannot do.** pico-sdk's start-up steps for the clocks,
  the resets, the boot ROM's locks and the power manager are compiled out, because the monitor has
  done them or they belong to it. The SDK is told the clock rates instead. The inter-core FIFO
  interrupt is the Non-secure one. Core 1 waits in the boot ROM on the Secure side, so the monitor
  starts it, sets up its half of the split and enters the application's entry, which runs the
  SDK's per-core start-up as its launcher would.
- **Interrupts are enabled in the Secure state before the application is entered, on each core.**
  The boot ROM chains into an image with them disabled, and the platform's runtime re-enables them
  in a per-core start-up step. Run Non-secure, that step clears only the Non-secure mask. The
  Secure one, left set, masks every interrupt in both worlds. That was found on the board: the
  application ran with its interrupt lines enabled and pending, and took none of them.
- **The global exclusive monitor bit is set from the Secure side on both cores.** The runtime's
  software spin locks need it, and a write to it from the Non-secure world would be ignored.
- **A refused access ends the boot and is reported on the next one.** An attribution fault, or a bus
  error from a block the application can address but is not granted, enters the monitor. The
  monitor records the kind, the status, the PC and the address in the top 4 KB of its own RAM,
  which its link leaves out and nothing on the way back through a reboot touches, and then reboots.
  **Not the watchdog's scratch registers**, which look made for it: the boot ROM keeps four of
  them, and its reboot routine stores the reboot's own parameters in two more. A record kept there
  arrived with its kind intact and its PC and address zero. The application reads the record back
  at start-up, which clears it, and repeats it on every `stats` until the next boot. Said only at
  start-up it would be said to nobody, since no host is listening yet. After three in a row the
  monitor reboots into BOOTSEL instead, so a board that faults at start-up still takes new
  firmware. The monitor has no console of its own.
- **The wall is tested on the board, not assumed** (mk5, measured). A console probe (`isolation`
  in the reference application) asks the monitor, through the same calls the port makes, for
  eight things it must refuse, beside one it must grant:
  - reading the bootloader's sector, and the running slot;
  - erasing either of those;
  - programming the update slot from a buffer in the monitor's RAM;
  - rebooting into the running slot as an update;
  - resetting the system PLL;
  - starting core 1 a second time.

  All eight were refused and the grant made. Its read of the monitor's RAM ended the boot, and the
  next boot reported an attribution fault at that address, from the probe's own instruction.
- **For bring-up, a black box in flash** (`FAULT_LOG <offset>` to `light_add_secure_monitor`, a
  sector outside every partition). Each boot the monitor ends on core 0 also writes one page there:
  the record, the fault registers whole, the start-up stage reached and the top of the faulting
  stack. It can be read from BOOTSEL with `picotool save -r`, which is what a board that faults
  before its console comes up needs. A BOOTSEL request from core 0 is recorded too, because that is
  where a panic on a device-role board ends. Core 1 is stopped through the power manager around the
  write, for the reason the port parks it (above). Core 0 cannot be stopped that way, since released
  it would boot the chip again under the reboot, so a boot core 1 ends leaves only the RAM record.
  A product leaves it unset: the reference board's image has it in its debug build only.
- **The BOOTSEL button reads as never pressed.** It shares the flash chip-select, and floating that
  from the Non-secure world is what the split exists to prevent.

**Notable decisions and constraints.**
- **The monitor is the one crate built with a nightly compiler.** The TrustZone entry and call ABIs
  are not stable. Its directory pins the nightly and the build runs there, so nothing else picks it
  up, and Corrosion, which builds with one toolchain, is not involved. See
  [10-build-and-release.md](10-build-and-release.md).
- **Soft-float in the Secure state.** The monitor does no floating point, so there is no Secure FP
  context for the boundary to protect. The application keeps the FPU, the double coprocessor and the
  GPIO coprocessor, all granted through NSACR.
- **Not supported, for now:** encrypted images (they run from RAM, which the split does not
  describe), and the Hazard3 cores (they have no TrustZone).
- **The monitor's flash is readable by the application's DMA.** It holds no secrets, so the DMA's own
  attribution regions are not used to hide it.

---

### The Rust-side shell glue is shared, not per-board

The ABI above is the C↔Rust contract. The **Rust** side of the shell on the RP2 port is the `shell`
module of the port crate (`light_rp2::shell`), used by every RP2 board and app and never copied into
one: the `ShellInfo` accessor; the core-1 loop itself (`core1_main(push, uart)`, the body of
`light_app_core1_main` — the board passes its console-byte sink and its `Uart` or `None`) and the
console transports it drives — the CDC class over the `usb` module and the `uart` module; the panic
relay (`panic_report`, and the `light_app_panic` entry the C hook calls); `usb_mounted()`; the
core-0 stack watermark; and the `bootsel` reader. The bare-CMSIS glue is
single-core (no core-1 loop) *and* chip-independent — the handshake is the same on every STM32 chip
— so it does not belong in one STM32 port crate; it is the shared `light-shell-cmsis` crate
(`Console`, `install`, `service`, `flush`, `usb_mounted`, `panic_report`, `ShellInfo`) that every
bare-CMSIS board uses. Either
way, a board's instantiation crate keeps only the thin `#[no_mangle]` / `#[panic_handler]` entry
points that call in. See [09-application-model.md](09-application-model.md).

## The bare-CMSIS shell (`light_shell_cmsis`)

### Responsibility

The same shape as `light_shell`, in miniature, for the STM32 ports — what pico-sdk's runtime
does for the RP2 boards, done here by the CMSIS startup file, ST's system file, and the small amount
this shell adds: the clock tree, and the caches where the chip has them. Two chips so far: the
H743 gets its caches and a 400 MHz clock tree with the 48 MHz USB kernel clock off PLL3; the F411
gets a 72 MHz clock tree off its crystal (falling back to HSI) with the 48 MHz USB clock off the
PLL's Q output. It is a CMake function,
`light_shell_cmsis_configure(<target> CHIP <stm32h743|stm32f411>)`, selecting the chip's
sources, arch flags, linker script and packaging step. The CMSIS device and core headers come from
the framework's vendored `lib/` checkouts, and the Rust staticlib is built for
`thumbv7em-none-eabihf` — hard float on both chips. Like the RP2 shell it has **no stdio and no
console**: the console, on every transport, is Rust's.

### The ABI

The boundary is one call in and nothing back:

- `light_app_main(const struct light_shell_info *info) -> !` — the Rust entry, with
  `ShellInfo { clk_sys_hz, clk_ahb_hz, clk_apb2_hz, clk_tim_hz, clock_status }` — the measured
  rates, and a static string saying what the clock tree did (which clock, which fallback), for the
  Rust side to log once its console is up.

There is **no `light_app_core1_main`**: with one core, the console loop the RP2 shell runs on core 1
is the Rust side's own job, called from within its runtime loop. There is no panic callback either:
a panic prints through the Rust console and halts at a breakpoint — there is no BOOTSEL to fall
into, and an ST-Link reflashes a halted part.

Internal to the shell (not Rust-facing): `light_shell_clock_init` / `_status`, declared in `shell.h`.

### The Rust shell glue — `light-shell-cmsis`

The single-core, chip-independent counterpart of `light_rp2::shell`, shared by every bare-CMSIS
board: the `ShellInfo` type; the **console** — `Console<B, U>` over the port's `UsbBus` (the CDC
class on it, through `usbd-serial`) and its USART (any `Transport`: non-blocking `write` and
`read`), plus the ITM stimulus port whenever a debugger has enabled it; and the panic path. A board
builds the console once from the port's `usb::init` and `uart` and **installs** it, and its console
module calls `service(push)` each poll: poll the USB device, publish the enumeration state
(`usb_mounted`), drain a bounded number of log lines to every transport, and pump input from any of
them to `push`. `flush(max)` at shutdown drains the last words while still polling the device so
they leave. The board's `#[panic_handler]` calls `panic_report`.

### Behaviour and invariants

- **The shell measures the clocks it built and passes them in.** On the H743 `main` enables the
  I-cache, runs the clock tree to 400 MHz, then computes `clk_sys`/`ahb`/`apb2`/`tim` from the RCC
  prescaler fields (the APB1 timers run at twice APB1 when APB1 is prescaled). On the F411 it runs
  the PLL to 72 MHz — 2 wait states, APB1 halved, the timers at the core clock — and 48 MHz on the
  PLL's Q output; the same multiplier and dividers serve the crystal and the HSI fallback, so a
  missing crystal is a USB clock out of tolerance (reported in the status string), not a different
  clock tree.
- **Order in the clock tree is load-bearing.** The supply configuration first, voltage scaling
  before frequency, flash wait states before the clock that needs them, prescalers before the
  switch — each done late hangs the core or silently fails. Every wait is bounded, so a missing
  crystal is a slow board (HSI fallback), not a dead one, and the status string reports what
  happened once the console exists. PLL1's Q output is configured even though it feeds no PLL
  directly, because `SPI123SEL` resets to it — leave it disabled and SPI1/2/3 configure perfectly
  while transferring nothing.
- **On the H743 the supply configuration must be written before voltage scaling is requested.**
  The chip applies no VOS change until `PWR_CR3` has been written once after power-up (the write
  that clears `SCUEN`); a VOS request made before it waits for a `VOSRDY` that never comes, the
  clock tree falls back to HSI, and the board runs at 64 MHz reporting a fallback nobody reads. The
  shell writes the LDO configuration first and waits for `ACTVOSRDY`.
- **The data cache stays off on the H743, deliberately** — the frame buffer is DMA territory, and a
  cached buffer handed to DMA is silently wrong. The debug interface is kept alive across `WFI`, or a
  running application becomes unreachable over SWD.
- **Three transports, because they fail in opposite ways.** The CDC console needs a host that has
  opened the port; the USART needs a wire but no host; SWO needs a debugger attached and one wire
  already on the SWD header. None may block: the USART and ITM TX paths spin on FIFO room with a
  bounded count and drop the byte on timeout — a debugger that enables ITM without draining SWO (as
  OpenOCD does after flashing) would otherwise stop the firmware dead — and a line the CDC class has
  no room for is dropped, never waited for. A lost log line is a log line. The USART is a different
  generation on the two chips (ISR/TDR/RDR with FIFO flags on the H7, SR/DR on the F4), and every
  difference fails silently if carried across, so each port codes its own.
- **A panic prints through the console it has, then halts.** `panic_report` formats the message
  into a static buffer, takes the installed console if nothing else holds it (a panic raised inside
  `service` itself cannot), writes the message to every transport while polling the device for a
  moment so the bytes leave, and halts at a breakpoint with the message still in memory for a
  debugger. The USB device stays connected but unserviced from then on; the host sees a port that
  has stopped answering, and the ST-Link reflashes the halted part.
- **The enumeration state is exposed** (`usb_mounted`), as on the RP2, for a board that has a use
  for it; no bare-CMSIS board yet gates power on it.

---

## Notable design decisions and constraints (summary)

- **Ports never enter host tests.** Register access is gated to `target_os = "none"`; the host build
  runs the portable crates against a mocked board.
- **The pac vs. bare-register choice follows the SDK.** On RP2 the pac is a clean, generated surface
  that dodges pico-sdk's un-exportable inline API; on STM32 there is no SDK to dodge and the register
  set is small, so raw `read_volatile`/`write_volatile` keeps the crate legible.
- **One critical-section per firmware.** `critical-section` allows a single global implementation, so
  each firmware links exactly one port. The RP2 port supplies a nesting-aware dual-core section; the
  STM32 ports use `cortex-m`'s single-core PRIMASK section. The two cannot coexist in one binary, and
  that is by design — the port is a per-firmware choice. The ports live in the separate firmware
  workspace, so this property never constrains the host-test build (see
  [10-build-and-release.md](10-build-and-release.md)).
- **The shell owns the runtime; Rust owns everything above it.** `crt0`, `boot2`/startup, the linker
  script, the clock tree, multicore launch and the interrupt vector table live in C. USB in both
  roles is Rust's, from the port's controller driver up — the native device controller, the
  native host controller through the vendored stack's driver, or the host built out of PIO. Rust
  is handed the measured clock rates and a tiny callback surface, and runs the application forever
  from `light_app_main` (and, on a two-core chip, the console forever from `light_app_core1_main`).
- **The framework runs single-core or multi-core; the application always occupies one core.** On a
  two-core chip the console and USB live on the second core so a busy render loop cannot stall them
  (and logging is non-blocking end to end so it can never deadlock the loop); on a single-core chip
  the same housekeeping folds into the runtime loop, with no `light_app_core1_main`. The
  application, its modules and its event bus are identical either way — the second core is used where
  it exists, never required.
