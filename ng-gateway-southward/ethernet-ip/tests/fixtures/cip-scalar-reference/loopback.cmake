# The upstream toolchain replaces CMAKE_C_FLAGS. Attach the constraint to the actual listener.
include_guard(GLOBAL)

function(ng_restrict_reference_listener)
    get_target_property(server_sources ab_server SOURCE_DIR)
    set_property(
        SOURCE "${server_sources}/socket.c"
        TARGET_DIRECTORY ab_server
        APPEND PROPERTY COMPILE_OPTIONS "-include" "${CMAKE_CURRENT_FUNCTION_LIST_DIR}/loopback.h"
    )
endfunction()

cmake_language(DEFER CALL ng_restrict_reference_listener)
