#   The platform's picotool -- the version the SDK asks for -- built with the framework's patch on
# top (picotool/key-hygiene.patch), and defined as the `picotool` target BEFORE the SDK looks for
# one, so every image is sealed by this build rather than the SDK's own download.
#
#   WHY PATCHED: picotool reads a signing key only from a file it can seek in, and leaves copies
# of the key in its memory -- the parsed key is never freed, and each signing call takes the key
# by value. A production key served from a vault for the length of a build (light-sign.ps1) has
# to arrive through a pipe, and should not outlive its use. The patch reads the key front to back,
# so a pipe is as good as a file, passes it by reference, and zeroes every copy once it is done.
# A key in an ordinary file -- the development key every build signs with -- reads exactly as it
# did, so there is one picotool for both.
#
#   INSTALLED WHERE THE SDK INSTALLS ITS OWN (the tree's _deps/picotool), which is where the flash
# scripts look for it (scripts/lib/LightImage.psm1).
#
#   ONLY WHERE THE PICO SDK IS. Its version names the picotool to fetch; a tree without it (a
# bare-CMSIS board) seals nothing with picotool, and without a version would fetch picotool's
# development head, which the patch is not written against.
include_guard(GLOBAL)

if(NOT TARGET picotool AND DEFINED PICO_SDK_VERSION_STRING)
        include(ExternalProject)
        include(FetchContent)

        set(_light_picotool_patch "${CMAKE_CURRENT_LIST_DIR}/picotool/key-hygiene.patch")
        #   the patch's hash names the source tree, so a changed patch is a fresh checkout with
        # the new patch on it rather than an old one with two
        file(SHA256 "${_light_picotool_patch}" _light_picotool_hash)
        string(SUBSTRING "${_light_picotool_hash}" 0 12 _light_picotool_hash)

        #   the same version the SDK would fetch for itself (tools/Findpicotool.cmake)
        if(PICO_SDK_VERSION_PRE_RELEASE_ID)
                set(_light_picotool_tag ${PICO_SDK_VERSION_PRE_RELEASE_ID})
        else()
                set(_light_picotool_tag ${PICO_SDK_VERSION_STRING})
        endif()

        get_filename_component(_light_picotool_base "${FETCHCONTENT_BASE_DIR}" ABSOLUTE)
        FetchContent_Populate(light_picotool QUIET
                GIT_REPOSITORY https://github.com/raspberrypi/picotool.git
                GIT_TAG ${_light_picotool_tag}
                PATCH_COMMAND ${CMAKE_COMMAND} -DPATCH=${_light_picotool_patch} -P ${CMAKE_CURRENT_LIST_DIR}/picotool/apply-patch.cmake
                SOURCE_DIR ${_light_picotool_base}/light-picotool-${_light_picotool_hash}-src
                BINARY_DIR ${_light_picotool_base}/light-picotool-build
                SUBBUILD_DIR ${_light_picotool_base}/light-picotool-subbuild
        )

        #   built once per source tree, unlike the SDK's own, which rebuilds on every build and
        # then touches the project to make the next configure look for it again: this one is never
        # looked for, it is defined here, and its source only changes with the patch -- which is a
        # new source tree, and so a new configure and build
        ExternalProject_Add(lightPicotoolBuild
                PREFIX light-picotool
                SOURCE_DIR ${light_picotool_SOURCE_DIR}
                BINARY_DIR ${light_picotool_BINARY_DIR}
                INSTALL_DIR ${_light_picotool_base}
                CMAKE_ARGS
                        "--no-warn-unused-cli"
                        "-DCMAKE_MAKE_PROGRAM:FILEPATH=${CMAKE_MAKE_PROGRAM}"
                        "-DPICO_SDK_PATH:FILEPATH=${PICO_SDK_PATH}"
                        "-DPICOTOOL_NO_LIBUSB=1"
                        "-DPICOTOOL_FLAT_INSTALL=1"
                        "-DCMAKE_INSTALL_PREFIX=${_light_picotool_base}"
                        "-DCMAKE_RULE_MESSAGES=OFF"
                        "-DCMAKE_INSTALL_MESSAGE=NEVER"
                EXCLUDE_FROM_ALL TRUE
                TEST_COMMAND ${_light_picotool_base}/picotool/picotool version ${_light_picotool_tag}
                TEST_AFTER_INSTALL TRUE
        )

        add_executable(picotool IMPORTED GLOBAL)
        set_property(TARGET picotool PROPERTY IMPORTED_LOCATION ${_light_picotool_base}/picotool/picotool)
        add_dependencies(picotool lightPicotoolBuild)
endif()
