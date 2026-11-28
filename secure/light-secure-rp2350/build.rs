//! The monitor's link, and the one thing about the board it is told at build time: the system
//! clock. Everything else about the split is fixed (src/layout.rs).
//!
//! `LIGHT_SECURE_SYS_HZ`, `LIGHT_SECURE_PLL_SYS_VCO_HZ`, `LIGHT_SECURE_PLL_SYS_POSTDIV1` and
//! `LIGHT_SECURE_PLL_SYS_POSTDIV2` name the clock and how the PLL makes it -- the same four numbers
//! a pico-sdk board passes its runtime, so a product that chose its clock there states it once.
//! The default is the SDK's own: 150 MHz from a 1500 MHz VCO.
//!
//! `LIGHT_SECURE_IMPLIB` is where the import library goes: the object of absolute symbols, one per
//! entry point, that the Non-secure link takes as an input.

use std::{env, fs, path::PathBuf};

fn var(name: &str, default: u32) -> u32 {
        println!("cargo:rerun-if-env-changed={name}");
        match env::var(name) {
                Ok(v) => v.trim().parse().unwrap_or_else(|_| panic!("{name}={v} is not a number")),
                Err(_) => default,
        }
}

fn main() {
        let out = PathBuf::from(env::var("OUT_DIR").unwrap());
        fs::copy("memory.x", out.join("memory.x")).unwrap();
        println!("cargo:rustc-link-search={}", out.display());
        println!("cargo:rerun-if-changed=memory.x");

        let sys_hz = var("LIGHT_SECURE_SYS_HZ", 150_000_000);
        let vco = var("LIGHT_SECURE_PLL_SYS_VCO_HZ", 1_500_000_000);
        let pd1 = var("LIGHT_SECURE_PLL_SYS_POSTDIV1", 5);
        let pd2 = var("LIGHT_SECURE_PLL_SYS_POSTDIV2", 2);
        //   refused here rather than discovered as a board that does not start
        assert!(vco % 12_000_000 == 0 && (750_000_000..=1_600_000_000).contains(&vco), "the VCO must be a multiple of the 12 MHz crystal between 750 and 1600 MHz");
        assert!((1..=7).contains(&pd1) && (1..=7).contains(&pd2), "the post-dividers are 1 to 7");
        assert!(vco / (pd1 * pd2) == sys_hz && vco % (pd1 * pd2) == 0, "{vco} / {pd1} / {pd2} is not {sys_hz}");
        fs::write(
                out.join("clock.rs"),
                format!("pub const SYS_HZ: u32 = {sys_hz};\npub const PLL_SYS_FBDIV: u32 = {};\npub const PLL_SYS_POSTDIV1: u32 = {pd1};\npub const PLL_SYS_POSTDIV2: u32 = {pd2};\n", vco / 12_000_000),
        )
        .unwrap();

        //   the black box's sector, a storage offset, or none
        println!("cargo:rerun-if-env-changed=LIGHT_SECURE_FAULT_LOG");
        let fault_log = match env::var("LIGHT_SECURE_FAULT_LOG").ok().filter(|v| !v.trim().is_empty()) {
                Some(v) => {
                        let v = v.trim();
                        let n = v.strip_prefix("0x").map_or_else(|| v.parse(), |h| u32::from_str_radix(h, 16)).unwrap_or_else(|_| panic!("LIGHT_SECURE_FAULT_LOG={v} is not a number"));
                        assert!(n % 4096 == 0, "LIGHT_SECURE_FAULT_LOG must start a 4 KB sector");
                        format!("Some({n:#x})")
                }
                None => "None".into(),
        };
        fs::write(out.join("fault_log.rs"), format!("const FAULT_LOG: Option<u32> = {fault_log};\n")).unwrap();

        println!("cargo:rustc-link-arg=-Tlink.x");
        println!("cargo:rustc-link-arg=--cmse-implib");
        println!("cargo:rerun-if-env-changed=LIGHT_SECURE_IMPLIB");
        let implib = env::var("LIGHT_SECURE_IMPLIB").map(PathBuf::from).unwrap_or_else(|_| out.join("light-secure-implib.o"));
        if let Some(dir) = implib.parent() {
                fs::create_dir_all(dir).unwrap();
        }
        println!("cargo:rustc-link-arg=--out-implib={}", implib.display());
}
