#   light_seal_image(<target> [SIGN <key>] [VERSION <x.y>] [ROLLBACK <n>] [ENCRYPT <aes> IV <iv>])
#   light_bootloader_map(<target> LAYOUT <json> [SIGN <key>])
#
#   Image authenticity for the chips whose boot ROM verifies it (see documents/11). The hardware
# verifies the image it finds at the start of flash against a key hash held in one-time memory;
# nothing in flash is trusted to verify anything else in flash.
#
#   THE HARDWARE VERIFIES; THE BOOTLOADER CHOOSES. Verifying an image is not the same as electing
# one of two, so a device with an A/B pair carries a small bootloader at the start of flash that
# loads the flash map, compares the slots and hands over to the better one -- itself signed, and
# verified before it runs. The map is EMBEDDED IN that bootloader rather than written beside it,
# so the map and the code that reads it are one signed artefact and a device cannot hold a map its
# bootloader disagrees with. The first slot therefore starts after the bootloader.
#
#   SIGNING IS NOT A RELEASE-ONLY STEP. Every build signs, with the development key unless the
# build is told otherwise (LIGHT_SIGNING_KEY), because a path exercised only at release is a path
# discovered at release. The development key is public and protects nothing -- see keys/README.md.
#
#   These sit on the platform SDK's own signing helpers rather than driving its tool by hand: the
# SDK already owns the order of seal/encrypt/package around the link, and doing it again here was
# a second implementation of the same sequence.

#   THE PRODUCTION KEY IS NEVER A FILE. A release build (scripts/light-sign.ps1) takes it from a
# vault and serves it on a named pipe for the length of the build, and LIGHT_SIGNING_KEY_SERVED
# names that pipe: it replaces LIGHT_SIGNING_KEY for every image and bootloader that does not name
# a key of its own. picotool reads it through the pipe like a file (LightPicotool.cmake), and the
# script answers no one but this tree's picotool. Set by the script, not by hand.
include(${CMAKE_CURRENT_LIST_DIR}/LightPicotool.cmake)

set(LIGHT_SIGNING_KEY "${CMAKE_CURRENT_LIST_DIR}/../keys/dev.pem" CACHE FILEPATH
        "the key images and bootloaders are signed with; the development key by default")
set(LIGHT_SIGNING_KEY_SERVED "" CACHE STRING
        "the named pipe a release script serves the signing key on, replacing LIGHT_SIGNING_KEY; set by light-sign.ps1")

#   The key a target signs with: the one it names, else the served key, else LIGHT_SIGNING_KEY.
function(_light_signing_key TARGET given out)
        if(NOT "${given}" STREQUAL "")
                set(${out} "${given}" PARENT_SCOPE)
                return()
        endif()
        if(NOT LIGHT_SIGNING_KEY_SERVED)
                set(${out} "${LIGHT_SIGNING_KEY}" PARENT_SCOPE)
                return()
        endif()
        if(NOT LIGHT_SIGNING_KEY_SERVED MATCHES "^[/\\\\][/\\\\]\\.[/\\\\]pipe[/\\\\][^/\\\\]+\\.pem$")
                message(FATAL_ERROR "LIGHT_SIGNING_KEY_SERVED must be a named pipe ending .pem (\\\\.\\pipe\\<name>.pem), not '${LIGHT_SIGNING_KEY_SERVED}'")
        endif()
        #   the SDK compares a key with its example keys when it configures, by opening it -- a pipe
        # with no one serving it yet is merely a comparison that fails, but there is nothing to
        # learn from it either
        set_target_properties(${TARGET} PROPERTIES PICO_ALLOW_EXAMPLE_KEYS TRUE)
        #   and it lists the key among the link's inputs, so ninja would look for the pipe on every
        # build of the tree and refuse to build when no one is serving it. The image is re-sealed on
        # every served build anyway (the pipe's name is new each time, which changes the command),
        # so the dependency is taken back out once the SDK has finished adding it. (A deferred call's
        # arguments are read when it runs, by which time TARGET means nothing -- so the name is
        # written into the call now.)
        cmake_language(EVAL CODE "cmake_language(DEFER DIRECTORY [[${CMAKE_SOURCE_DIR}]] CALL _light_drop_served_key_dependency [[${TARGET}]])")
        set(${out} "${LIGHT_SIGNING_KEY_SERVED}" PARENT_SCOPE)
endfunction()

function(_light_drop_served_key_dependency TARGET)
        get_target_property(deps ${TARGET} LINK_DEPENDS)
        if(deps)
                list(REMOVE_ITEM deps "${LIGHT_SIGNING_KEY_SERVED}")
                set_target_properties(${TARGET} PROPERTIES LINK_DEPENDS "${deps}")
        endif()
endfunction()

#   VERSION beats the derived one, which beats nothing at all. A device with two slots picks
# between them BY VERSION, so an image with no version is one the bootloader cannot prefer: every
# build stamping 0.0 makes the choice of slot arbitrary and rollback protection meaningless. The
# fallback keeps a board building, but it says so rather than going quietly.
function(_light_image_version given out_major out_minor)
        set(_v "${given}")
        if(NOT _v)
                set(_v "${LIGHT_VERSION_STRING}")
        endif()
        if(_v MATCHES "^v?([0-9]+)\\.([0-9]+)")
                set(${out_major} "${CMAKE_MATCH_1}" PARENT_SCOPE)
                set(${out_minor} "${CMAKE_MATCH_2}" PARENT_SCOPE)
        else()
                if(NOT LIGHT_IMAGE_VERSION_WARNED)
                        message(WARNING "no image version available: images are stamped 0.0, so the bootloader cannot prefer one slot over the other, and rollback protection has nothing to count. Pass VERSION to light_seal_image(), or give this project a version to derive.")
                        set(LIGHT_IMAGE_VERSION_WARNED TRUE CACHE INTERNAL "")
                endif()
                set(${out_major} 0 PARENT_SCOPE)
                set(${out_minor} 0 PARENT_SCOPE)
        endif()
endfunction()

#   Sign an application image and stamp the version a device compares between slots. The image is
# packaged for download into a partition, which is what routes it to the inactive slot rather than
# over the bootloader.
#
#   CALL THIS BEFORE light_shell_configure(): the platform SDK refuses to configure its
# post-processing once the outputs that consume it have been declared, and that call declares
# them. The error it raises says so, but it says it about a function you did not call.
function(light_seal_image TARGET)
        cmake_parse_arguments(S "" "SIGN;VERSION;ROLLBACK;ENCRYPT;IV" "" ${ARGN})
        if(NOT TARGET ${TARGET})
                message(FATAL_ERROR "light_seal_image(${TARGET}): no such target")
        endif()
        #   the RP2040's boot ROM verifies nothing and reads no image metadata, so there is nothing
        # to seal FOR -- and the SDK's sealing refuses an RP2040 image outright ("No metadata block
        # found"). A module shared between an RP2350 board and an RP2040 one (light_pico2 is both)
        # calls this unconditionally and is sealed only where the hardware will check it; the
        # RP2040 trees get no bootloader for the same reason (CMakeLists.txt)
        if(PICO_PLATFORM MATCHES "^rp2040")
                message(STATUS "light_seal_image(${TARGET}): not sealed -- the RP2040 boot ROM does not verify images")
                return()
        endif()
        _light_signing_key(${TARGET} "${S_SIGN}" S_SIGN)
        _light_image_version("${S_VERSION}" major minor)

        get_target_property(trustzone ${TARGET} LIGHT_TRUSTZONE)
        if(trustzone)
                #   A TRUSTZONE IMAGE'S ONLY START BLOCK IS THE MONITOR'S (LightTrustZone.cmake), so
                # there is no block of the application's for the platform to stamp the version
                # into at compile time. It goes on the block sealing adds instead -- the one the boot
                # ROM reads -- and that block has no copy of the version to disagree with
                if(DEFINED S_ENCRYPT)
                        message(FATAL_ERROR "light_seal_image(${TARGET}): ENCRYPT is not supported for a TrustZone image -- an encrypted image runs from RAM, which the monitor's split does not describe")
                endif()
                set_property(TARGET ${TARGET} APPEND PROPERTY PICOTOOL_EXTRA_PROCESS_ARGS --major ${major} --minor ${minor})
                if(DEFINED S_ROLLBACK)
                        set_property(TARGET ${TARGET} APPEND PROPERTY PICOTOOL_EXTRA_PROCESS_ARGS --rollback ${S_ROLLBACK})
                endif()
                pico_sign_binary(${TARGET} "${S_SIGN}")
                pico_package_uf2_output(${TARGET})
                return()
        endif()

        if(DEFINED S_ROLLBACK)
                #   the rollback version is the oldest a device will accept afterwards: an image
                # whose flaw is fixed cannot be presented again once a newer one has been bought
                pico_set_binary_version(${TARGET} MAJOR ${major} MINOR ${minor} ROLLBACK ${S_ROLLBACK})
        else()
                pico_set_binary_version(${TARGET} MAJOR ${major} MINOR ${minor})
        endif()
        if(DEFINED S_ENCRYPT)
                #   confidentiality as well as authenticity: the application asked for it, and pays
                # for it in RAM -- an encrypted image is decrypted into RAM and runs from there, so
                # it spends its own size on a board whose RAM is already committed
                if(NOT DEFINED S_IV)
                        message(FATAL_ERROR "light_seal_image(${TARGET}): ENCRYPT needs IV <iv_salt>")
                endif()
                pico_encrypt_binary(${TARGET} "${S_ENCRYPT}" "${S_IV}" SIGFILE "${S_SIGN}")
        else()
                pico_sign_binary(${TARGET} "${S_SIGN}")
        endif()
        #   packaged, so the download lands in the partition its family names rather than at the
        # start of flash where the bootloader lives
        pico_package_uf2_output(${TARGET})
endfunction()

#   Build a bootloader: sign it and embed the flash map it reads. The map's first slot must begin
# after this image, which is the layout's business -- an overlap is a map that describes a device
# where the bootloader and the application it loads are the same bytes.
function(light_bootloader_map TARGET)
        cmake_parse_arguments(B "" "LAYOUT;SIGN" "" ${ARGN})
        if(NOT DEFINED B_LAYOUT)
                message(FATAL_ERROR "light_bootloader_map(${TARGET}) needs LAYOUT <json>")
        endif()
        _light_signing_key(${TARGET} "${B_SIGN}" B_SIGN)
        get_filename_component(layout_abs "${B_LAYOUT}" ABSOLUTE)
        pico_sign_binary(${TARGET} "${B_SIGN}")
        pico_embed_pt_in_binary(${TARGET} "${layout_abs}")
        #   the absolute family: this image is flashed AT the start of flash, not routed into a
        # partition like the applications it goes on to load
        pico_set_uf2_family(${TARGET} "absolute")
        pico_package_uf2_output(${TARGET})
endfunction()
