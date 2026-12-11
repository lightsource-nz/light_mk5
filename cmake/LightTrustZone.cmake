#   light_add_secure_monitor(<name> [SYS_HZ <hz> PLL_SYS_VCO_HZ <hz> PLL_SYS_POSTDIV1 <n> PLL_SYS_POSTDIV2 <n>])
#   light_trustzone_image(<target> MONITOR <name>)
#
#   A TrustZone image on the RP2350: one signed slot holding two programs. The Secure monitor
# (secure/light-secure-rp2350) is at the start; the application -- this executable, the C shell and
# everything it links -- runs Non-secure after it. See documents/07-ports-and-shell.md.
#
#   ONE ELF, SO THE PLATFORM SIGNS IT LIKE ANY OTHER. The monitor is built first, by its own cargo
# invocation, and linked into the application as a blob at the start of the slot; its IMAGE_DEF is
# then the image's, and the platform's sealing (light_seal_image) signs the whole of it -- so the
# boot ROM verifies the application along with the monitor, and an A/B slot, the bootloader and
# the update path see an image like every other.
#
#   THE MONITOR IS THE ONE THING BUILT WITH A NIGHTLY COMPILER (its TrustZone ABIs are not
# stable). Its directory pins the nightly in rust-toolchain.toml, and the build runs there, so it
# picks that up and nothing else does. Corrosion is not involved: it builds with one toolchain.
#
#   ORDER IN A MODULE: light_trustzone_image, then light_seal_image, then light_shell_configure --
# the sealing reads what this sets, and the shell's configuration declares the outputs both feed.

set(LIGHT_SECURE_MONITOR_DIR "${CMAKE_CURRENT_LIST_DIR}/../secure/light-secure-rp2350" CACHE INTERNAL "the Secure monitor's source")
set(LIGHT_SHELL_NONSECURE_SCRIPTS "${CMAKE_CURRENT_LIST_DIR}/../module/light_shell/script_include_nonsecure" CACHE INTERNAL "the Non-secure application's memory map")
set(LIGHT_SHELL_NONSECURE_HEADER "${CMAKE_CURRENT_LIST_DIR}/../module/light_shell/include_nonsecure/light_shell_nonsecure.h" CACHE INTERNAL "the Non-secure application's function-like platform settings")

#   Build the monitor for a product's clock. The clock is the one thing about the board the monitor
# is told: it brings the clock tree up, because the application can no longer reach it. The four
# numbers are the ones a pico-sdk board gives its runtime; the default is the SDK's 150 MHz.
function(light_add_secure_monitor NAME)
        #   FAULT_LOG <offset>: a storage sector, outside every partition, where the monitor leaves a
        # record of each boot it ends, readable from BOOTSEL (`picotool save -r`) -- for bringing a
        # board up that faults before its console does. A product leaves it out
        cmake_parse_arguments(M "" "SYS_HZ;PLL_SYS_VCO_HZ;PLL_SYS_POSTDIV1;PLL_SYS_POSTDIV2;FAULT_LOG" "" ${ARGN})
        foreach(v SYS_HZ PLL_SYS_VCO_HZ PLL_SYS_POSTDIV1 PLL_SYS_POSTDIV2)
                if(NOT DEFINED M_${v})
                        set(M_SYS_HZ 150000000)
                        set(M_PLL_SYS_VCO_HZ 1500000000)
                        set(M_PLL_SYS_POSTDIV1 5)
                        set(M_PLL_SYS_POSTDIV2 2)
                        break()
                endif()
        endforeach()
        find_program(LIGHT_SECURE_CARGO cargo PATHS "$ENV{USERPROFILE}/.cargo/bin" "$ENV{HOME}/.cargo/bin" REQUIRED)

        #   the toolchain file names the nightly WITH a Windows host, because a bare dated channel
        # resolves there to the GNU host, whose build scripts do not link. Anywhere else that host
        # cannot run at all, so the same nightly is asked for by date alone, which resolves to the
        # machine's own host -- one date, kept in one file
        set(toolchain_env)
        if(NOT CMAKE_HOST_WIN32)
                file(READ "${LIGHT_SECURE_MONITOR_DIR}/rust-toolchain.toml" toml)
                if(NOT toml MATCHES "channel = \"(nightly-[0-9]+-[0-9]+-[0-9]+)")
                        message(FATAL_ERROR "no dated nightly channel in ${LIGHT_SECURE_MONITOR_DIR}/rust-toolchain.toml")
                endif()
                set(toolchain_env "RUSTUP_TOOLCHAIN=${CMAKE_MATCH_1}")
        endif()

        set(dir "${CMAKE_CURRENT_BINARY_DIR}/${NAME}")
        set(elf "${dir}/thumbv8m.main-none-eabi/release/light-secure-rp2350")
        set(bin "${dir}/${NAME}.bin")
        set(implib "${dir}/${NAME}-implib.o")
        file(GLOB_RECURSE sources CONFIGURE_DEPENDS "${LIGHT_SECURE_MONITOR_DIR}/src/*.rs")
        list(APPEND sources
                "${LIGHT_SECURE_MONITOR_DIR}/Cargo.toml"
                "${LIGHT_SECURE_MONITOR_DIR}/build.rs"
                "${LIGHT_SECURE_MONITOR_DIR}/memory.x"
                "${LIGHT_SECURE_MONITOR_DIR}/rust-toolchain.toml")
        add_custom_command(
                OUTPUT "${bin}" "${implib}"
                #   from the monitor's own directory, so rustup finds its toolchain file; with the
                # environment of the surrounding build cleared of anything that would override it
                COMMAND ${CMAKE_COMMAND} -E env
                        --unset=RUSTUP_TOOLCHAIN --unset=RUSTFLAGS --unset=CARGO_ENCODED_RUSTFLAGS --unset=CARGO_BUILD_TARGET
                        RUSTUP_AUTO_INSTALL=0
                        ${toolchain_env}
                        LIGHT_SECURE_SYS_HZ=${M_SYS_HZ}
                        LIGHT_SECURE_PLL_SYS_VCO_HZ=${M_PLL_SYS_VCO_HZ}
                        LIGHT_SECURE_PLL_SYS_POSTDIV1=${M_PLL_SYS_POSTDIV1}
                        LIGHT_SECURE_PLL_SYS_POSTDIV2=${M_PLL_SYS_POSTDIV2}
                        LIGHT_SECURE_IMPLIB=${implib}
                        LIGHT_SECURE_FAULT_LOG=${M_FAULT_LOG}
                        ${LIGHT_SECURE_CARGO} build --release --target-dir "${dir}"
                #   what is loaded into flash, and nothing that is only in RAM: the image as the
                # boot ROM will find it at the start of the slot
                COMMAND ${CMAKE_OBJCOPY} -O binary
                        -j .vector_table -j .start_block -j .text -j .rodata -j .data -j .gnu.sgstubs
                        "${elf}" "${bin}"
                WORKING_DIRECTORY "${LIGHT_SECURE_MONITOR_DIR}"
                DEPENDS ${sources}
                COMMENT "Building the Secure monitor ${NAME} (${M_SYS_HZ} Hz)"
                VERBATIM)
        add_custom_target(${NAME} DEPENDS "${bin}" "${implib}")
        set_target_properties(${NAME} PROPERTIES
                LIGHT_SECURE_BIN "${bin}"
                LIGHT_SECURE_IMPLIB "${implib}"
                LIGHT_SECURE_ELF "${elf}")
endfunction()

#   Make <target> the Non-secure half of a TrustZone image around <MONITOR>.
function(light_trustzone_image TARGET)
        cmake_parse_arguments(T "" "MONITOR" "" ${ARGN})
        if(NOT T_MONITOR OR NOT TARGET ${T_MONITOR})
                message(FATAL_ERROR "light_trustzone_image(${TARGET}) needs MONITOR <name> from light_add_secure_monitor()")
        endif()
        if(NOT PICO_PLATFORM STREQUAL "rp2350-arm-s")
                message(FATAL_ERROR "light_trustzone_image(${TARGET}): TrustZone images are for the RP2350's Arm cores (PICO_PLATFORM rp2350-arm-s), not ${PICO_PLATFORM}")
        endif()
        get_target_property(bin ${T_MONITOR} LIGHT_SECURE_BIN)
        get_target_property(implib ${T_MONITOR} LIGHT_SECURE_IMPLIB)

        #   the monitor's image, placed at the start of the slot by the Non-secure memory map
        set(blob "${CMAKE_CURRENT_BINARY_DIR}/${TARGET}_secure_monitor.S")
        file(GENERATE OUTPUT "${blob}" CONTENT ".section .light_secure_monitor, \"ax\"\n.incbin \"${bin}\"\n")
        target_sources(${TARGET} PRIVATE "${blob}")
        set_source_files_properties("${blob}" PROPERTIES OBJECT_DEPENDS "${bin}")
        add_dependencies(${TARGET} ${T_MONITOR})
        #   the monitor's entry points, as absolute addresses in its veneer table
        target_link_libraries(${TARGET} PRIVATE "${implib}")
        pico_add_link_depend(${TARGET} "${implib}")

        target_compile_definitions(${TARGET} PRIVATE
                LIGHT_SHELL_NONSECURE=1
                #   what the runtime would do at start-up and cannot from this world: the monitor
                # has done it (the clocks and the resets), or it is the boot ROM's (its locks and
                # state), or it is the power manager's
                PICO_RUNTIME_SKIP_INIT_EARLY_RESETS=1
                PICO_RUNTIME_SKIP_INIT_CLOCKS=1
                PICO_RUNTIME_SKIP_INIT_POST_CLOCK_RESETS=1
                PICO_RUNTIME_SKIP_INIT_BOOTROM_RESET=1
                PICO_RUNTIME_SKIP_INIT_PER_CORE_BOOTROM_RESET=1
                PICO_RUNTIME_SKIP_INIT_BOOTROM_LOCKING_ENABLE=1
                PICO_RUNTIME_SKIP_INIT_BOOT_LOCKS_RESET=1
                PICO_RUNTIME_SKIP_INIT_USB_POWER_DOWN=1
                PICO_RUNTIME_SKIP_INIT_LOW_POWER_REBOOT_CHECK=1
                PICO_RUNTIME_SKIP_INIT_LOW_POWER_CACHE_UNPIN=1
                PICO_RUNTIME_SKIP_INIT_RP2350_SLEEP_FIX=1
                #   the monitor sets the global exclusive monitor's bit on both cores; the
                # application's write to it would be ignored
                PICO_SW_SPIN_LOCKS_NO_EXTEXCLALL=1
                #   the image's block is the monitor's; the application's would be a second one,
                # outside the image's block loop
                PICO_CRT0_INCLUDE_PICOBIN_BLOCK=0
        )
        #   and the settings that are function-like macros, which CMake will not pass on a
        # command line: the inter-core FIFO's interrupt, for one
        target_compile_options(${TARGET} PRIVATE "$<$<COMPILE_LANGUAGE:C,CXX>:SHELL:-include ${LIGHT_SHELL_NONSECURE_HEADER}>")
        pico_add_linker_script_override_path(${TARGET} "${LIGHT_SHELL_NONSECURE_SCRIPTS}" FILES memory_flash.incl section_extra_post_text.incl)
        #   SRAM4..7; SRAM0..3 are the monitor's. Whole groups of four, because the chip stripes
        # each group word by word across its 256 KB -- a bank alone is every fourth word, so the
        # line can only fall between the groups. The scratch banks above stay the application's
        pico_set_linker_script_var(${TARGET} RAM_ORIGIN 0x20040000)
        pico_set_linker_script_var(${TARGET} RAM_LENGTH 0x40000)
        set_target_properties(${TARGET} PROPERTIES LIGHT_TRUSTZONE TRUE)
endfunction()
