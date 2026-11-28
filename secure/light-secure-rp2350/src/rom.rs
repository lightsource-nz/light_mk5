//! The boot ROM's routines, looked up the way the ROM publishes them: a 16-bit pointer to its
//! lookup function, asked for each routine by a two-letter code and the caller's state. The
//! monitor asks as Secure code, which is what lets the flash routines write with the flash map's
//! Secure permissions.

/// The Arm Secure entry of a routine.
const RT_FLAG_FUNC_ARM_SEC: u32 = 0x0004;

fn lookup(code: [u8; 2]) -> usize {
        type Lookup = unsafe extern "C" fn(code: u32, mask: u32) -> usize;
        let table = unsafe { core::ptr::read_volatile(0x16 as *const u16) } as usize;
        let lookup: Lookup = unsafe { core::mem::transmute(table) };
        unsafe { lookup(u32::from(code[0]) | (u32::from(code[1]) << 8), RT_FLAG_FUNC_ARM_SEC) }
}

macro_rules! rom_fn {
        ($name:ident, $code:literal, fn($($arg:ident: $ty:ty),*) -> $ret:ty) => {
                pub fn $name($($arg: $ty),*) -> $ret {
                        let f: unsafe extern "C" fn($($ty),*) -> $ret = unsafe { core::mem::transmute(lookup(*$code)) };
                        unsafe { f($($arg),*) }
                }
        };
}

rom_fn!(get_sys_info, b"GS", fn(out: *mut u32, words: u32, flags: u32) -> i32);
rom_fn!(get_partition_table_info, b"GP", fn(out: *mut u32, words: u32, partition_and_flags: u32) -> i32);
rom_fn!(get_b_partition, b"GB", fn(a: u32) -> i32);
rom_fn!(flash_op, b"FO", fn(flags: u32, addr: u32, len: u32, buf: *mut u8) -> i32);
rom_fn!(reboot, b"RB", fn(flags: u32, delay_ms: u32, p0: u32, p1: u32) -> i32);
rom_fn!(explicit_buy, b"EB", fn(buf: *mut u8, len: u32) -> i32);

pub const SYS_INFO_BOOT_INFO: u32 = 0x0040;
pub const PT_INFO_PARTITION_LOCATION_AND_FLAGS: u32 = 0x0010;
pub const PT_INFO_SINGLE_PARTITION: u32 = 0x8000;
pub const PARTITION_TABLE_MAX_PARTITIONS: u32 = 16;
pub const ACCEPTS_DEFAULT_FAMILY_DATA: u32 = 0x0001_0000;

pub const REBOOT_NORMAL: u32 = 0x0;
pub const REBOOT_BOOTSEL: u32 = 0x2;
pub const REBOOT_FLASH_UPDATE: u32 = 0x4;
pub const REBOOT_NO_RETURN_ON_SUCCESS: u32 = 0x100;

/// Erase, program and read through the ROM, addressing storage rather than the running window,
/// with the Secure permissions of the flash map.
pub const CFLASH_ERASE: u32 = (1 << 8) | (0 << 16);
pub const CFLASH_PROGRAM: u32 = (1 << 8) | (1 << 16);
pub const CFLASH_READ: u32 = (1 << 8) | (2 << 16);
pub const XIP_BASE: u32 = 0x1000_0000;

/// The ROM's account of this boot: the packed boot word, the diagnostic, the reboot parameters.
pub fn boot_info() -> Option<[u32; 4]> {
        let mut r = [0u32; 5];
        if get_sys_info(r.as_mut_ptr(), 5, SYS_INFO_BOOT_INFO) == 5 && r[0] == SYS_INFO_BOOT_INFO {
                Some([r[1], r[2], r[3], r[4]])
        } else {
                None
        }
}

/// A partition's extent in storage, as (offset, size) in bytes, with its flags.
pub fn partition(i: u32) -> Option<(u32, u32, u32)> {
        let mut out = [0u32; 4];
        if get_partition_table_info(out.as_mut_ptr(), 4, PT_INFO_PARTITION_LOCATION_AND_FLAGS | PT_INFO_SINGLE_PARTITION | (i << 24)) != 3 {
                return None;
        }
        let first = out[1] & 0x1fff;
        let last = (out[1] >> 13) & 0x1fff;
        Some((first * 0x1000, (last + 1 - first) * 0x1000, out[2]))
}
