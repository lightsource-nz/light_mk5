#   cmake -DPATCH=<file> -P apply-patch.cmake, in the source tree to patch: apply the patch unless
# it is already applied. A patch step runs again whenever its checkout is revisited, and applying
# the same patch twice fails -- so a second run checks first and leaves an applied patch alone.
execute_process(COMMAND git apply --reverse --check "${PATCH}"
        RESULT_VARIABLE already_applied OUTPUT_QUIET ERROR_QUIET)
if(already_applied EQUAL 0)
        return()
endif()
execute_process(COMMAND git apply --whitespace=nowarn "${PATCH}" RESULT_VARIABLE failed)
if(failed)
        message(FATAL_ERROR "could not apply ${PATCH} to picotool: the patch is written against the version the SDK asks for, and needs updating with it")
endif()
