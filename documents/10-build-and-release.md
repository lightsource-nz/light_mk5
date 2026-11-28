# Build, Flash and Release

How a firmware image is built, put on a board, tested on the host, and versioned. The defining
choice is that **CMake stays the outer build driver** and drives cargo through Corrosion — the C
shell's build owns the image; Rust is a library it links.

## Responsibility

- Produce a firmware executable from the C shell plus the Rust staticlib, for a chosen board.
- Compile the assets (fonts, themes, UI designs) as part of that build and hand them to the crate.
- Run the portable crates' tests on the host.
- Flash an image to a board and open its console.
- Keep one version across the whole workspace and tag releases.

Everything below is invoked through a thin `scripts/*.ps1` layer that wraps a shared
`$LIGHT_PATH/scripts/light-*.ps1` implementation, so the same commands work across the lightsource
projects.

## The build model — CMake over Corrosion

- CMake is the outer driver. The pico-sdk build owns `crt0`, `boot2`, the linker script, multicore
  launch and PIO; the bare-CMSIS shell stands in for it on the STM32 ports. No firmware links SDK
  stdio or TinyUSB — the console and both USB roles are the port's, in Rust — so pico-sdk is used
  exactly as shipped, and `light_shell_configure` has no role to select. See
  [07-ports-and-shell.md](07-ports-and-shell.md).
- **Corrosion** imports the Rust crates into CMake: `corrosion_import_crate` names the per-board
  `staticlib` crates from the workspace `Cargo.toml`; only the crate the selected executable links is
  actually built. `crush` is imported as a **host** tool (`corrosion_set_hostbuild`) and built for
  the host inside the cross build, so it can compile assets during the firmware build without a
  second CMake tree.
- The top `CMakeLists.txt` selects, by `PICO_BOARD` / `LIGHT_BOARD`, which `module/<target>/`
  executable subdirectory to add. Each executable links its instantiation crate's staticlib plus the
  pico-sdk libraries it needs.

## Two workspaces, and uniform target naming

- **Two workspaces, one version.** The single-global `critical-section` (a property of that crate, not
  a defect — see [07-ports-and-shell.md](07-ports-and-shell.md)) means the ports cannot build
  together and none build on the host. A single workspace would therefore need a per-board
  `--exclude` list on every host test, grown by every new board. The tree is instead two workspaces: a
  **portable workspace** (the repository-root `Cargo.toml`: the framework crates, the portable
  application crates, and the host tools) and a **firmware workspace** (`firmware/Cargo.toml`: the
  ports, the board-support crates, the per-board instantiation crates, and the `module/*` executables,
  each firmware selecting one port). The portable workspace host-tests with `cargo test --workspace`
  and no port to exclude (only the two GUI tools, which have no tests). `firmware/Cargo.toml` is a
  virtual manifest whose members reach back into `crates/` and `module/` by path; each such crate
  names it with `workspace = "…/firmware"`, so cargo assigns it to the firmware workspace even though
  it sits under the portable root — no root `exclude` list is needed, so *neither* manifest carries a
  per-board list to maintain. Corrosion imports the firmware staticlibs from `firmware/Cargo.toml`
  (and `crush`, a host tool, from the root); the firmware crates depend on the portable ones by path
  across the boundary. Both manifests carry the same `[workspace.package] version` literal (cargo
  cannot inherit one across workspaces); a release bumps both in the commit it tags.
- **Uniform target naming.** A CMake `add_executable(<name>)` target and a Corrosion-imported crate
  of the same name collide in one CMake namespace. The convention keeps them apart: the instantiation
  crate is `light_app_<name>` and the executable is `<name>`, so the two never share a stem and the
  collision cannot arise. No crate carries an `_app` suffix.

The single-global critical-section itself is a per-firmware property; the workspace split shapes the
build *around* it, not the choice.

## The asset pipeline in the build

Three CMake helpers turn authored files into blobs and hand their paths to the linked crate as env
vars, which the crate `include_bytes!(env!("…"))`'s:

- `light_add_font(<name> FONT … DISPLAY … CRATE <crate> ENV LIGHT_FONT_LGF)` — renders a
  TrueType face to an LGF blob.
- `light_add_theme(<name> [THEME <file>] [MONO] CRATE <crate> ENV LIGHT_THEME_LTH)` — compiles a
  look-and-feel to an LTH blob; without a file it takes the framework default (steel, or mono), and
  a board theme may `extends` a base under `themes/`.
- `light_add_ui(<name> UI <design.json> CRATE <crate> ENV LIGHT_UI_LUI)` — compiles a UI design
  to an LUI blob, resolving its `extends` chain against `--crates crates/`, and depends on every
  `crates/*/design.json` so editing a parent design rebuilds its consumers.

Each helper makes the crate's `cargo-prebuild` target depend on the compile, and cargo tracks the
blob through `include_bytes!`, so editing an asset recompiles it and rebuilds the crate. A UI, a
font, or a theme is data: an authored file and one call, no firmware source touched. See
[08-assets-and-tooling.md](08-assets-and-tooling.md).

## Presets, targets and configuration

- `CMakePresets.json` supplies the board configurations (each a `conf-light-<board>-debug`
  preset). The framework's preinit resolves `PICO_SDK_PATH` / `PICO_PLATFORM` / `PICO_BOARD` from the
  preset's `LIGHT_*` variables.
- `scripts/project.config.ps1` maps each firmware **target** to its preset, its flash method
  (`uf2` over BOOTSEL, or `swd`) and, where the product has one, the target that is its
  **bootloader**; and it names the default target. Several targets can share one board preset and
  build tree (e.g. several apps targeting one board share its preset and build tree).
- **A product's own board** is a pico-sdk board header, `<name>.h`, in a directory the consuming
  project appends to `PICO_BOARD_HEADER_DIRS`, with the name appended to `LIGHT_RP2350_BOARDS`
  when the chip is an RP2350 — both before the project includes `external/light_preinit.cmake`,
  which is where the name is first resolved to a platform. The preset then names it in
  `LIGHT_BOARD` over `conf-light-pico-base`, exactly as a platform-known board would be. The
  header carries only what the SDK consumes (chip variant, flash part and size, default UART,
  default LED); the pin map is the board-support crate's (see
  [09-application-model.md](09-application-model.md)).

## Building and flashing

- `scripts/build.ps1 [-Target <name>] [-Clean]` — builds a target through CMake/Corrosion.
- `scripts/flash.ps1 -Target <name> [-NoBuild]` — builds if needed, then flashes. For a `uf2`
  target it resets the running board into BOOTSEL over the console's 1200-baud touch and copies the
  UF2 to the mounted volume; a halted board that no longer serves the reset needs a manual BOOTSEL
  (hold BOOT, replug). `swd` targets flash over the debug probe, through the same path `debug.ps1`
  uses.
- **Flashing a board is not always one image.** A product that verifies its firmware carries a
  bootloader at the start of storage, an application in a slot the bootloader's map describes, and
  — where the assets were taken out of the image — a pack in the data partition; a board given one
  of the three does not run. What each one is and where it goes is the **flash plan**
  (`scripts/lib/LightImage.psm1`), and both paths write all of it. A project with no bootloader
  yields a one-entry plan and behaves as it always did. The one thing a project declares for
  itself is which target is its bootloader (`Bootloader` beside the target's preset), because that
  is the one thing the scripts cannot work out.
- **The map is read back out of the built bootloader, never restated.** The map is embedded in the
  bootloader and signed with it, which is the point of putting it there; a copy in a script would
  be a copy to get wrong. So the plan asks `picotool` — offline, from the file — which partition
  accepts which download family, and places each image accordingly.
- **Images are written from their `.bin` at a known address, not `load`ed.** Two things make
  `load` wrong once images are signed. It writes an ELF's sections where they say, which on a
  partitioned product means writing the application over the bootloader; and sealing rewrites the
  ELF so that the section before the data leaves no gap before it, which the flash loader reads as
  an overlap and refuses outright. The address instead comes from the flash map where there is
  one, and from the ELF's own program headers where there is not — so a chip whose flash does not
  begin at the same place is right without the scripts knowing anything about it. The ELF stays as
  the debugger's symbols. Every write is read back, and **programming is its own tool run**, so a
  refused write is a status rather than a line of text a debug session would carry on past.
- **Anything about starting up is captured with `-FromReset`, never by opening the console
  afterwards** (mk5 convention). A board says everything it has to say about coming up in its first
  few milliseconds: the clock it settled on, the assets it checked, which image the hardware chose,
  and any complaint that stops it before the runtime turns over. A console opened after the fact sees
  none of it, and where the board then stops the stream is *empty* — which reads exactly like
  hardware that never came up, and is the wrong conclusion. `-FromReset` resets the board over the
  debugger while the console already holds the serial port (two devices, so they do not contend), so
  the transcript begins at the board's own zero. Worth stating as a rule because the failure is
  silent and self-confirming: it was diagnosed as a framework defect, a panic that could not report
  itself, for as long as it took to capture the reset properly and find the report had been there all
  along.
- `scripts/console.ps1` / `debug.ps1` — open the board's console / a debug session. `console.ps1`
  captures output for a window (`-Seconds`, `-Until`), or drives the CLI non-interactively with
  `-Send "cmd"` (or a list) — sending each command and capturing its reply — so a script, CI, or an
  agent can read `stats` and issue commands without a terminal. A capture with `-Out` is **streamed**
  to the file as it arrives (flushed per chunk, never per line — a per-line writer stalls the console
  it is reading), so a run that is interrupted, times out, or is cut short by the board still holds
  what it saw, and a long capture can be read while it runs. A port that **disappears** mid-capture —
  the board rebooting or being unplugged — ends the capture rather than failing it: the transcript
  stands and the reason is reported.
- **A debugger reset is a whole-chip reboot.** The repository's OpenOCD configurations for the
  dual-core chips debug core 0 alone (examining core 1 stalls the firmware), and the stock reset
  would then reset core 0 alone: core 1 keeps running the old image while the new core 0 zeroes
  `.bss` and releases the spinlocks under it, and is only stopped when the shell relaunches it —
  which left the log's cell borrowed for the new core 0 to panic on ("RefCell already borrowed" at
  the first log call), or the boot parked in the ROM. Firmware reboots through the watchdog, so the
  configurations do the same just before the stock core reset: the watchdog resets everything but
  core 0 (the SDK's `watchdog_reboot()` selection minus core 0), and the stock reset takes core 0
  with its halt-at-the-reset-vector intact for the flash path. Every `reset` from the scripts, gdb
  or a telnet session is therefore equivalent to a power cycle of the chip's logic.

No `--workspace` cross build works, in either workspace: the portable root has `std` binaries
(`crush`, the GUI tools) that do not cross-compile, and the firmware workspace holds every port at
once, so a workspace-wide build unifies features across the two `critical-section` flavours. Build the
firmware through the scripts, or a single crate with `cargo build -p <crate> --target …` (which pulls
in only that firmware's one port) — the shape Corrosion uses.

## Creating a project

- **A new project is created from the framework's template, never assembled by hand.**
  `templates/project/` holds the files a consuming project needs, already agreeing with each
  other: the two workspaces and the firmware workspace's profiles, the instantiation-crate naming,
  presets that include the framework's, the script wrappers and `project.config.ps1`, CI over the
  reusable workflows, and a portable application crate with host tests behind one firmware target
  for a reference board. `scripts/light-new-project.ps1 -Name <name> [-Path <dir>]` copies it and
  replaces three tokens in contents and in file names: `__PROJECT__` (the name), `__LIGHT__` (the
  framework, relative to the file's own directory) and `__LIGHT_FROM_ROOT__` (relative to the
  project root, for settings the scripts resolve there). Hand assembly is what drops an agreement
  silently — a firmware workspace copied without its profiles builds unoptimised and reads as
  faulty hardware — so the agreements live once, in the template.
- **The template builds as created.** Its firmware builds in both profiles and its host tests pass
  with no edits; a change to a contract the template uses is carried into it in the same change,
  and generating a project and running its `build.ps1` and `test.ps1` is the check.
- **Paths to the framework are relative**, so a project and the framework move together, and
  `LIGHT_PATH` overrides them. The script therefore refuses a destination on another volume, where
  no relative path exists.

## Host tests

- `scripts/test.ps1` configures a host build tree and runs `cargo test --workspace` over the
  **portable workspace** (the repository root). The ports and their dependents are not members of it
  — they live in the firmware workspace — so there is nothing to exclude for the `critical-section`
  reason, and adding a board never touches the test command.
- The only exclusions are the two desktop GUI tools (`light-host-gui`, `light-ui-editor`): they are
  `cargo -p` build targets with no tests, and their windowing dependencies are dead weight headless.
- The host suite is also run in CI through the framework's shared GitHub workflow.

## CI

- `.github/workflows/project-test.yml` and `project-build.yml` are **reusable workflows**: a project
  calls them with its name and, for a firmware leg, one preset and the targets it builds. They
  check the project out beside `light_mk5` and `pico-sdk`, the same sibling layout a developer has,
  and run the project's own `scripts/test.ps1` / `scripts/build.ps1` — CI has no build recipe of
  its own to drift from the scripts.
- The framework's own `ci.yml` runs the host tests and builds the ARM firmware presets through
  `project-build.yml`, one leg per preset, keeping each target's images as artifacts. Not built
  there: the RISC-V presets, and touch349/touch4 until their board headers are on the pico-sdk
  fork's `master`.
- A green firmware leg means the tree configures, compiles, links, seals and signs. It does not
  mean the board runs: that is still verified on the bench.

## Toolchain

- `rustup` with the `thumbv8m.main-none-eabi` target — the **soft-float** ABI, to match pico-sdk's
  `-mfloat-abi=softfp` on Cortex-M33; `eabihf` fails at link with a VFP-args mismatch.
- On Windows the Rust **host** toolchain must be MSVC (`stable-x86_64-pc-windows-msvc`); the gnu
  host fails under the build environment (w64devkit's gcc has no `libgcc_eh.a`, and cargo does not
  apply target rustflags to build scripts under `--target`).
- `scripts/light-tools.ps1` puts `~/.cargo/bin` on PATH for a shell that lacks it.
- **One crate is built with a nightly compiler: the Secure monitor of a TrustZone image**
  (`secure/light-secure-rp2350`, see [07-ports-and-shell.md](07-ports-and-shell.md)). Its TrustZone
  ABIs are not stable. It is a workspace of its own whose `rust-toolchain.toml` pins a dated MSVC-host
  nightly (`nightly-<date>-x86_64-pc-windows-msvc`, host triple included, because a bare dated
  channel resolves to the machine's default host). CMake builds it from its own directory with
  `RUSTUP_AUTO_INSTALL=0` and the surrounding build's toolchain overrides cleared. Every other crate
  stays on stable.

## Versioning and releases

- One version across both workspaces: each carries the same `[workspace.package].version` literal
  (cargo cannot inherit one across workspaces), bumped together in the commit a release tags. Every
  crate carries `license = "MIT"` and its workspace's version.
- The project derives its version from git, and can require a framework version that has the
  features it uses (`light_project_version()` / `light_require_project_version()`); the floor is the
  higher of the C and CMake needs.
- `scripts/light-release.ps1` performs the version bump and the tag.

## Design decisions and constraints

- **CMake owns the image, Rust is a library.** Keeping the SDK's build as the outer driver means the
  shared script layer, the presets and CI keep working unchanged, and the same shape carries the
  bare-CMSIS STM32 ports where a small C shell stands in for the SDK.
- **Assets compile inside the firmware build**, via a host-built `crush` imported by Corrosion — no
  separate asset build, no checked-in blobs, and editing a design rebuilds exactly the firmware that
  embeds it.
- **The host test surface is the portable crates only**, by construction: the ports and the
  board-linked crates are not members of the portable workspace — they live in the firmware workspace
  — so a single `cargo test` invocation over the portable root has one coherent feature set, with no
  port to exclude (only the two desktop GUI tools, which have no tests).
