/*  The Secure monitor's share of an image: the first 64 KB of the slot, the last 4 KB of it
 *  Non-secure callable and holding only the SG veneers, and SRAM0..3 -- the first group of four
 *  banks, which the chip stripes word by word across its 256 KB, so it is given whole or not at
 *  all. The monitor uses a few kilobytes of it, from the bottom. Mirrored by the Non-secure
 *  link's memory map (module/light_shell/script_include/nonsecure) and by src/layout.rs; the three
 *  change together or not at all.
 */
MEMORY {
    FLASH : ORIGIN = 0x10000000, LENGTH = 0xf000
    NSC   : ORIGIN = 0x1000f000, LENGTH = 0x1000
    /* the top 4 KB is left out: the fault record that has to survive a reboot (src/main.rs) */
    RAM   : ORIGIN = 0x20000000, LENGTH = 0x3f000
}

/* The IMAGE_DEF the boot ROM looks for in the first 4 KB. */
SECTIONS {
    .start_block : ALIGN(4) {
        KEEP(*(.start_block));
    } > FLASH
} INSERT AFTER .vector_table;

_stext = ALIGN(ADDR(.start_block) + SIZEOF(.start_block), 8);

/* The SG veneers the linker writes for each cmse-nonsecure-entry function. */
SECTIONS {
    .gnu.sgstubs ORIGIN(NSC) : ALIGN(32) {
        *(.gnu.sgstubs*)
    } > NSC
} INSERT AFTER .rodata;
